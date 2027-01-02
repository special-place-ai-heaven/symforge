//! Shared reference-aware rename planner for MCP and Embed. The caller supplies
//! a resolved definition from its own admitted source, then this planner applies
//! the same ambiguity, qualifier and overlap rules before any write.

use std::collections::HashMap;

use crate::domain::index::{LanguageId, ReferenceKind, SymbolKind, SymbolRecord};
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
    for (path, other) in live.files.iter() {
        let sites = super::rename_paths::import_sites(other, path, &input.name);
        if !sites.is_empty() {
            by_file.entry(path.clone()).or_default().extend(sites);
        }
    }
    // Validate, sort descending, dedup, and check for overlaps.
    for (path, ranges) in by_file.iter_mut() {
        let file = {
            live.capture_shared_file(path)
                .ok_or_else(|| format!("File disappeared: {path}"))?
        };
        validate_rename_ranges(ranges, &file.content, &input.name, path)?;
    }

    // A hit is written only when its path is shown to lead to the target;
    // anything else may be a library's symbol that shares the name.
    let target = super::rename_paths::Target::new(live, file, sym, &input.path);
    for (path, ranges) in by_file.iter_mut() {
        let Some(ref_file) = live.get_file(path) else {
            continue;
        };
        let imports = super::rename_paths::imports(ref_file, path);
        ranges.retain(|&range| {
            let keep = (*path == input.path && range == def_name_range)
                || target.is_reached(ref_file, &imports, path, range.0 as usize);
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

/// The qualifier written before the name at `start`, root first, and whether the
/// nearest separator is a path one (`::`, `\`). `None` for a bare name. A
/// receiver that is not an identifier (`[a].join`) is an empty segment.
pub(super) fn qualifier_chain(file: &IndexedFile, start: usize) -> Option<(Vec<String>, bool)> {
    let dots = !matches!(file.language, LanguageId::Php | LanguageId::Perl);
    let text = std::str::from_utf8(file.content.get(..start)?).ok()?;
    let strip = |head: &str| -> Option<(usize, bool)> {
        let path = |sep: &str| head.strip_suffix(sep).map(|rest| (rest.len(), true));
        let member = |sep: &str| head.strip_suffix(sep).map(|rest| (rest.len(), false));
        path("::")
            .or_else(|| {
                (file.language == LanguageId::Php)
                    .then(|| path("\\"))
                    .flatten()
            })
            .or_else(|| {
                // Elsewhere `->` introduces a return type.
                let pointer = matches!(
                    file.language,
                    LanguageId::C | LanguageId::Cpp | LanguageId::Php | LanguageId::Perl
                ) && !head.ends_with(") ->");
                pointer
                    .then(|| member("?->").or_else(|| member("->")))
                    .flatten()
            })
            .or_else(|| member("?."))
            .or_else(|| member("&."))
            .or_else(|| {
                (dots && !head.ends_with(".."))
                    .then(|| member("."))
                    .flatten()
            })
    };

    let mut head = text.trim_end();
    // A full stop ending the comment above is not a qualifier.
    if text[head.len()..].contains('\n') {
        let above = head.rsplit('\n').next().unwrap_or_default().trim_start();
        if above.contains("//") || above.starts_with(['#', '*']) {
            return None;
        }
    }
    let (mut end, by_path) = strip(head)?;
    let mut chain = Vec::new();
    loop {
        head = head[..end].trim_end();
        let rest = head.trim_end_matches(|c: char| c.is_alphanumeric() || c == '_' || c == '$');
        chain.push(head[rest.len()..].to_string());
        match strip(rest.trim_end()) {
            Some((next, _)) if rest.len() < head.len() => {
                head = rest.trim_end();
                end = next;
            }
            _ => break,
        }
    }
    chain.reverse();
    Some((chain, by_path))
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
                "package g\nimport \"os/exec\"\nfunc ^Command(n string) string { return n }\nfunc run() {\n\t_ = ^Command(\"own\")\n\texec.Command(\"lib\")\n}\n",
            )],
            listed: &["g/exec.go:6"],
        },
        Case {
            name: "New",
            files: &[
                (
                    "errors/errors.go",
                    "package errors\nfunc ^New(s string) error { return nil }\n",
                ),
                (
                    "main.go",
                    "package main\nimport \"errors\"\nfunc f() { errors.New(\"x\") }\n",
                ),
            ],
            listed: &["main.go:3"],
        },
        // Without a go.mod the project's own package cannot be proven.
        Case {
            name: "Run",
            files: &[
                ("core/core.go", "package core\nfunc ^Run() {}\n"),
                (
                    "main.go",
                    "package main\nimport \"m/core\"\nfunc f() { core.Run() }\n",
                ),
            ],
            listed: &["main.go:3"],
        },
        // Plain, aliased and dot imports of the project's own package.
        Case {
            name: "Run",
            files: &[
                ("core/core.go", "package core\nfunc ^Run() {}\n"),
                ("go.mod", "module m\n"),
                (
                    "main.go",
                    "package main\nimport \"m/core\"\nfunc f() { core.^Run() }\n",
                ),
                (
                    "alias.go",
                    "package main\nimport c \"m/core\"\nfunc g() { c.^Run() }\n",
                ),
                (
                    "dot.go",
                    "package main\nimport . \"m/core\"\nfunc h() { ^Run() }\n",
                ),
            ],
            listed: &[],
        },
        Case {
            name: "Run",
            files: &[
                ("core/core.go", "package core\nfunc ^Run() {}\n"),
                ("go.mod", "module m\n"),
                (
                    "main.go",
                    "package main\nimport \"other/core\"\nfunc f() { core.Run() }\n",
                ),
            ],
            listed: &["main.go:3"],
        },
        // A nested module owns its subtree.
        Case {
            name: "Run",
            files: &[
                ("sub/core/core.go", "package core\nfunc ^Run() {}\n"),
                ("go.mod", "module m\n"),
                ("sub/go.mod", "module example.com/sub\n"),
                (
                    "main.go",
                    "package main\nimport \"example.com/sub/core\"\nfunc f() { core.^Run() }\n",
                ),
                (
                    "wrong.go",
                    "package main\nimport \"m/sub/core\"\nfunc g() { core.Run() }\n",
                ),
            ],
            listed: &["wrong.go:3"],
        },
        Case {
            name: "listen",
            files: &[(
                "s.go",
                "package p\ntype server struct{}\nfunc (s *server) ^listen() {}\nfunc (s *server) run() { s.^listen() }\n",
            )],
            listed: &[],
        },
        Case {
            name: "dumps",
            files: &[(
                "app/json.py",
                "def ^dumps(x):\n    return x\n\ndef run():\n    import json\n    json.dumps(1)\n    ^dumps(2)\n",
            )],
            listed: &["app/json.py:6"],
        },
        Case {
            name: "dumps",
            files: &[
                ("util.py", "def ^dumps(x):\n    return x\n"),
                ("main.py", "from json import dumps\ndumps(1)\n"),
                (
                    "own.py",
                    "import json\nimport util\nimport util as u\njson.dumps(1)\nutil.^dumps(2)\nu.^dumps(3)\n",
                ),
            ],
            listed: &["main.py:1", "main.py:2", "own.py:4"],
        },
        Case {
            name: "parse",
            files: &[
                ("pkg/util.py", "def ^parse():\n    pass\n"),
                ("pkg/__init__.py", "from .util import ^parse\n"),
                (
                    "main.py",
                    "import pkg\nfrom pkg import ^parse\npkg.^parse()\n^parse()\n",
                ),
            ],
            listed: &[],
        },
        Case {
            name: "make",
            files: &[
                (
                    "util.py",
                    "class Foo:\n    @classmethod\n    def ^make(cls):\n        cls.^make()\n",
                ),
                ("main.py", "from util import Foo as F\nF.^make()\n"),
            ],
            listed: &[],
        },
        Case {
            name: "create",
            files: &[
                (
                    "models.py",
                    "class User:\n    def ^create():\n        pass\n",
                ),
                ("main.py", "import models\nmodels.User.^create()\n"),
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
                    "import path from \"path\";\nimport * as u from \"./util\";\nimport { ^join } from \"./util\";\nexport function run() {\n  path.join(\"a\");\n  [\"a\"].join(\",\");\n  u.^join(\"b\");\n  ^join(\"c\");\n}\n",
                ),
            ],
            listed: &["main.ts:5", "main.ts:6"],
        },
        Case {
            name: "max",
            files: &[
                (
                    "src/lib.rs",
                    "pub fn ^max(a: u32, b: u32) -> u32 { a + b }\n",
                ),
                (
                    "src/other.rs",
                    "use std::cmp::max;\nfn f() { max(1, 2); }\n",
                ),
            ],
            listed: &["src/other.rs:1", "src/other.rs:2"],
        },
        Case {
            name: "read",
            files: &[
                ("src/core/util.rs", "pub fn ^read(p: u32) {}\n"),
                (
                    "src/main.rs",
                    "mod core;\nuse std::fs;\nuse crate::core::util::^read;\nfn f(p: u32) {\n    ^read(p);\n    fs::read(p);\n}\n",
                ),
            ],
            listed: &["src/main.rs:6"],
        },
        Case {
            name: "read",
            files: &[
                ("src/util.rs", "pub fn ^read() {}\npub fn other() {}\n"),
                (
                    "src/main.rs",
                    "mod util;\nuse crate::util::{^read, other};\nfn f() { ^read(); other(); }\n",
                ),
            ],
            listed: &[],
        },
        Case {
            name: "parse",
            files: &[
                ("src/inner.rs", "pub fn ^parse() {}\n"),
                (
                    "src/lib.rs",
                    "pub mod inner;\npub use inner::^parse;\npub fn f() { crate::^parse(); }\n",
                ),
            ],
            listed: &[],
        },
        Case {
            name: "make",
            files: &[(
                "src/lib.rs",
                "pub fn ^make() {}\npub fn f() { self::^make(); }\n",
            )],
            listed: &[],
        },
        Case {
            name: "new",
            files: &[
                (
                    "src/w.rs",
                    "pub struct Widget;\nimpl Widget {\n    pub fn ^new() -> Self { Widget }\n}\n",
                ),
                (
                    "src/lib.rs",
                    "mod w;\nuse w::Widget as W;\nfn f() { W::^new(); }\n",
                ),
            ],
            listed: &[],
        },
        Case {
            name: "format",
            files: &[
                (
                    "com/acme/core/Util.java",
                    "package com.acme.core;\npublic class Util {\n  public static void ^format(int x) {}\n}\n",
                ),
                (
                    "Main.java",
                    "import com.acme.core.Util;\nclass Main {\n  void f() {\n    Util.^format(1);\n    String.format(\"a\");\n  }\n}\n",
                ),
            ],
            listed: &["Main.java:5"],
        },
        Case {
            name: "info",
            files: &[(
                "Log.java",
                "class Log {\n  static void ^info(String s) {\n    Log.OUT.info(s);\n    Log.^info(s);\n  }\n}\n",
            )],
            listed: &["Log.java:3"],
        },
        Case {
            name: "close",
            files: &[(
                "Conn.java",
                "class Conn {\n  void ^close() {}\n}\nclass Sub extends Stream {\n  void f() { super.close(); }\n}\n",
            )],
            listed: &["Conn.java:5"],
        },
        Case {
            name: "f",
            files: &[(
                "Outer.java",
                "class Outer {\n  static class Inner {\n    static void ^f() {}\n  }\n  void g() { Outer.Inner.^f(); }\n}\n",
            )],
            listed: &[],
        },
        Case {
            name: "Combine",
            files: &[
                (
                    "Util.cs",
                    "namespace Acme {\n  public class Util {\n    public static void ^Combine() {}\n  }\n}\n",
                ),
                (
                    "Main.cs",
                    "using System.IO;\nusing U = Acme.Util;\nclass Main {\n  void F() {\n    U.^Combine();\n    Acme.Util.^Combine();\n    Path.Combine();\n  }\n}\n",
                ),
            ],
            listed: &["Main.cs:7"],
        },
        Case {
            name: "query",
            files: &[(
                "a.php",
                "<?php\nclass Repo {\n  function ^query() {}\n  function run() {\n    $this->^query();\n    $this->pdo->query();\n  }\n}\n",
            )],
            listed: &["a.php:6"],
        },
        Case {
            name: "close",
            files: &[(
                "a.cpp",
                "void ^close() {}\nvoid run(Conn *impl_) {\n  impl_->close();\n  ^close();\n}\n",
            )],
            listed: &["a.cpp:3"],
        },
    ];

    #[test]
    fn only_hits_that_lead_to_the_target_are_written() {
        let mut wrong = Vec::new();
        for case in CASES {
            let label = format!("{} in {}", case.name, case.files[0].0);
            let dir = tempfile::tempdir().unwrap();
            let handle = LiveIndex::empty();
            handle.write().indexed_root = Some(dir.path().to_path_buf());
            for (path, marked) in case.files {
                let source = marked.replace('^', "");
                let full = dir.path().join(path);
                std::fs::create_dir_all(full.parent().unwrap()).unwrap();
                std::fs::write(full, &source).unwrap();
                let extension = path.rsplit('.').next().unwrap();
                // `go.mod` is on disk only, as in a real index.
                let Some(language) = LanguageId::from_extension(extension) else {
                    continue;
                };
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

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

pub use super::context_bundle::{
    ContextBundleFoundView, ContextBundleReferenceView, ContextBundleSectionView,
    ContextBundleView, ImplBlockSuggestionView, TypeDependencyView,
};
#[cfg(test)]
use super::disambiguation::kind_disambiguation_tier;
pub(crate) use super::disambiguation::{
    SymbolSelectorMatch, render_symbol_selector, resolve_symbol_selector,
};
use crate::domain::index::FileClassification;
use crate::domain::{LanguageId, ReferenceKind, ReferenceRecord, SymbolKind, SymbolRecord};
// Consumed by the shared `plan_edit` (guidance::edit_plan) in every build.
#[cfg(test)]
use super::disambiguation::matches_exact_symbol_qualified_name;
pub(crate) use super::disambiguation::symbol_belongs_to_type;
use super::disambiguation::{
    is_receiver_method_call, matches_exact_symbol_reference, matches_qualified_name_from,
    parse_reference_kind_filter,
};
// Shared file-context rendering consumes this in both native and MCP builds.
pub(crate) use super::health_view::is_expected_framework_partial_parse;
pub use super::health_view::{
    AdmissionTierLookupView, EXPECTED_FRAMEWORK_PARTIAL_PARSE_REASON,
    EXPECTED_GENERATED_PARTIAL_PARSE_REASON, EXPECTED_LANGUAGE_PARTIAL_PARSE_REASON,
    EXPECTED_TEMPLATE_DSL_PARTIAL_PARSE_REASON, EXPECTED_TEST_FIXTURE_PARTIAL_PARSE_REASON,
    EXPECTED_VENDOR_PARTIAL_PARSE_REASON, HealthStats,
};
use super::search::{NoiseClass, NoisePolicy, PathScope};
use super::store::{IndexLoadSource, IndexedFile, LiveIndex, SnapshotVerifyState};

const MAX_REFERENCE_METADATA_HEADERS: usize = 32;
pub(crate) const REFERENCE_CONTEXT_LINES: usize = 1;
const MAX_REFERENCE_METADATA_HEADER_BYTES: usize = 8 * 1024;
const MAX_REFERENCE_TARGET_CANDIDATES: usize = 32;
const MAX_REFERENCE_TARGET_BYTES: usize = 6 * 1024;

// ---------------------------------------------------------------------------
// Module path resolution for find_dependents
// ---------------------------------------------------------------------------

/// Resolve the logical module path for a file based on language conventions.
///
/// Returns `None` if the file doesn't follow a recognized module convention.
///
/// Examples (Rust):
///   "src/lib.rs"              → Some("crate")
///   "src/main.rs"             → Some("crate")
///   "src/error.rs"            → Some("crate::error")
///   "src/live_index/mod.rs"   → Some("crate::live_index")
///   "src/live_index/store.rs" → Some("crate::live_index::store")
///
/// Examples (Python):
///   "src/__init__.py"         → Some("src")
///   "src/foo.py"              → Some("src.foo")
///   "src/foo/__init__.py"     → Some("src.foo")
///
/// Examples (JS/TS):
///   "src/index.js"            → Some("src")
///   "src/utils/index.ts"      → Some("src/utils")
pub(super) fn resolve_module_path(file_path: &str, language: &LanguageId) -> Option<String> {
    let path = std::path::Path::new(file_path);

    match language {
        LanguageId::Rust => {
            // Strip up to and including "src/" — handles both root projects ("src/lib.rs")
            // and workspace crates ("crates/aap-core/src/types.rs").
            let after_src: String = if let Ok(stripped) = path.strip_prefix("src") {
                stripped.to_string_lossy().into_owned()
            } else {
                // Workspace layout: find "/src/" component anywhere in path
                let normalized = file_path.replace('\\', "/");
                let src_idx = normalized.find("/src/")?;
                normalized[src_idx + 5..].to_string() // skip "/src/"
            };
            let stripped = std::path::Path::new(&after_src);
            let mut components: Vec<String> = stripped
                .components()
                .filter_map(|c| c.as_os_str().to_str().map(String::from))
                .collect();

            // Remove extension from last component
            if let Some(last) = components.last_mut()
                && let Some(stem) = std::path::Path::new(last.as_str())
                    .file_stem()
                    .and_then(|s| s.to_str())
            {
                *last = stem.to_string();
            }

            // Drop "lib", "main", "mod" — these map to their parent module
            if matches!(
                components.last().map(|s| s.as_str()),
                Some("lib" | "main" | "mod")
            ) {
                components.pop();
            }

            if components.is_empty() {
                Some("crate".to_string())
            } else {
                Some(format!("crate::{}", components.join("::")))
            }
        }
        LanguageId::Python => {
            let mut components: Vec<String> = path
                .components()
                .filter_map(|c| c.as_os_str().to_str().map(String::from))
                .collect();

            // Remove extension from last component
            if let Some(last) = components.last_mut()
                && let Some(stem) = std::path::Path::new(last.as_str())
                    .file_stem()
                    .and_then(|s| s.to_str())
            {
                *last = stem.to_string();
            }

            // Drop __init__ — maps to the package (parent directory)
            if matches!(components.last().map(|s| s.as_str()), Some("__init__")) {
                components.pop();
            }

            if components.is_empty() {
                None
            } else {
                Some(components.join("."))
            }
        }
        LanguageId::JavaScript | LanguageId::TypeScript => {
            let mut components: Vec<String> = path
                .components()
                .filter_map(|c| c.as_os_str().to_str().map(String::from))
                .collect();

            // Remove extension from last component
            if let Some(last) = components.last_mut()
                && let Some(stem) = std::path::Path::new(last.as_str())
                    .file_stem()
                    .and_then(|s| s.to_str())
            {
                *last = stem.to_string();
            }

            // Drop "index" — maps to the directory
            if matches!(components.last().map(|s| s.as_str()), Some("index")) {
                components.pop();
            }

            if components.is_empty() {
                None
            } else {
                Some(components.join("/"))
            }
        }
        _ => None,
    }
}

/// Check if an import reference in a file is a `pub use` (re-export).
///
/// Looks at the source content just before the import's byte range to find a `pub` keyword.
fn is_pub_use_import(file: &IndexedFile, reference: &ReferenceRecord) -> bool {
    if reference.kind != ReferenceKind::Import {
        return false;
    }
    // Look back from the import start to find `pub use` or `pub(crate) use`, etc.
    let start = reference.byte_range.0 as usize;
    // Grab up to 30 bytes before the reference start (enough for `pub(crate) use `)
    let lookback_start = start.saturating_sub(30);
    if lookback_start >= file.content.len() || start > file.content.len() {
        return false;
    }
    let prefix = &file.content[lookback_start..start];
    // Lossy decode: a fixed 30-byte lookback can split a multibyte UTF-8 char.
    // `from_utf8(..).unwrap_or("")` would blank the whole prefix and silently
    // report a genuine `pub use` re-export as non-public; lossy decode keeps the
    // `pub`-prefix detection intact (a split codepoint becomes U+FFFD).
    let prefix_str = String::from_utf8_lossy(prefix);
    // Check if the line containing this import starts with `pub`
    let line_start = prefix_str.rfind('\n').map(|i| i + 1).unwrap_or(0);
    let line_prefix = prefix_str[line_start..].trim_start();
    line_prefix.starts_with("pub ") || line_prefix.starts_with("pub(") || line_prefix == "pub"
}

#[cfg(test)]
thread_local! {
    static PER_FILE_DEPENDENTS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static DEPENDENT_FILES_SCANNED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static DEPENDENT_INDEX_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn with_per_file_dependents<R>(work: impl FnOnce() -> R) -> R {
    PER_FILE_DEPENDENTS.with(|flag| flag.set(true));
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work));
    PER_FILE_DEPENDENTS.with(|flag| flag.set(false));
    result.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

#[cfg(test)]
pub(crate) fn take_dependent_files_scanned() -> usize {
    DEPENDENT_FILES_SCANNED.with(|count| count.replace(0))
}

#[cfg(test)]
fn take_dependent_index_builds() -> usize {
    DEPENDENT_INDEX_BUILDS.with(|count| count.replace(0))
}

const JS_EXPORT_FORMS: [&str; 8] = [
    "{ ",
    "",
    "default ",
    "function ",
    "class ",
    "const ",
    "interface ",
    "type ",
];

fn starts_with_whole_word(text: &[u8], word: &str) -> bool {
    text.starts_with(word.as_bytes())
        && text
            .get(word.len())
            .is_none_or(|next| !(next.is_ascii_alphanumeric() || *next == b'_'))
}

const MAX_IMPORT_TEXT_SEPARATORS: usize = 32;

fn scan_files<'f, 's>(
    files: &'f HashMap<String, Arc<IndexedFile>>,
    among: Option<&'s [&'f str]>,
) -> Box<dyn Iterator<Item = (&'f String, &'f Arc<IndexedFile>)> + 's>
where
    'f: 's,
{
    match among {
        None => Box::new(files.iter()),
        Some(paths) => Box::new(paths.iter().filter_map(|path| files.get_key_value(*path))),
    }
}

fn bounded_import_segments(text: &str) -> Option<Vec<&str>> {
    let separators: Vec<usize> = text
        .bytes()
        .enumerate()
        .filter(|(_, byte)| matches!(byte, b'/' | b':' | b'.'))
        .map(|(position, _)| position)
        .collect();
    if separators.len() > MAX_IMPORT_TEXT_SEPARATORS {
        return None;
    }
    let ends: Vec<usize> = separators
        .iter()
        .copied()
        .chain(std::iter::once(text.len()))
        .collect();
    let segments = std::iter::once(0)
        .chain(separators.iter().map(|position| position + 1))
        .flat_map(|start| {
            ends.iter()
                .filter(move |end| **end >= start)
                .map(move |end| &text[start..*end])
        })
        .collect();
    Some(segments)
}

#[derive(Default)]
struct DependentCandidates<'a> {
    importers: HashMap<&'a str, HashSet<&'a str>>,
    wildcard: HashSet<&'a str>,
    qualified_calls: HashMap<&'a str, HashSet<&'a str>>,
    type_usages: HashMap<&'a str, HashSet<&'a str>>,
}

impl<'a> DependentCandidates<'a> {
    fn build(files: &'a HashMap<String, Arc<IndexedFile>>) -> Self {
        let mut key_owners: HashMap<String, Vec<&'a str>> = HashMap::new();
        for (path, file) in files {
            let stem = std::path::Path::new(path)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(path.as_str());
            key_owners
                .entry(stem.to_string())
                .or_default()
                .push(path.as_str());
            let file_path = std::path::Path::new(path);
            if file.language == LanguageId::Rust
                && file_path.file_name().and_then(|name| name.to_str()) == Some("mod.rs")
                && let Some(module) = file_path.parent().and_then(|parent| parent.file_name())
                && let Some(module) = module.to_str()
            {
                key_owners.entry(module.to_string()).or_default().push(path);
            }
            if let Some(module_path) = resolve_module_path(path, &file.language) {
                if let Some(tail) = module_path.strip_prefix("crate::") {
                    key_owners.entry(tail.to_string()).or_default().push(path);
                }
                key_owners.entry(module_path).or_default().push(path);
            }
        }

        let mut candidates = Self::default();
        for (path, file) in files {
            let path = path.as_str();
            for reference in &file.references {
                match reference.kind {
                    ReferenceKind::Import => {
                        candidates.add_importer(&key_owners, file, path, reference);
                    }
                    ReferenceKind::Call if reference.qualified_name.is_some() => {
                        candidates
                            .qualified_calls
                            .entry(reference.name.as_str())
                            .or_default()
                            .insert(path);
                    }
                    ReferenceKind::TypeUsage => {
                        candidates
                            .type_usages
                            .entry(reference.name.as_str())
                            .or_default()
                            .insert(path);
                    }
                    _ => {}
                }
            }
        }
        candidates
    }

    fn add_importer(
        &mut self,
        key_owners: &HashMap<String, Vec<&'a str>>,
        file: &'a IndexedFile,
        path: &'a str,
        reference: &'a ReferenceRecord,
    ) {
        let mut owners: Vec<&'a str> = Vec::new();
        if file.language == LanguageId::Python
            && let Some(qualified) = reference.qualified_name.as_deref()
            && qualified.starts_with('.')
            && let Some(resolved) = resolve_python_relative_import(path, qualified)
            && let Some(found) = key_owners.get(resolved.as_str())
        {
            owners.extend(found);
        }
        let texts =
            std::iter::once(reference.name.as_str()).chain(reference.qualified_name.as_deref());
        for text in texts {
            let Some(segments) = bounded_import_segments(text) else {
                self.wildcard.insert(path);
                continue;
            };
            for segment in segments {
                if let Some(found) = key_owners.get(segment) {
                    owners.extend(found);
                }
            }
        }
        for owner in owners {
            self.importers.entry(owner).or_default().insert(path);
        }
    }

    fn importers_of(&self, target_path: &str) -> Vec<&'a str> {
        let mut paths: Vec<&'a str> = self
            .importers
            .get(target_path)
            .into_iter()
            .flatten()
            .chain(&self.wildcard)
            .copied()
            .collect();
        paths.sort_unstable();
        paths.dedup();
        paths
    }

    fn for_target(
        &self,
        target_path: &str,
        target_language: &LanguageId,
        exported_names: &HashSet<String>,
    ) -> Vec<&'a str> {
        let typed = matches!(target_language, LanguageId::CSharp | LanguageId::Java);
        let mut paths = self.importers_of(target_path);
        for name in exported_names {
            if let Some(found) = self.qualified_calls.get(name.as_str()) {
                paths.extend(found);
            }
            if typed && let Some(found) = self.type_usages.get(name.as_str()) {
                paths.extend(found);
            }
        }
        paths.sort_unstable();
        paths.dedup();
        paths
    }
}

/// Find files that re-export symbols from `target_module_path` via `pub use`.
///
/// Returns the file paths of re-exporter files.
fn find_reexporters<'a>(
    files: &'a std::collections::HashMap<String, Arc<IndexedFile>>,
    among: Option<&[&'a str]>,
    target_path: &str,
    target_module_path: Option<&str>,
    target_language: &LanguageId,
    target_stem: &str,
) -> Vec<&'a str> {
    if *target_language != LanguageId::Rust {
        return vec![];
    }

    let mut reexporters = Vec::new();
    for (file_path, file) in scan_files(files, among) {
        if file_path.as_str() == target_path {
            continue;
        }
        if file.language != *target_language {
            continue;
        }
        for reference in &file.references {
            if matches_target_import(
                files,
                file,
                target_language,
                reference,
                target_stem,
                target_module_path,
                target_path,
            ) && is_pub_use_import(file, reference)
            {
                reexporters.push(file_path.as_str());
                break;
            }
        }
    }
    reexporters.sort_unstable();
    reexporters
}

fn declared_scope(file: &IndexedFile) -> Option<String> {
    let content = String::from_utf8_lossy(&file.content);
    match file.language {
        LanguageId::CSharp => parse_declared_scope(&content, "namespace"),
        LanguageId::Java => parse_declared_scope(&content, "package"),
        _ => None,
    }
}

fn parse_declared_scope(content: &str, keyword: &str) -> Option<String> {
    content.lines().find_map(|line| {
        let trimmed = line
            .trim_start_matches('\u{feff}')
            .split("//")
            .next()
            .unwrap_or("")
            .trim();
        let rest = trimmed.strip_prefix(keyword)?.trim_start();
        let scope: String = rest
            .chars()
            .take_while(|ch| ch.is_ascii_alphanumeric() || *ch == '_' || *ch == '.')
            .collect();
        if scope.is_empty() { None } else { Some(scope) }
    })
}

fn imported_scope(language: &LanguageId, reference: &ReferenceRecord) -> Option<String> {
    if reference.kind != ReferenceKind::Import {
        return None;
    }

    let qualified_name = reference
        .qualified_name
        .as_deref()
        .unwrap_or(reference.name.as_str());
    if qualified_name.is_empty() {
        return None;
    }
    match language {
        LanguageId::CSharp => Some(qualified_name.to_string()),
        LanguageId::Java => {
            let trimmed = qualified_name.trim_end_matches(".*");
            match trimmed.rsplit_once('.') {
                Some((scope, _)) if !scope.is_empty() => Some(scope.to_string()),
                _ if !trimmed.is_empty() => Some(trimmed.to_string()),
                _ => None,
            }
        }
        _ => None,
    }
}

fn can_match_type_dependents(
    dependent_file: &IndexedFile,
    target_language: &LanguageId,
    target_scope: Option<&str>,
) -> bool {
    if &dependent_file.language != target_language {
        return false;
    }

    match target_language {
        LanguageId::CSharp | LanguageId::Java => {
            let Some(target_scope) = target_scope else {
                return true;
            };

            if declared_scope(dependent_file).as_deref() == Some(target_scope) {
                return true;
            }

            dependent_file
                .references
                .iter()
                .filter_map(|reference| imported_scope(&dependent_file.language, reference))
                .any(|scope| scope == target_scope)
        }
        _ => false,
    }
}

fn same_parent_dir(a: &str, b: &str) -> bool {
    let norm_a = a.replace('\\', "/");
    let norm_b = b.replace('\\', "/");
    let dir_a = norm_a.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
    let dir_b = norm_b.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
    dir_a == dir_b
}

fn csharp_namespace_in_scope(
    ref_file: &IndexedFile,
    target_ns: Option<&str>,
    global_usings: &HashSet<String>,
) -> bool {
    let Some(ns) = target_ns else {
        return true;
    };
    if let Some(decl) = declared_scope(ref_file)
        && (decl == ns || decl.starts_with(&format!("{ns}.")))
    {
        return true;
    }
    if global_usings.contains(ns) {
        return true;
    }
    ref_file
        .references
        .iter()
        .filter_map(|r| imported_scope(&LanguageId::CSharp, r))
        .any(|s| s == ns)
}

/// Same-name uses a `path`-scoped query could neither tie to its symbol nor rule out.
#[derive(Default)]
pub(crate) struct UnprovenUses<'a> {
    pub(crate) uses: Vec<(&'a str, &'a ReferenceRecord)>,
    /// Calls on a receiver in files with no link to the symbol.
    pub(crate) unlinked: Vec<(&'a str, &'a ReferenceRecord)>,
}

/// A Kotlin call on a receiver other than `this`.
fn is_unproven_kotlin_call(file: &IndexedFile, reference: &ReferenceRecord) -> bool {
    if file.language != LanguageId::Kotlin || reference.kind != ReferenceKind::Call {
        return false;
    }
    let receiver = file
        .content
        .get(..reference.byte_range.0 as usize)
        .and_then(|before| before.trim_ascii_end().strip_suffix(b"."))
        // `0..count()` is a range, not a receiver.
        .filter(|before| !before.ends_with(b"."));
    receiver.is_some_and(|receiver| {
        receiver
            .trim_ascii_end()
            .strip_suffix(b"this")
            .is_none_or(|before| {
                before
                    .last()
                    .is_some_and(|&byte| is_ident_byte(byte) || !byte.is_ascii() || byte == b'.')
            })
    })
}

/// Whether the Rust use `reference` of `name` could be the symbol in `container`,
/// which declares or implements `target_trait`.
fn is_possible_rust_use(
    ref_file: &IndexedFile,
    reference: &ReferenceRecord,
    name: &str,
    container: Option<&(String, bool)>,
    target_trait: Option<&str>,
    modules: &HashMap<String, Vec<&IndexedFile>>,
) -> bool {
    if !matches!(
        reference.kind,
        ReferenceKind::Call | ReferenceKind::ValueUse
    ) {
        return false;
    }
    let by_receiver = is_receiver_method_call(ref_file, reference);
    let used = reference.qualified_name.as_deref().unwrap_or(name);
    let owner = used
        .rsplit_once("::")
        .map(|(owner, _)| owner.rsplit("::").next().unwrap_or(owner));
    if let Some((target_type, generic)) = container {
        // A trait or a type parameter as qualifier reaches any implementation.
        let through_trait = || {
            let (Some(owner), Some(target_trait)) = (owner, target_trait) else {
                return false;
            };
            let owner = ref_file.alias_map.get(owner).map_or(owner, String::as_str);
            target_trait
                .split(|c: char| !c.is_alphanumeric() && c != '_')
                .any(|word| word == owner)
                || is_rust_type_parameter(ref_file, reference, owner)
        };
        return !matches!(
            classify_call_receiver(ref_file, reference, target_type, *generic),
            ReceiverCheck::Contradicted
        ) || through_trait();
    }
    if by_receiver || owner.is_some_and(|owner| owner.starts_with(char::is_uppercase)) {
        return false;
    }
    let leads = |path: &str, at: &ReferenceRecord| {
        let root = path.split("::").next();
        !matches!(root, Some("std" | "core" | "alloc"))
            && rust_path_may_reexport(ref_file, at, path, modules)
    };
    if let Some(external) = used.strip_prefix("::") {
        return leads(external, reference);
    }
    let first = used.split("::").next().unwrap_or(used);
    let rest = &used[first.len()..];
    let original = ref_file.alias_map.get(first);
    let root = original.map_or(first, String::as_str);
    let contains = |outer: (u32, u32), inner: (u32, u32)| outer.0 <= inner.0 && inner.1 <= outer.1;
    let enclosing = super::disambiguation::inline_modules(ref_file, reference.byte_range);
    let globs = rust_globs(ref_file);
    // An item is visible in its own module and function only; `use super::*`
    // adds what the module around declares.
    for depth in (0..=enclosing.len()).rev() {
        let visible = |range: (u32, u32)| {
            super::disambiguation::inline_modules(ref_file, range) == enclosing[..depth]
                && ref_file
                    .symbols
                    .iter()
                    .filter(|outer| {
                        matches!(outer.kind, SymbolKind::Function | SymbolKind::Method)
                            && outer.byte_range != range
                            && contains(outer.byte_range, range)
                    })
                    .all(|outer| contains(outer.byte_range, reference.byte_range))
        };
        let mut imports = ref_file
            .references
            .iter()
            .filter(|import| import.kind == ReferenceKind::Import && visible(import.byte_range))
            .filter_map(|import| {
                let path = import.qualified_name.as_deref().unwrap_or(&import.name);
                let path = path.strip_suffix("::self").unwrap_or(path);
                (path.rsplit("::").next() == Some(root)).then_some((import, path))
            })
            .peekable();
        if imports.peek().is_some() {
            return imports.any(|(import, path)| leads(&format!("{path}{rest}"), import));
        }
        let declares = |kind: SymbolKind, name: &str| {
            ref_file.symbols.iter().any(|symbol| {
                symbol.kind == kind
                    && symbol.name == name
                    && visible(symbol.byte_range)
                    && enclosing_container_type(ref_file, symbol).is_none()
            })
        };
        if rest.is_empty() {
            if declares(SymbolKind::Function, name) {
                return false;
            }
        } else if declares(SymbolKind::Module, first) {
            let up = "super::".repeat(enclosing.len() - depth);
            return leads(&format!("self::{up}{used}"), reference);
        }
        if !globs.contains(&"super") {
            break;
        }
    }
    if rest.is_empty() {
        return globs.iter().any(|path| *path != "super");
    }
    original.is_some() || leads(used, reference)
}

/// Whether an item around `reference` declares the type parameter `name`.
fn is_rust_type_parameter(file: &IndexedFile, reference: &ReferenceRecord, name: &str) -> bool {
    file.symbols.iter().any(|item| {
        let keyword = match item.kind {
            SymbolKind::Function | SymbolKind::Method => "fn ",
            SymbolKind::Impl => "impl",
            SymbolKind::Trait => "trait ",
            _ => return false,
        };
        if item.byte_range.0 > reference.byte_range.0 || reference.byte_range.1 > item.byte_range.1
        {
            return false;
        }
        let source = file
            .content
            .get(item.byte_range.0 as usize..item.byte_range.1 as usize)
            .map(String::from_utf8_lossy)
            .unwrap_or_default();
        let header = source.split('{').next().unwrap_or_default();
        let Some(parameters) = header.split_once(keyword).and_then(|(_, rest)| {
            rest.trim_start()
                .trim_start_matches(|c: char| c.is_alphanumeric() || c == '_')
                .strip_prefix('<')
        }) else {
            return false;
        };
        let mut depth = 0usize;
        let mut previous = ' ';
        let mut starts = true;
        for (at, c) in parameters.char_indices() {
            if starts && !c.is_whitespace() {
                starts = false;
                let declared = parameters[at..]
                    .split(|c: char| !c.is_alphanumeric() && c != '_')
                    .next();
                if declared == Some(name) {
                    return true;
                }
            }
            match c {
                '<' | '(' | '[' => depth += 1,
                '>' if previous == '-' => {}
                '>' | ')' | ']' if depth == 0 => break,
                '>' | ')' | ']' => depth -= 1,
                ',' if depth == 0 => starts = true,
                _ => {}
            }
            previous = c;
        }
        false
    })
}

/// The path step before each `::*` in `file`; the index keeps no glob imports.
fn rust_globs(file: &IndexedFile) -> Vec<&str> {
    let text = std::str::from_utf8(&file.content).unwrap_or_default();
    text.match_indices("::*")
        .map(|(at, _)| {
            let before = &text[..at];
            let head = before.trim_end_matches(|c: char| c.is_alphanumeric() || c == '_');
            let step = &before[head.len()..];
            let at = at as u32;
            // `super::super::*`, or `super::*` outside an inline module, opens
            // a module of another file.
            if step == "super"
                && (head.ends_with("::")
                    || super::disambiguation::inline_modules(file, (at, at + 1)).is_empty())
            {
                ""
            } else {
                step
            }
        })
        .collect()
}

/// Whether the module that `path`, written at `reference` in `file`, names could
/// pass on a function of another module. A module the index cannot find could.
fn rust_path_may_reexport(
    file: &IndexedFile,
    reference: &ReferenceRecord,
    path: &str,
    modules: &HashMap<String, Vec<&IndexedFile>>,
) -> bool {
    let absolute = super::disambiguation::resolve_rust_relative_path(file, reference, path)
        .unwrap_or_else(|| path.to_string());
    let Some((module, leaf)) = absolute.rsplit_once("::") else {
        return true;
    };
    modules.get(module).is_none_or(|files| {
        files.iter().any(|file| {
            !rust_globs(file).is_empty()
                || file
                    .references
                    .iter()
                    .any(|import| import.kind == ReferenceKind::Import && import.name == leaf)
        })
    })
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn skip_ws_inline(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\r') {
        i += 1;
    }
    i
}

/// Inspect whether `container`'s header declares generic type parameters (`<...>` or `[...]`)
/// immediately after `type_name`.
fn container_has_generic_params(
    file: &IndexedFile,
    container: &SymbolRecord,
    type_name: &str,
) -> bool {
    let start = (container.byte_range.0 as usize).min(file.content.len());
    let end = (container.byte_range.1 as usize)
        .min(file.content.len())
        .min(start.saturating_add(240));
    let header = String::from_utf8_lossy(&file.content[start..end]);
    let bytes = header.as_bytes();
    let needle = type_name.as_bytes();
    let mut pos = 0usize;
    while pos + needle.len() <= bytes.len() {
        if &bytes[pos..pos + needle.len()] == needle {
            let prev_ok = pos == 0 || !is_ident_byte(bytes[pos - 1]);
            let after = pos + needle.len();
            let next_ok = after == bytes.len() || !is_ident_byte(bytes[after]);
            if prev_ok && next_ok {
                let k = skip_ws_inline(bytes, after);
                return k < bytes.len() && bytes[k] == b'<';
            }
        }
        pos += 1;
    }
    false
}

/// Return `(type_name, has_generic_params)` for the innermost type/impl container
/// enclosing `symbol` (including Go method receivers `func (r *Type) Name`).
fn enclosing_container_type(file: &IndexedFile, symbol: &SymbolRecord) -> Option<(String, bool)> {
    if file.language == LanguageId::Go && symbol.kind == SymbolKind::Method {
        let start = (symbol.byte_range.0 as usize).min(file.content.len());
        let end = (symbol.byte_range.1 as usize)
            .min(file.content.len())
            .min(start.saturating_add(200));
        let sig = String::from_utf8_lossy(&file.content[start..end]);
        if let Some(after_func) = sig.strip_prefix("func") {
            let trimmed = after_func.trim_start();
            if let Some(rest) = trimmed.strip_prefix('(')
                && let Some((recv_spec, _)) = rest.split_once(')')
            {
                let ty_part = recv_spec
                    .split_whitespace()
                    .last()
                    .unwrap_or("")
                    .trim_start_matches('*');
                let (base, has_gen) = match ty_part.split_once('[') {
                    Some((b, _)) => (b.trim(), true),
                    None => (ty_part.trim(), false),
                };
                if !base.is_empty() {
                    return Some((base.to_string(), has_gen));
                }
            }
        }
    }

    let mut best: Option<&SymbolRecord> = None;
    for cand in &file.symbols {
        if cand.byte_range == symbol.byte_range {
            continue;
        }
        if cand.line_range.0 <= symbol.line_range.0
            && symbol.line_range.1 <= cand.line_range.1
            && super::disambiguation::container_target_type(cand).is_some()
            && best.is_none_or(|prev| cand.line_range.0 >= prev.line_range.0)
        {
            best = Some(cand);
        }
    }
    let container = best?;
    let ty = super::disambiguation::container_target_type(container)?.to_string();
    let is_gen = container_has_generic_params(file, container, &ty);
    Some((ty, is_gen))
}

fn is_non_type_keyword(word: &str) -> bool {
    matches!(
        word,
        "var"
            | "let"
            | "const"
            | "val"
            | "def"
            | "fn"
            | "func"
            | "return"
            | "await"
            | "new"
            | "public"
            | "private"
            | "protected"
            | "internal"
            | "static"
            | "readonly"
            | "async"
            | "sealed"
            | "override"
            | "virtual"
            | "abstract"
            | "partial"
            | "class"
            | "struct"
            | "interface"
            | "enum"
            | "using"
            | "import"
            | "package"
            | "namespace"
            | "if"
            | "else"
            | "for"
            | "foreach"
            | "while"
            | "switch"
            | "case"
            | "yield"
            | "throw"
            | "in"
            | "out"
            | "ref"
            | "params"
    )
}

/// Check whether `file.content` mentions `target_ty` as a whole identifier token,
/// honoring `target_is_generic` (`Type<...>` vs non-generic `Type`) in C#/Java.
fn file_mentions_type_token(file: &IndexedFile, target_ty: &str, target_is_generic: bool) -> bool {
    let bytes = &file.content;
    let needle = target_ty.as_bytes();
    if needle.is_empty() || bytes.len() < needle.len() {
        return false;
    }
    let check_arity = matches!(file.language, LanguageId::CSharp | LanguageId::Java);
    let mut pos = 0usize;
    while pos + needle.len() <= bytes.len() {
        if &bytes[pos..pos + needle.len()] == needle {
            let prev_ok = pos == 0 || !is_ident_byte(bytes[pos - 1]);
            let after = pos + needle.len();
            let next_ok = after == bytes.len() || !is_ident_byte(bytes[after]);
            if prev_ok && next_ok {
                if !check_arity {
                    return true;
                }
                let k = skip_ws_inline(bytes, after);
                let has_angle = k < bytes.len() && bytes[k] == b'<';
                if has_angle == target_is_generic {
                    return true;
                }
            }
        }
        pos += 1;
    }
    false
}

/// Resolve explicit type declaration for `ident` in `file` (field, parameter, or local).
/// Returns `Some((base_type_name, has_generic_args))` when an explicit declaration is present.
fn find_explicit_decl_type_in_file(file: &IndexedFile, ident: &str) -> Option<(String, bool)> {
    let text = String::from_utf8_lossy(&file.content);
    for raw_line in text.lines() {
        let line = raw_line.split("//").next().unwrap_or("");
        if !line.contains(ident) {
            continue;
        }
        let bytes = line.as_bytes();
        let needle = ident.as_bytes();
        let mut pos = 0usize;
        while pos + needle.len() <= bytes.len() {
            if &bytes[pos..pos + needle.len()] == needle {
                let prev_ok = pos == 0 || !is_ident_byte(bytes[pos - 1]);
                let after = pos + needle.len();
                let next_ok = after == bytes.len() || !is_ident_byte(bytes[after]);
                if prev_ok && next_ok {
                    match file.language {
                        LanguageId::Rust
                        | LanguageId::TypeScript
                        | LanguageId::JavaScript
                        | LanguageId::Python
                        | LanguageId::Kotlin => {
                            // `ident: [&mut ]Type<...>`
                            let k = skip_ws_inline(bytes, after);
                            if k < bytes.len()
                                && bytes[k] == b':'
                                && bytes.get(k + 1) != Some(&b':')
                            {
                                let mut t = line[k + 1..].trim_start();
                                for pfx in ["&mut ", "&", "readonly "] {
                                    if let Some(rest) = t.strip_prefix(pfx) {
                                        t = rest.trim_start();
                                    }
                                }
                                let ty_ident: String = t
                                    .chars()
                                    .take_while(|c| {
                                        c.is_ascii_alphanumeric() || *c == '_' || *c == ':'
                                    })
                                    .collect();
                                let base = ty_ident.rsplit("::").next().unwrap_or(&ty_ident);
                                if !base.is_empty() && !is_non_type_keyword(base) {
                                    let rem = t[ty_ident.len()..].trim_start();
                                    return Some((base.to_string(), rem.starts_with('<')));
                                }
                            }
                        }
                        LanguageId::Go => {
                            // `ident *Type` or `ident Type` in parameter/var list
                            let k = skip_ws_inline(bytes, after);
                            if k > after && k < bytes.len() {
                                let t = line[k..].trim_start_matches('*');
                                let ty_ident: String = t
                                    .chars()
                                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                                    .collect();
                                if !ty_ident.is_empty()
                                    && ty_ident.as_bytes()[0].is_ascii_uppercase()
                                    && !is_non_type_keyword(&ty_ident)
                                {
                                    let rem = t[ty_ident.len()..].trim_start();
                                    return Some((ty_ident, rem.starts_with('[')));
                                }
                            }
                        }
                        _ => {}
                    }

                    if matches!(file.language, LanguageId::CSharp | LanguageId::Java) && pos > 0 {
                        // Walk left of `ident`: `TypeName(<...>)?[?] ident`
                        let left = line[..pos].trim_end();
                        if !left.ends_with('.') && !left.ends_with("::") {
                            let left = left.strip_suffix('?').unwrap_or(left).trim_end();
                            let (before_gen, has_gen) = if left.ends_with('>') {
                                let mut depth = 0i32;
                                let mut open_idx = None;
                                for (idx, ch) in left.char_indices().rev() {
                                    if ch == '>' {
                                        depth += 1;
                                    } else if ch == '<' {
                                        depth -= 1;
                                        if depth == 0 {
                                            open_idx = Some(idx);
                                            break;
                                        }
                                    }
                                }
                                match open_idx {
                                    Some(idx) => (left[..idx].trim_end(), true),
                                    None => ("", false),
                                }
                            } else {
                                (left, false)
                            };
                            let ty_ident: String = before_gen
                                .chars()
                                .rev()
                                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                                .collect::<String>()
                                .chars()
                                .rev()
                                .collect();
                            if !ty_ident.is_empty()
                                && ty_ident.as_bytes()[0].is_ascii_uppercase()
                                && !is_non_type_keyword(&ty_ident)
                            {
                                return Some((ty_ident, has_gen));
                            }
                        }
                    }
                }
            }
            pos += 1;
        }
    }
    None
}

enum ReceiverCheck {
    Exact,
    Contradicted,
    Unknown,
}

/// Inspect the receiver expression immediately preceding `reference` in `ref_file`.
fn classify_call_receiver(
    ref_file: &IndexedFile,
    reference: &ReferenceRecord,
    target_ty: &str,
    target_is_generic: bool,
) -> ReceiverCheck {
    if ref_file.content.is_empty() {
        return ReceiverCheck::Unknown;
    }
    let call_start = (reference.byte_range.0 as usize).min(ref_file.content.len());
    let line_start = ref_file.content[..call_start]
        .iter()
        .rposition(|b| *b == b'\n')
        .map(|i| i + 1)
        .unwrap_or(0);
    let prefix = String::from_utf8_lossy(&ref_file.content[line_start..call_start]);
    let trimmed = prefix.trim_end();
    let check_arity = matches!(ref_file.language, LanguageId::CSharp | LanguageId::Java);
    let matches_target = |ty: &str, has_gen: bool| -> bool {
        ty == target_ty && (!check_arity || has_gen == target_is_generic)
    };

    // `Type::method(...)`
    if let Some(before_colons) = trimmed.strip_suffix("::") {
        let seg: String = before_colons
            .trim_end()
            .chars()
            .rev()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        if seg.is_empty() || seg == "Self" || seg == "self" {
            return ReceiverCheck::Unknown;
        }
        return if seg == target_ty {
            ReceiverCheck::Exact
        } else {
            ReceiverCheck::Contradicted
        };
    }

    // Unqualified `Method(...)` (no `.` before call)
    let Some(before_dot) = trimmed.strip_suffix('.') else {
        let enc = reference
            .enclosing_symbol_index
            .and_then(|idx| ref_file.symbols.get(idx as usize))
            .and_then(|sym| enclosing_container_type(ref_file, sym));
        if let Some((enc_ty, enc_gen)) = enc {
            if matches_target(&enc_ty, enc_gen) {
                return ReceiverCheck::Exact;
            }
            let derives = ref_file.references.iter().any(|r| {
                r.kind == ReferenceKind::Implements
                    && r.name == target_ty
                    && r.qualified_name.as_deref() == Some(enc_ty.as_str())
            });
            return if derives {
                ReceiverCheck::Exact
            } else {
                ReceiverCheck::Contradicted
            };
        }
        return ReceiverCheck::Contradicted;
    };

    let recv = before_dot
        .trim_end()
        .trim_end_matches(['!', '?'])
        .trim_end();

    let trailing_ident: String = recv
        .chars()
        .rev()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    let before_trailing = recv[..recv.len() - trailing_ident.len()].trim_end();
    let is_standalone_ident =
        !trailing_ident.is_empty() && !before_trailing.ends_with(['.', ':', ')', '>', ']']);

    // 1. `this` / `self` / `base` / `super`
    if is_standalone_ident && matches!(trailing_ident.as_str(), "this" | "self" | "base" | "super")
    {
        let enc = reference
            .enclosing_symbol_index
            .and_then(|idx| ref_file.symbols.get(idx as usize))
            .and_then(|sym| enclosing_container_type(ref_file, sym));
        if let Some((enc_ty, enc_gen)) = enc {
            if matches_target(&enc_ty, enc_gen) {
                return ReceiverCheck::Exact;
            }
            let derives = ref_file.references.iter().any(|r| {
                r.kind == ReferenceKind::Implements
                    && r.name == target_ty
                    && r.qualified_name.as_deref() == Some(enc_ty.as_str())
            });
            return if derives {
                ReceiverCheck::Exact
            } else {
                ReceiverCheck::Contradicted
            };
        }
        return ReceiverCheck::Unknown;
    }

    // 2. Explicit cast `((Type<...>?)expr)`
    if recv.ends_with(')')
        && let Some(open_outer) = recv.rfind("((")
    {
        let inner = &recv[open_outer + 2..];
        if let Some((cast_ty_raw, _)) = inner.split_once(')') {
            let cast_trimmed = cast_ty_raw.trim().trim_end_matches('?');
            let (base, has_gen) = match cast_trimmed.split_once('<') {
                Some((b, _)) => (b.trim(), true),
                None => (cast_trimmed, false),
            };
            if !base.is_empty() && base.as_bytes()[0].is_ascii_uppercase() {
                return if matches_target(base, has_gen) {
                    ReceiverCheck::Exact
                } else {
                    ReceiverCheck::Contradicted
                };
            }
        }
    }
    if recv.ends_with(')')
        && let Some(open_p) = recv.rfind('(')
    {
        let fn_tok: String = recv[..open_p]
            .trim_end()
            .chars()
            .rev()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        if let Some(conv_ty) = fn_tok.strip_prefix("As")
            && !conv_ty.is_empty()
            && conv_ty.as_bytes()[0].is_ascii_uppercase()
            && conv_ty != target_ty
            && conv_ty != "Pipeline"
        {
            return ReceiverCheck::Contradicted;
        }
    }

    // 3. `Type.StaticProp` chain (e.g. `ResiliencePipeline.Empty` vs `ResiliencePipeline<string>.Empty`)
    if let Some((head, prop)) = recv.rsplit_once('.') {
        let prop_trimmed = prop.trim();
        if !prop_trimmed.is_empty()
            && prop_trimmed
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            let head_trimmed = head.trim();
            let (base_raw, has_gen) = if head_trimmed.ends_with('>') {
                match head_trimmed.rsplit_once('<') {
                    Some((b, _)) => (b.trim(), true),
                    None => (head_trimmed, false),
                }
            } else {
                (head_trimmed, false)
            };
            let ty_ident: String = base_raw
                .chars()
                .rev()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect::<String>()
                .chars()
                .rev()
                .collect();
            if !ty_ident.is_empty() && ty_ident.as_bytes()[0].is_ascii_uppercase() {
                if matches_target(&ty_ident, has_gen) {
                    return ReceiverCheck::Exact;
                }
                if let Some((decl_ty, decl_gen)) =
                    find_explicit_decl_type_in_file(ref_file, &ty_ident)
                {
                    return if matches_target(&decl_ty, decl_gen) {
                        ReceiverCheck::Exact
                    } else {
                        ReceiverCheck::Contradicted
                    };
                }
                if ty_ident == target_ty {
                    return ReceiverCheck::Contradicted;
                }
            }
        }
    }

    // 4. Direct identifier receiver `ident.Method(...)` (field, parameter, local, or static class)
    if is_standalone_ident {
        let ident = &trailing_ident;
        if let Some((decl_ty, decl_gen)) = find_explicit_decl_type_in_file(ref_file, ident) {
            if matches_target(&decl_ty, decl_gen) {
                return ReceiverCheck::Exact;
            }
            let derives = ref_file.references.iter().any(|r| {
                r.kind == ReferenceKind::Implements
                    && r.name == target_ty
                    && r.qualified_name.as_deref() == Some(decl_ty.as_str())
            });
            return if derives {
                ReceiverCheck::Exact
            } else {
                ReceiverCheck::Contradicted
            };
        }
        if ident.as_bytes()[0].is_ascii_uppercase() && matches_target(ident, false) {
            return ReceiverCheck::Exact;
        }
    }

    ReceiverCheck::Unknown
}

fn ends_with_separated(text: &str, sep: &str, needle: &str) -> bool {
    text.strip_suffix(needle)
        .is_some_and(|head| head.ends_with(sep))
}

fn starts_with_separated(text: &str, needle: &str, sep: &str) -> bool {
    text.strip_prefix(needle)
        .is_some_and(|rest| rest.starts_with(sep))
}

fn contains_wrapped(text: &str, sep: &str, needle: &str) -> bool {
    text.contains(needle)
        && text.char_indices().any(|(start, _)| {
            text[start..]
                .strip_prefix(sep)
                .and_then(|rest| rest.strip_prefix(needle))
                .is_some_and(|rest| rest.starts_with(sep))
        })
}

fn matches_target_stem(text: &str, stem: &str) -> bool {
    text == stem
        || ends_with_separated(text, "/", stem)
        || ends_with_separated(text, "::", stem)
        || ends_with_separated(text, ".", stem)
        || contains_wrapped(text, "/", stem)
        || contains_wrapped(text, "::", stem)
        // Relative imports: `index::Thing` matches stem "index"
        || starts_with_separated(text, stem, "::")
        || starts_with_separated(text, stem, "/")
        || starts_with_separated(text, stem, ".")
}

fn matches_target_module(language: &LanguageId, text: &str, module_path: Option<&str>) -> bool {
    let Some(module_path) = module_path else {
        return false;
    };

    let module_sep = match language {
        LanguageId::Python => ".",
        LanguageId::JavaScript | LanguageId::TypeScript => "/",
        _ => "::",
    };

    if text == module_path || starts_with_separated(text, module_path, module_sep) {
        return true;
    }

    if *language == LanguageId::Rust
        && let Some(tail) = module_path.strip_prefix("crate::")
    {
        return text == tail
            || ends_with_separated(text, "::", tail)
            || contains_wrapped(text, "::", tail);
    }

    false
}

/// Returns `true` when an import written in `importer_language` could plausibly
/// resolve to a file written in `target_language`.
///
/// Import resolution is language-scoped: a Python `import gguf` resolves within
/// the Python module namespace, never to a Rust `gguf.rs`; a Rust `use gguf`
/// resolves within the crate, never to a Python `gguf.py`. Bare module names are
/// frequently shared across unrelated languages in mixed monorepos (e.g. a Rust
/// `launcher/src/gguf.rs` alongside a Python `gguf` package), so matching imports
/// to a target file without checking language conflates them.
///
/// The only genuine cross-language interop for bare-module imports is the
/// JavaScript/TypeScript family, where a `.js` file may import a `.ts` module and
/// vice versa; those are treated as mutually compatible.
pub(crate) fn import_languages_compatible(
    importer_language: &LanguageId,
    target_language: &LanguageId,
) -> bool {
    if importer_language == target_language {
        return true;
    }

    matches!(
        (importer_language, target_language),
        (LanguageId::JavaScript, LanguageId::TypeScript)
            | (LanguageId::TypeScript, LanguageId::JavaScript)
    )
}

fn matches_target_import(
    files: &HashMap<String, Arc<IndexedFile>>,
    importer: &IndexedFile,
    target_language: &LanguageId,
    reference: &ReferenceRecord,
    stem: &str,
    module_path: Option<&str>,
    target_path: &str,
) -> bool {
    let importer_language = &importer.language;
    let importer_path = importer.relative_path.as_str();
    if reference.kind != ReferenceKind::Import {
        return false;
    }

    // Import resolution is language-scoped. A bare module name shared across
    // unrelated languages (e.g. Python `import gguf` vs. Rust `gguf.rs`) must not
    // be treated as a dependency edge.
    if !import_languages_compatible(importer_language, target_language) {
        return false;
    }

    // Python relative imports (`from .b import f`) carry their leading
    // import_prefix dots in `qualified_name` (".b", "..pkg"). They name a module
    // in the IMPORTER's own package, so they must resolve package-aware against
    // the importer path — never via the package-blind same-stem fallback, which
    // would wrongly match an unrelated same-stem module in another package.
    if *importer_language == LanguageId::Python
        && let Some(qualified) = reference.qualified_name.as_deref()
        && qualified.starts_with('.')
    {
        return match resolve_python_relative_import(importer_path, qualified) {
            // Resolved to a concrete dotted module — match ONLY the target whose
            // module path equals it (exact package + module), nothing by stem.
            Some(resolved) => module_path == Some(resolved.as_str()),
            // Unresolvable (dots escape the workspace root) — fail closed rather
            // than fall back to the stem match and invent a foreign dependent.
            None => false,
        };
    }

    if importer.language == LanguageId::Rust
        && let Some(matches) =
            rust_root_import_matches_module(files, importer, reference, target_path)
    {
        return matches;
    }
    matches_target_stem(&reference.name, stem)
        || reference
            .qualified_name
            .as_deref()
            .map(|text| {
                matches_target_stem(text, stem)
                    || matches_target_module(target_language, text, module_path)
            })
            .unwrap_or(false)
        || matches_target_module(target_language, &reference.name, module_path)
}

fn rust_root_import_matches_module(
    files: &HashMap<String, Arc<IndexedFile>>,
    importer: &IndexedFile,
    reference: &ReferenceRecord,
    target_path: &str,
) -> Option<bool> {
    let path = std::path::Path::new(&importer.relative_path);
    if !matches!(
        path.file_name().and_then(|name| name.to_str()),
        Some("lib.rs" | "main.rs")
    ) || reference.enclosing_symbol_index.is_some()
        || !matches!(importer.parse_status, super::store::ParseStatus::Parsed)
    {
        return None;
    }
    let text = reference
        .qualified_name
        .as_deref()
        .unwrap_or(&reference.name);
    let text = text
        .strip_prefix("crate::")
        .or_else(|| text.strip_prefix("self::"))
        .unwrap_or(text);
    let mut segments = text.split("::");
    let module = segments.next()?;
    let leaf = segments.next()?;
    if segments.next().is_some() {
        return None;
    }
    let mut declarations = importer.symbols.iter().filter(|symbol| {
        symbol.kind == SymbolKind::Module && symbol.depth == 0 && symbol.name == module
    });
    let declaration = declarations.next()?;
    if declarations.next().is_some() || importer.content.windows(4).any(|bytes| bytes == b"path") {
        return None;
    }
    let (start, end) = declaration.item_byte_range?;
    let item = importer.content.get(start as usize..end as usize)?;
    if item.contains(&b'{') || !item.ends_with(b";") {
        return None;
    }
    let parent = path.parent().unwrap_or_else(|| std::path::Path::new(""));
    let flat = parent
        .join(format!("{module}.rs"))
        .to_string_lossy()
        .replace('\\', "/");
    let nested = parent
        .join(module)
        .join("mod.rs")
        .to_string_lossy()
        .replace('\\', "/");
    let expected = match (files.contains_key(&flat), files.contains_key(&nested)) {
        (true, false) => flat.as_str(),
        (false, true) => nested.as_str(),
        (true, true) => return Some(false),
        (false, false) => return None,
    };
    if target_path == expected {
        return Some(true);
    }
    if let Some(target) = files.get(target_path)
        && (target.symbols.is_empty()
            || target.symbols.iter().any(|symbol| symbol.name == leaf)
            || target
                .references
                .iter()
                .any(|reference| is_pub_use_import(target, reference)))
    {
        return None;
    }
    Some(false)
}

/// Resolve a Python relative from-import (e.g. `.b`, `..pkg.mod`) to an absolute
/// dotted module path, relative to the importing file's package.
///
/// The leading dots are the `import_prefix`: one dot = the importer's own
/// package (the file's directory), each additional dot climbs one package up.
/// The remaining text (after the dots) is the module path within that package.
///
/// Example: importer `pkg/sub/a.py`, `..mod` → package `pkg/sub` climbs 1 level
/// to `pkg`, then module `mod` → `pkg.mod`.
///
/// Returns `None` when the dots climb above the indexed workspace root (the
/// module lives outside the index and cannot be matched to a known file).
fn resolve_python_relative_import(importer_path: &str, relative_text: &str) -> Option<String> {
    let dots = relative_text.chars().take_while(|&c| c == '.').count();
    if dots == 0 {
        return None;
    }
    let module_tail = relative_text[dots..].trim_matches('.');

    // The importer's package = the components of its directory path.
    let normalized = importer_path.replace('\\', "/");
    let dir = normalized
        .rsplit_once('/')
        .map(|(dir, _)| dir)
        .unwrap_or("");
    let mut package: Vec<&str> = if dir.is_empty() {
        Vec::new()
    } else {
        dir.split('/').filter(|c| !c.is_empty()).collect()
    };

    // One dot stays in the current package; each extra dot climbs one level.
    let climb = dots - 1;
    if climb > package.len() {
        // Escapes above the workspace root — outside the index.
        return None;
    }
    package.truncate(package.len() - climb);

    if !module_tail.is_empty() {
        package.extend(module_tail.split('.').filter(|c| !c.is_empty()));
    }

    if package.is_empty() {
        None
    } else {
        Some(package.join("."))
    }
}

// ---------------------------------------------------------------------------
// Built-in type filter lists (per-language)
// ---------------------------------------------------------------------------

const RUST_BUILTINS: &[&str] = &[
    "i8", "i16", "i32", "i64", "i128", "isize", "u8", "u16", "u32", "u64", "u128", "usize", "f32",
    "f64", "bool", "char", "str", "String", "Self", "self",
];

const PYTHON_BUILTINS: &[&str] = &[
    "int", "float", "str", "bool", "list", "dict", "tuple", "set", "None", "bytes", "object",
    "type",
];

const JS_BUILTINS: &[&str] = &[
    "string",
    "number",
    "boolean",
    "undefined",
    "null",
    "Object",
    "Array",
    "Function",
    "Symbol",
    "Promise",
    "Error",
];

const TS_BUILTINS: &[&str] = &[
    "string",
    "number",
    "boolean",
    "undefined",
    "null",
    "void",
    "never",
    "any",
    "unknown",
    "Object",
    "Array",
    "Function",
    "Symbol",
    "Promise",
    "Error",
    "Record",
    "Partial",
    "Required",
    "Readonly",
    "Pick",
    "Omit",
];

const GO_BUILTINS: &[&str] = &[
    "int",
    "int8",
    "int16",
    "int32",
    "int64",
    "uint",
    "uint8",
    "uint16",
    "uint32",
    "uint64",
    "float32",
    "float64",
    "complex64",
    "complex128",
    "bool",
    "string",
    "byte",
    "rune",
    "error",
    "any",
];

const JAVA_BUILTINS: &[&str] = &[
    "int",
    "long",
    "short",
    "byte",
    "float",
    "double",
    "boolean",
    "char",
    "void",
    "String",
    "Object",
    "Integer",
    "Long",
    "Short",
    "Byte",
    "Float",
    "Double",
    "Boolean",
    "Character",
];

/// Single-letter generic type parameter names that are almost always noise.
const SINGLE_LETTER_GENERICS: &[&str] = &[
    "T", "K", "V", "E", "R", "S", "A", "B", "C", "D", "N", "M", "P", "U", "W", "X", "Y", "Z",
];

/// Returns `true` when `name` is a known built-in primitive/stdlib type for
/// the file's language, or a single-letter generic parameter that would
/// generate false-positive matches across languages.
pub(super) fn is_filtered_name(name: &str, language: &LanguageId) -> bool {
    if SINGLE_LETTER_GENERICS.contains(&name) {
        return true;
    }

    let builtins = match language {
        LanguageId::Rust => RUST_BUILTINS,
        LanguageId::Python => PYTHON_BUILTINS,
        LanguageId::JavaScript => JS_BUILTINS,
        LanguageId::TypeScript => TS_BUILTINS,
        LanguageId::Go => GO_BUILTINS,
        LanguageId::Java => JAVA_BUILTINS,
        _ => &[],
    };

    builtins.contains(&name)
}

/// Returns true when `path` lives under a vendored / third-party directory.
/// Delegates to `NoisePolicy::classify_path` so the vendor-set stays
/// single-sourced with the indexer's noise classifier.
pub(crate) fn is_vendor_path(path: &str) -> bool {
    matches!(NoisePolicy::classify_path(path, None), NoiseClass::Vendor)
}

/// Returns true when `path` is personal-tooling sidecar content under
/// `.claude/gsd-*`, `.claude/get-shit-done/`, or an Obsidian `.obsidian/`
/// directory. Excludes shared agent infrastructure like `.claude/CLAUDE.md`,
/// `.claude/commands/`, `.claude/skills/`, `.claude/hooks/`, `.claude/agents/`.
pub(crate) fn is_personal_tooling_path(path: &str) -> bool {
    let lower = path.replace('\\', "/").to_ascii_lowercase();
    let has_obsidian_dir = lower
        .split('/')
        .filter(|segment| !segment.is_empty())
        .any(|segment| segment == ".obsidian");

    has_obsidian_dir
        || lower.starts_with(".claude/gsd-")
        || lower.starts_with(".claude/get-shit-done/")
}

pub(crate) fn normalize_path_query(raw: &str) -> String {
    let trimmed = raw.trim();
    let mut normalized = if cfg!(windows) {
        trimmed.replace('\\', "/")
    } else {
        trimmed.to_string()
    };
    while normalized.starts_with("./") {
        normalized = normalized[2..].to_string();
    }
    normalized.trim_matches('/').to_string()
}

fn tokenize_path_query(normalized_query: &str) -> Vec<String> {
    normalized_query
        .split(|ch: char| ch == '/' || ch.is_whitespace())
        .filter(|part| !part.is_empty())
        .map(|part| part.to_ascii_lowercase())
        .collect()
}

const SEARCH_FILES_MANIFEST_STOPWORDS: &[&str] = &[
    "a", "an", "and", "for", "in", "is", "named", "of", "or", "the", "to",
];

/// When path tokens miss (e.g. "test files for plain object"), match indexed
/// package manifests and surface entry/test paths named in `package.json`.
fn package_manifest_discoverable_paths<F>(
    index: &LiveIndex,
    tokens: &[String],
    path_allowed: &F,
) -> Vec<String>
where
    F: Fn(&str) -> bool,
{
    const PKG: &str = "package.json";
    let Some(pkg) = index.get_file(PKG) else {
        return Vec::new();
    };
    if !path_allowed(PKG) {
        return Vec::new();
    }
    let manifest = String::from_utf8_lossy(&pkg.content).to_ascii_lowercase();
    let match_tokens: Vec<&str> = tokens
        .iter()
        .map(String::as_str)
        .filter(|token| !SEARCH_FILES_MANIFEST_STOPWORDS.contains(token))
        .collect();
    if match_tokens.len() < 2 {
        return Vec::new();
    }
    if !match_tokens.iter().all(|token| manifest.contains(token)) {
        return Vec::new();
    }

    let mut hits: Vec<String> = index
        .all_files()
        .map(|(path, _)| path.as_str())
        .filter(|path| *path != PKG)
        .filter(|path| path_allowed(path))
        .filter(|path| {
            let path_lower = path.to_ascii_lowercase();
            manifest.contains(&path_lower)
                || manifest.contains(&format!("\"./{path_lower}\""))
                || manifest.contains(&format!("\"{path_lower}\""))
        })
        .map(|path| path.to_string())
        .collect();

    if tokens.iter().any(|t| t == "test" || t == "tests") {
        for (path, _) in index.all_files() {
            if !path_allowed(path) {
                continue;
            }
            let Some(name) = std::path::Path::new(path)
                .file_name()
                .and_then(|s| s.to_str())
            else {
                continue;
            };
            let name_lower = name.to_ascii_lowercase();
            if (name_lower.starts_with("test") || name_lower.contains(".test."))
                && (name_lower.ends_with(".js")
                    || name_lower.ends_with(".ts")
                    || name_lower.ends_with(".tsx"))
            {
                let owned = path.clone();
                if !hits.contains(&owned) {
                    hits.push(owned);
                }
            }
        }
    }

    hits.sort();
    hits.dedup();
    hits
}

/// Compute the [`crate::live_index::rank_signals::PathMatchSignal`] tier score the given anchor path earns for
/// `query`, using the same normalization and tokenization `search_files` uses
/// for candidate classification. The co-change anchor-confidence gate compares
/// this score against `CO_CHANGE_ANCHOR_CONFIDENCE_FLOOR`; the caller reuses it
/// to report a precise fallback reason without re-tokenizing the query inline.
pub(crate) fn anchor_path_match_score(query: &str, anchor_path: &str) -> f32 {
    let normalized_query = normalize_path_query(query);
    let tokens = tokenize_path_query(&normalized_query);
    let ctx = super::rank_signals::RankCtx {
        query: &normalized_query,
        tokens: &tokens,
        current_file: None,
        // The scored path IS the anchor: setting `target_path` to it marks
        // this as anchor scoring, so the SF-006 stem-equals-basename promotion
        // applies here (and in the CoChangeSignal floor check, which scores
        // `target_path` the same way) but NOT to ordinary candidate ranking.
        target_path: Some(anchor_path),
        co_change_count: None,
        co_change_weighted_score: None,
    };
    <super::rank_signals::PathMatchSignal as super::rank_signals::RankSignal>::score(
        &super::rank_signals::PathMatchSignal,
        std::path::Path::new(anchor_path),
        &ctx,
    )
}

pub(super) fn path_has_component(path: &str, component: &str) -> bool {
    path.split('/')
        .any(|part| part.eq_ignore_ascii_case(component))
}

/// Precomputed query parts shared by the non-glob `search_files` passes.
///
/// Built once from the normalized query so the same exact/suffix, basename,
/// prefix, and loose predicates apply identically to Tier-1 indexed paths and
/// Tier-2 skipped paths — no five-filter duplication across candidate sources.
pub(super) struct SearchFilesQueryPredicate<'a> {
    normalized_query_lower: String,
    tokens: &'a [String],
    basename_token: &'a str,
    component_tokens: &'a [String],
    has_path_context: bool,
}

impl<'a> SearchFilesQueryPredicate<'a> {
    fn new(normalized_query: &str, tokens: &'a [String]) -> Self {
        let basename_token = tokens.last().map(String::as_str).unwrap_or("");
        let component_tokens = if tokens.len() > 1 {
            &tokens[..tokens.len() - 1]
        } else {
            &[][..]
        };
        Self {
            normalized_query_lower: normalized_query.to_ascii_lowercase(),
            tokens,
            basename_token,
            component_tokens,
            has_path_context: normalized_query.contains('/'),
        }
    }

    /// True when `path` matches the query under ANY of the non-glob passes
    /// (exact, suffix, basename+components, prefix, loose). The five Tier-1
    /// passes split these into separate buckets for per-tier labeling; the
    /// Tier-2 metadata-only pass only needs the union, since all metadata
    /// hits collapse into the single `MetadataOnly` tier.
    fn matches(&self, path: &str) -> bool {
        let path_lower = path.to_ascii_lowercase();

        // Exact / suffix (strong).
        if path_lower == self.normalized_query_lower
            || (self.has_path_context && path_lower.ends_with(&self.normalized_query_lower))
        {
            return true;
        }

        // Basename exact + required directory components.
        if !self.basename_token.is_empty() {
            let file_basename = std::path::Path::new(path)
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("");
            if file_basename.eq_ignore_ascii_case(self.basename_token)
                && self
                    .component_tokens
                    .iter()
                    .all(|component| path_has_component(path, component))
            {
                return true;
            }
        }

        // Prefix on the file stem (matches the >=3-char Tier-1 prefix pass).
        if self.basename_token.len() >= 3 {
            let file_stem = std::path::Path::new(path)
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or("");
            if file_stem
                .to_ascii_lowercase()
                .starts_with(&self.basename_token.to_ascii_lowercase())
            {
                return true;
            }
        }

        // Loose: every token appears somewhere in the path.
        !self.tokens.is_empty() && self.tokens.iter().all(|token| path_lower.contains(token))
    }
}

fn shared_directory_prefix_len(path_a: &str, path_b: &str) -> usize {
    let parts_a: Vec<&str> = path_a.split('/').collect();
    let parts_b: Vec<&str> = path_b.split('/').collect();

    // Skip the basename of the current file if it's a file path
    let dirs_a = if parts_a.len() > 1 {
        &parts_a[..parts_a.len() - 1]
    } else {
        &parts_a[..]
    };

    let mut shared = 0;
    for (a, b) in dirs_a.iter().zip(parts_b.iter()) {
        if a.eq_ignore_ascii_case(b) {
            shared += 1;
        } else {
            break;
        }
    }
    shared
}

/// Owned entry used to render the repo outline after releasing the index lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoOutlineFileView {
    pub relative_path: String,
    pub language: LanguageId,
    pub symbol_count: usize,
    /// Noise classification for suppressive filtering in explore/repo_map views.
    pub noise_class: crate::live_index::search::NoiseClass,
}

/// Owned compatibility/test view for file outline rendering.
///
/// Hot-path readers should prefer `capture_shared_file()` and format from `&IndexedFile`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileOutlineView {
    pub relative_path: String,
    pub symbols: Vec<SymbolRecord>,
}

/// Owned compatibility/test view for symbol detail rendering.
///
/// Hot-path readers should prefer `capture_shared_file()` and format from `&IndexedFile`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolDetailView {
    pub relative_path: String,
    pub content: Vec<u8>,
    pub symbols: Vec<SymbolRecord>,
}

/// Owned compatibility/test view for file content rendering.
///
/// Hot-path readers should prefer `capture_shared_file()` and format from `&IndexedFile`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileContentView {
    pub relative_path: String,
    pub content: Vec<u8>,
}

/// Owned timestamp/path view used by `what_changed` timestamp mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WhatChangedTimestampView {
    pub loaded_secs: i64,
    pub paths: Vec<String>,
}

/// Owned path-resolution result for `search_files` resolve mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchFilesResolveView {
    EmptyHint,
    Resolved {
        path: String,
    },
    /// Resolved to a Tier-2 metadata-only path (lockfile, oversized, etc.).
    /// The path is real and addressable, but it was never parsed, so it is
    /// surfaced with the metadata label instead of as a plain `Resolved`.
    ResolvedMetadataOnly {
        path: String,
        reason: String,
    },
    NotFound {
        hint: String,
    },
    Ambiguous {
        hint: String,
        matches: Vec<String>,
        overflow_count: usize,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SearchFilesTier {
    CoChange,
    StrongPath,
    Basename,
    LoosePath,
    /// Tier-2 admission-demoted file (lockfile, oversized, denylisted, etc.).
    /// Projected from canonical manifest entries as metadata only — never parsed.
    /// Findable by path so it is not a silent black hole, but ranked strictly
    /// below every Tier-1 hit via the rank floor in
    /// `capture_search_files_view_with_noise`.
    MetadataOnly,
}

impl SearchFilesTier {
    /// True for the Tier-2 metadata-only floor. Used as the primary sort key
    /// so a metadata-only hit can never outrank a real (Tier-1) source file,
    /// regardless of path-relevance score or frecency fusion.
    pub fn is_metadata_only(self) -> bool {
        matches!(self, SearchFilesTier::MetadataOnly)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SearchFilesCouplingEvidence {
    pub shared_commits: u32,
    pub weighted_score: f32,
}

pub type SearchFilesCouplingNeighbors = HashMap<String, SearchFilesCouplingEvidence>;

#[derive(Debug, Clone, PartialEq)]
pub struct SearchFilesHit {
    pub tier: SearchFilesTier,
    pub path: String,
    pub coupling_score: Option<f32>,
    pub shared_commits: Option<u32>,
    /// Short human-readable reason a Tier-2 metadata-only path was demoted
    /// (e.g. "lockfile", "artifact", size threshold). `None` for every Tier-1 hit.
    /// Carried on the hit so the formatter can render
    /// `[metadata-only: <reason>]` without re-deriving from the index.
    pub metadata_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SearchFilesView {
    EmptyQuery,
    NotFound {
        query: String,
    },
    Found {
        query: String,
        total_matches: usize,
        overflow_count: usize,
        hits: Vec<SearchFilesHit>,
    },
}

fn usable_search_files_coupling_evidence(
    path: &str,
    query: &str,
    tokens: &[String],
    current_file: Option<&str>,
    coupling_context: Option<(&str, &SearchFilesCouplingNeighbors)>,
) -> Option<SearchFilesCouplingEvidence> {
    let (anchor_path, neighbors) = coupling_context?;
    let evidence = *neighbors.get(path)?;
    let ctx = super::rank_signals::RankCtx {
        query,
        tokens,
        current_file,
        target_path: Some(anchor_path),
        co_change_count: Some(evidence.shared_commits),
        co_change_weighted_score: Some(evidence.weighted_score),
    };
    let score = <super::rank_signals::CoChangeSignal as super::rank_signals::RankSignal>::score(
        &super::rank_signals::CoChangeSignal,
        std::path::Path::new(path),
        &ctx,
    );
    if score > 0.0 { Some(evidence) } else { None }
}

fn search_files_rank_score(
    path: &str,
    query: &str,
    tokens: &[String],
    current_file: Option<&str>,
    coupling_context: Option<(&str, &SearchFilesCouplingNeighbors)>,
) -> f32 {
    let evidence =
        usable_search_files_coupling_evidence(path, query, tokens, current_file, coupling_context);
    let ctx = super::rank_signals::RankCtx {
        query,
        tokens,
        current_file,
        target_path: coupling_context.map(|(anchor_path, _)| anchor_path),
        co_change_count: evidence.map(|evidence| evidence.shared_commits),
        co_change_weighted_score: evidence.map(|evidence| evidence.weighted_score),
    };
    super::rank_signals::combine(std::path::Path::new(path), &ctx)
}

/// One rendered dependent-reference line captured under the read lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DependentLineView {
    pub line_number: u32,
    pub line_content: String,
    pub kind: String,
    pub name: String,
}

/// One dependent file entry captured for `find_dependents`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DependentFileView {
    pub file_path: String,
    pub lines: Vec<DependentLineView>,
}

/// Owned grouped view for `find_dependents`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FindDependentsView {
    pub files: Vec<DependentFileView>,
}

/// One context line for a reference hit captured under the read lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReferenceContextLineView {
    pub line_number: u32,
    pub text: String,
    pub is_reference_line: bool,
    pub enclosing_annotation: Option<String>,
}

fn reference_context_annotation(
    evidence: &crate::parsing::reference_evidence::ReferenceEvidence,
) -> Option<String> {
    let caller = evidence.caller.as_ref()?;
    let signature_start = caller
        .signature_start_line
        .map(|line| format!("signature start L{line}"))
        .unwrap_or_else(|| "signature start unavailable".to_string());
    Some(format!(
        "  [AST caller {} definition L{}-{} bytes {}..{}; header L{} bytes {}..{}; {}]",
        caller.node_kind,
        caller.definition_line_range.0,
        caller.definition_line_range.1,
        caller.definition_byte_range.0,
        caller.definition_byte_range.1,
        caller.line_number,
        caller.byte_range.0,
        caller.byte_range.1,
        signature_start,
    ))
}

/// One reference hit with its surrounding context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReferenceHitView {
    pub context_lines: Vec<ReferenceContextLineView>,
}

/// One file entry in a grouped references result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReferenceFileView {
    pub file_path: String,
    pub hits: Vec<ReferenceHitView>,
    pub caller_declarations: Vec<ReferenceDeclarationView>,
    pub caller_declaration_count: usize,
    pub caller_declarations_omitted: usize,
    pub caller_header_unavailable_count: usize,
}

/// One exact source declaration header associated with a reference caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReferenceDeclarationView {
    pub definition_byte_range: (u32, u32),
    pub definition_line_range: (u32, u32),
    pub byte_range: (u32, u32),
    pub line_number: u32,
    pub signature_start_line: Option<u32>,
    pub is_callable: bool,
    pub node_kind: String,
    pub scope: String,
    pub identity: Option<ReferenceDeclarationIdentityView>,
    pub text: String,
}

/// Grammar-declared caller name, coupled to its exact indexed-source bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReferenceDeclarationIdentityView {
    pub name: String,
    pub byte_range: (u32, u32),
}

/// One exact indexed definition candidate for a requested target name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReferenceTargetCandidateView {
    pub path: String,
    pub name: String,
    pub kind: String,
    pub line_range: (u32, u32),
    pub byte_range: (u32, u32),
    pub header: Option<String>,
}

/// Owned grouped view for `find_references`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FindReferencesView {
    pub total_refs: usize,
    pub total_files: usize,
    pub files: Vec<ReferenceFileView>,
    pub target_candidate_count: usize,
    pub target_candidates: Vec<ReferenceTargetCandidateView>,
    pub target_indexed_file_parse_coverage_complete: bool,
    pub test_references_excluded: Option<usize>,
    /// Same-name uses a `path`-scoped query could not tie to its symbol.
    pub unproven_uses: Vec<(String, u32)>,
    /// How many more were left out: receiver calls in files with no link to it.
    pub unlinked_uses: usize,
}

/// One entry in an implementations-mode `find_references` result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImplementationEntryView {
    /// The trait/interface name.
    pub trait_name: String,
    /// The implementing type name.
    pub implementor: String,
    /// File where the implements reference was found.
    pub file_path: String,
    /// Line of the implements reference.
    pub line: u32,
}

/// Owned grouped view for implementations-mode `find_references`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImplementationsView {
    pub entries: Vec<ImplementationEntryView>,
    pub test_implementations_excluded: Option<usize>,
}

/// A sibling symbol at the same depth within the same file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiblingSymbolView {
    pub name: String,
    pub kind_label: String,
    pub line_range: (u32, u32),
}

/// Git activity snapshot for a single file (owned, display-ready).
#[derive(Debug, Clone, PartialEq)]
pub struct GitActivityView {
    pub churn_score: f32,
    pub churn_bar: String,
    pub churn_label: String,
    pub commit_count: u32,
    pub last_relative: String,
    pub last_hash: String,
    pub last_message: String,
    pub last_author: String,
    pub last_timestamp: String,
    pub owners: Vec<String>,
    pub co_changes: Vec<(String, f32, u32)>,
}

/// Full trace result for a single symbol.
#[derive(Debug, Clone, PartialEq)]
pub struct TraceSymbolFoundView {
    pub context_bundle: ContextBundleFoundView,
    pub dependents: FindDependentsView,
    pub siblings: Vec<SiblingSymbolView>,
    pub implementations: ImplementationsView,
    pub git_activity: Option<GitActivityView>,
}

/// Owned result view for `trace_symbol`.
#[derive(Debug, Clone, PartialEq)]
pub enum TraceSymbolView {
    FileNotFound {
        path: String,
    },
    AmbiguousSymbol {
        path: String,
        name: String,
        candidate_lines: Vec<u32>,
    },
    SymbolNotFound {
        relative_path: String,
        symbol_names: Vec<String>,
        name: String,
    },
    Found(Box<TraceSymbolFoundView>),
}

/// A focused symbol summary for `inspect_match`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnclosingSymbolView {
    pub name: String,
    pub kind_label: String,
    pub line_range: (u32, u32),
}

/// Found result for `inspect_match`.
#[derive(Debug, Clone, PartialEq)]
pub struct InspectMatchFoundView {
    pub path: String,
    pub line: u32,
    pub excerpt: String,
    pub enclosing: Option<EnclosingSymbolView>,
    /// Full parent chain from outermost (depth 0) to the enclosing symbol,
    /// e.g. [module, class, method] — gives full nesting context.
    pub parent_chain: Vec<EnclosingSymbolView>,
    pub siblings: Vec<SiblingSymbolView>,
    /// Number of siblings omitted due to the sibling_limit cap.
    pub siblings_overflow: usize,
}

/// Owned result view for `inspect_match`.
#[derive(Debug, Clone, PartialEq)]
pub enum InspectMatchView {
    FileNotFound {
        path: String,
    },
    LineOutOfBounds {
        path: String,
        line: u32,
        total_lines: usize,
    },
    Found(InspectMatchFoundView),
}

/// Owned repo outline view captured under a short read lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoOutlineView {
    pub total_files: usize,
    pub total_symbols: usize,
    pub files: Vec<RepoOutlineFileView>,
}

/// Lexically normalize a path, resolving `.`/`..` segments WITHOUT touching the
/// filesystem. Absolute prefixes and the path root are preserved, and `..` never
/// pops past the root or a drive/UNC prefix. Kept self-contained in the
/// `live_index` layer (it must not depend on the protocol layer's copy).
fn normalize_lexically(path: &std::path::Path) -> std::path::PathBuf {
    use std::path::Component;
    let mut out = std::path::PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                } else {
                    out.push("..");
                }
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Whether a stored `relative_path` resolves WITHIN the indexed workspace `root`.
/// A relative path is joined onto `root`; an absolute stored path is used as-is
/// (so it must equal-or-descend `root` to pass). Purely lexical — no filesystem
/// access — so an out-of-root or `..`-escaping path is rejected even when it does
/// not exist on disk. `root` is the already-normalized `indexed_root`.
fn path_within_indexed_root(relative_path: &str, root: &std::path::Path) -> bool {
    let raw = std::path::Path::new(relative_path);
    let resolved = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        root.join(raw)
    };
    normalize_lexically(&resolved).starts_with(normalize_lexically(root))
}

impl LiveIndex {
    /// O(1) lookup of a file by its relative path.
    ///
    /// A snapshot-restored seed stays invisible until
    /// [`SnapshotVerifyState`] reaches `Completed` — the same gate
    /// [`super::health_view::LiveIndex::index_state`] uses for `Loading`.
    pub fn get_file(&self, relative_path: &str) -> Option<&IndexedFile> {
        if self.load_source == IndexLoadSource::SnapshotRestore
            && matches!(
                self.snapshot_verify_state,
                SnapshotVerifyState::Pending
                    | SnapshotVerifyState::Running(_)
                    | SnapshotVerifyState::Failed(_)
            )
        {
            return None;
        }
        self.files.get(relative_path).map(|file| file.as_ref())
    }

    /// Returns the symbol slice for a file, or an empty slice if not found.
    pub fn symbols_for_file(&self, relative_path: &str) -> &[SymbolRecord] {
        self.files
            .get(relative_path)
            .map(|file| file.symbols.as_slice())
            .unwrap_or(&[])
    }

    /// Iterate all (path, file) pairs in the index.
    pub fn all_files(&self) -> impl Iterator<Item = (&String, &IndexedFile)> {
        self.files.iter().map(|(path, file)| (path, file.as_ref()))
    }

    fn secret_scope_files(
        &self,
        path_prefix: Option<&str>,
    ) -> impl Iterator<Item = (&String, &IndexedFile)> + '_ {
        let prefix = path_prefix
            .map(normalize_path_query)
            .filter(|prefix| !prefix.is_empty());
        self.all_files().filter(move |(path, _)| {
            prefix.as_deref().is_none_or(|prefix| {
                path.as_str() == prefix
                    || path
                        .strip_prefix(prefix)
                        .is_some_and(|rest| rest.starts_with('/'))
            })
        })
    }

    /// Indexed files under `path_prefix`, and how many of them a completed
    /// snapshot verify still withholds.
    pub fn secret_scope(&self, path_prefix: Option<&str>) -> (usize, usize) {
        self.secret_scope_files(path_prefix)
            .fold((0, 0), |(files, unverified), (path, _)| {
                (
                    files + 1,
                    unverified + usize::from(self.unverified_since_restore(path).is_some()),
                )
            })
    }

    pub fn secret_findings(
        &self,
        path_prefix: Option<&str>,
    ) -> Vec<(&str, &crate::knowledge::masking::MaskSpan)> {
        let mut rows: Vec<_> = self
            .secret_scope_files(path_prefix)
            .filter(|(path, _)| self.unverified_since_restore(path).is_none())
            .flat_map(|(path, file)| file.masks().iter().map(move |mask| (path.as_str(), mask)))
            .collect();
        rows.sort_by_cached_key(|(path, mask)| {
            (
                crate::knowledge::masking::mask_tier(path, mask),
                *path,
                mask.start,
            )
        });
        rows
    }

    pub fn secrets_headline(&self) -> Option<String> {
        crate::knowledge::masking::secrets_headline(
            self.files
                .iter()
                .filter(|(path, _)| self.unverified_since_restore(path).is_none())
                .map(|(path, file)| (path.as_str(), file.masks())),
        )
    }

    /// Iterate Tier-2 metadata-only skipped paths as `(path, reason_label)`.
    ///
    /// Tier-3 hard-skipped files (and any future tiers) are excluded — only
    /// metadata-only files are surfaced as findable `search_files` hits. The
    /// reason label is the `SkipReason` display string (e.g. "lockfile",
    /// "artifact", size threshold) used by the formatter's `[metadata-only: …]` suffix.
    pub fn metadata_only_skipped_paths(&self) -> impl Iterator<Item = (&str, String)> {
        self.manifest_entries.iter().filter_map(|entry| {
            let decision = super::store::compatibility_admission_decision(entry)?;
            if decision.tier == crate::domain::index::AdmissionTier::MetadataOnly {
                let reason = decision
                    .reason
                    .map(|r| r.to_string())
                    .unwrap_or_else(|| "metadata only".to_string());
                Some((super::store::scouted_catalog_path(&entry.path), reason))
            } else {
                None
            }
        })
    }

    /// Typed per-path admission disposition, read straight off the manifest.
    ///
    /// Deliberately NOT `capture_admission_tier_lookup_view`: that projects through
    /// `compatibility_admission_decision`, which collapses both security variants
    /// into the single reason-free `SkipReason::PolicyWithheld` and drops the
    /// `rule_id` / `rule_ids` / `finding_count` a decision needs. A security
    /// decision must never be taken on that projection.
    pub fn capture_file_disposition(
        &self,
        relative_path: &str,
    ) -> Option<&crate::domain::FileDisposition> {
        let path = normalize_path_query(relative_path);
        self.manifest_entries
            .iter()
            .find(|entry| {
                normalize_path_query(super::store::scouted_catalog_path(&entry.path)) == path
            })
            .map(|entry| &entry.disposition)
    }

    /// Paths eligible for the Tier-2 textual sweep: ONLY oversized first-party
    /// files. Positive eligibility off the typed disposition — a security demotion
    /// can never appear here regardless of what the legacy `SkipReason` projection
    /// would have called it.
    pub fn oversized_metadata_only_files(&self) -> Vec<(String, u64)> {
        self.manifest_entries
            .iter()
            .filter(|entry| {
                matches!(
                    entry.disposition,
                    crate::domain::FileDisposition::MetadataOnly {
                        reason: crate::domain::MetadataOnlyReason::OversizedData
                    }
                )
            })
            .map(|entry| {
                (
                    super::store::scouted_catalog_path(&entry.path).to_string(),
                    entry.size,
                )
            })
            .collect()
    }

    /// Capture a shared immutable file entry under the read lock.
    pub fn capture_shared_file(&self, relative_path: &str) -> Option<Arc<IndexedFile>> {
        self.files.get(relative_path).cloned()
    }

    /// Capture one shared immutable file entry selected by an internal path scope.
    pub fn capture_shared_file_for_scope(
        &self,
        path_scope: &PathScope,
    ) -> Option<Arc<IndexedFile>> {
        match path_scope {
            PathScope::Any => None,
            PathScope::Exact(path) => self.capture_shared_file(path),
            PathScope::Prefix(prefix) => {
                let mut matching_paths: Vec<&String> = self
                    .files
                    .keys()
                    .filter(|path| path.starts_with(prefix.as_str()))
                    .collect();
                matching_paths.sort_by_key(|p| p.len());
                matching_paths
                    .first()
                    .and_then(|p| self.capture_shared_file(p))
            }
        }
    }

    /// Capture an owned compatibility/test outline view.
    ///
    /// New hot-path readers should prefer `capture_shared_file()`.
    pub fn capture_file_outline_view(&self, relative_path: &str) -> Option<FileOutlineView> {
        let file = self.get_file(relative_path)?;
        Some(FileOutlineView {
            relative_path: file.relative_path.clone(),
            symbols: file.symbols.clone(),
        })
    }

    /// Capture an owned compatibility/test symbol-detail view.
    ///
    /// New hot-path readers should prefer `capture_shared_file()`.
    pub fn capture_symbol_detail_view(&self, relative_path: &str) -> Option<SymbolDetailView> {
        let file = self.get_file(relative_path)?;
        Some(SymbolDetailView {
            relative_path: file.relative_path.clone(),
            content: file.content.clone(),
            symbols: file.symbols.clone(),
        })
    }

    /// Capture an owned compatibility/test file-content view.
    ///
    /// New hot-path readers should prefer `capture_shared_file()`.
    pub fn capture_file_content_view(&self, relative_path: &str) -> Option<FileContentView> {
        let file = self.get_file(relative_path)?;
        Some(FileContentView {
            relative_path: file.relative_path.clone(),
            content: file.content.clone(),
        })
    }

    /// Capture the data needed for `what_changed` timestamp mode without holding the read lock.
    pub fn capture_what_changed_timestamp_view(&self) -> WhatChangedTimestampView {
        use std::time::UNIX_EPOCH;

        let loaded_secs = self
            .loaded_at_system()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);

        let mut paths: Vec<String> = self.all_files().map(|(path, _)| path.clone()).collect();
        paths.sort();

        WhatChangedTimestampView { loaded_secs, paths }
    }

    /// Resolve a path hint to one exact indexed path, or a bounded ambiguous result.
    pub fn capture_search_files_resolve_view(&self, hint: &str) -> SearchFilesResolveView {
        self.capture_search_files_resolve_view_with_noise(hint, true, true)
    }

    /// Resolve a path hint while optionally suppressing high-noise path classes.
    pub fn capture_search_files_resolve_view_with_noise(
        &self,
        hint: &str,
        include_vendor: bool,
        include_personal_tooling: bool,
    ) -> SearchFilesResolveView {
        self.capture_search_files_resolve_view_with_scope(
            hint,
            include_vendor,
            include_personal_tooling,
            &PathScope::Any,
        )
    }

    pub(crate) fn capture_search_files_resolve_view_with_scope(
        &self,
        hint: &str,
        include_vendor: bool,
        include_personal_tooling: bool,
        path_scope: &PathScope,
    ) -> SearchFilesResolveView {
        const RESOLVE_PATH_AMBIGUOUS_CAP: usize = 10;
        let normalized_hint = normalize_path_query(hint);
        if normalized_hint.is_empty() {
            return SearchFilesResolveView::EmptyHint;
        }
        let path_allowed = |path: &str| -> bool {
            (include_vendor || !is_vendor_path(path))
                && (include_personal_tooling || !is_personal_tooling_path(path))
                && path_scope.matches(path)
        };

        if self.get_file(&normalized_hint).is_some() && path_allowed(&normalized_hint) {
            return SearchFilesResolveView::Resolved {
                path: normalized_hint,
            };
        }

        // Tier-2 exact match: a metadata-only skipped path (lockfile, oversized,
        // etc.) is a real, addressable path. Resolve it WITH the metadata label
        // instead of falling through to NotFound. Matched case-insensitively on
        // the full relative path so `resolve=true` mirrors the Tier-1 exact rule.
        let normalized_hint_lower = normalized_hint.to_ascii_lowercase();
        if let Some((path, reason)) = self
            .metadata_only_skipped_paths()
            .filter(|(path, _)| path_allowed(path))
            .find(|(path, _)| path.to_ascii_lowercase() == normalized_hint_lower)
        {
            return SearchFilesResolveView::ResolvedMetadataOnly {
                path: path.to_string(),
                reason,
            };
        }
        let parts: Vec<&str> = normalized_hint
            .split('/')
            .filter(|part| !part.is_empty())
            .collect();
        let basename = parts.last().copied().unwrap_or("");
        let dir_components = if parts.len() > 1 {
            &parts[..parts.len() - 1]
        } else {
            &[][..]
        };

        let mut candidates: Vec<String> = self
            .find_files_by_basename(basename)
            .into_iter()
            .filter(|path| path_allowed(path))
            .map(|path| path.to_string())
            .collect();

        if candidates.is_empty() {
            candidates = self
                .all_files()
                .map(|(path, _)| path.as_str())
                .filter(|path| path_allowed(path))
                .filter(|path| {
                    let path_lower = path.to_ascii_lowercase();
                    path_lower.ends_with(&normalized_hint_lower)
                        || path_lower.contains(&normalized_hint_lower)
                })
                .map(|path| path.to_string())
                .collect();
        }

        for component in dir_components {
            let component_matches: HashSet<&str> = self
                .find_files_by_dir_component(component)
                .into_iter()
                .collect();
            candidates.retain(|path| component_matches.contains(path.as_str()));
        }

        candidates.sort_by(|left, right| {
            let left_lower = left.to_ascii_lowercase();
            let right_lower = right.to_ascii_lowercase();
            let left_suffix = left_lower.ends_with(&normalized_hint_lower);
            let right_suffix = right_lower.ends_with(&normalized_hint_lower);
            right_suffix
                .cmp(&left_suffix)
                .then(left.len().cmp(&right.len()))
                .then(left.cmp(right))
        });
        candidates.dedup();

        // Coverage honesty (spec 021): when NO parsed file matches, sweep the
        // Tier-2 metadata-only catalog with the same basename/substring rules
        // before declaring absence. A Tier-2 path is real and addressable —
        // "does not exist in indexed source paths" for one is a false denial
        // (testpilot receipt: a 532 KB Tier-2 service file resolved by
        // basename was reported nonexistent). Parsed candidates keep
        // precedence; this fallback fires only when they are empty.
        if candidates.is_empty() {
            let basename_lower = basename.to_ascii_lowercase();
            let mut tier2: Vec<(String, String)> = self
                .metadata_only_skipped_paths()
                .filter(|(path, _)| path_allowed(path))
                .filter(|(path, _)| {
                    let path_lower = path.to_ascii_lowercase();
                    let path_basename = path_lower.rsplit('/').next().unwrap_or(&path_lower);
                    path_basename == basename_lower
                        || path_lower.ends_with(&normalized_hint_lower)
                        || path_lower.contains(&normalized_hint_lower)
                })
                .map(|(path, reason)| (path.to_string(), reason))
                .collect();
            for component in dir_components {
                let component_lower = component.to_ascii_lowercase();
                tier2.retain(|(path, _)| {
                    path.to_ascii_lowercase()
                        .split('/')
                        .any(|part| part == component_lower)
                });
            }
            tier2.sort_by(|(left, _), (right, _)| {
                left.len().cmp(&right.len()).then(left.cmp(right))
            });
            match tier2.len() {
                0 => {}
                1 => {
                    let (path, reason) = tier2.pop().expect("single tier-2 candidate");
                    return SearchFilesResolveView::ResolvedMetadataOnly { path, reason };
                }
                len => {
                    let overflow_count = len.saturating_sub(RESOLVE_PATH_AMBIGUOUS_CAP);
                    return SearchFilesResolveView::Ambiguous {
                        hint: normalized_hint,
                        matches: tier2
                            .into_iter()
                            .take(RESOLVE_PATH_AMBIGUOUS_CAP)
                            .map(|(path, _)| path)
                            .collect(),
                        overflow_count,
                    };
                }
            }
        }

        match candidates.len() {
            0 => SearchFilesResolveView::NotFound {
                hint: normalized_hint,
            },
            1 => SearchFilesResolveView::Resolved {
                path: candidates.pop().expect("single candidate"),
            },
            len => {
                let overflow_count = len.saturating_sub(RESOLVE_PATH_AMBIGUOUS_CAP);
                SearchFilesResolveView::Ambiguous {
                    hint: normalized_hint,
                    matches: candidates
                        .into_iter()
                        .take(RESOLVE_PATH_AMBIGUOUS_CAP)
                        .collect(),
                    overflow_count,
                }
            }
        }
    }

    /// Search for indexed files matching a path query with bounded tiered output.
    pub fn capture_search_files_view(
        &self,
        query: &str,
        limit: usize,
        current_file: Option<&str>,
        coupling_context: Option<(&str, &SearchFilesCouplingNeighbors)>,
    ) -> SearchFilesView {
        self.capture_search_files_view_with_noise(
            query,
            limit,
            current_file,
            coupling_context,
            true,
            true,
            &PathScope::Any,
        )
    }

    /// Search for indexed files, optionally suppressing high-noise path classes.
    ///
    /// `capture_search_files_view` preserves the historical in-process behavior
    /// for tests and internal callers. Public tool entry points should call this
    /// variant so advertised vendor/personal-tooling defaults apply before
    /// ranking and total-match counts are computed.
    // ponytail: 8 positional args on one internal capture API; an options
    // struct would be the upgrade if a 9th axis appears, but not worth the
    // churn for one scope param.
    #[allow(clippy::too_many_arguments)]
    pub fn capture_search_files_view_with_noise(
        &self,
        query: &str,
        limit: usize,
        current_file: Option<&str>,
        coupling_context: Option<(&str, &SearchFilesCouplingNeighbors)>,
        include_vendor: bool,
        include_personal_tooling: bool,
        path_scope: &PathScope,
    ) -> SearchFilesView {
        self.capture_search_files_view_with_test_filter(
            query,
            limit,
            current_file,
            coupling_context,
            include_vendor,
            include_personal_tooling,
            path_scope,
            true,
        )
    }

    /// Apply test-file policy before ranking and limiting, including metadata
    /// hits. The compatibility wrapper above preserves its inclusive behavior.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn capture_search_files_view_with_test_filter(
        &self,
        query: &str,
        limit: usize,
        current_file: Option<&str>,
        coupling_context: Option<(&str, &SearchFilesCouplingNeighbors)>,
        include_vendor: bool,
        include_personal_tooling: bool,
        path_scope: &PathScope,
        include_tests: bool,
    ) -> SearchFilesView {
        let limit = limit.clamp(1, 100);
        let normalized_query = normalize_path_query(query);
        if normalized_query.is_empty() {
            return SearchFilesView::EmptyQuery;
        }
        // `path_scope` mirrors the `path_scope` axis of `search_symbols`/`search_text`:
        // it filters candidates BEFORE counting/limiting, so total_matches,
        // overflow_count, and hits are all consistently scoped. Folding it into
        // `path_allowed` reuses the one pre-count predicate every tier funnels
        // through (strong/basename/prefix/loose/glob/metadata).
        let path_allowed = |path: &str| -> bool {
            path_scope.matches(path)
                && (include_vendor || !is_vendor_path(path))
                && (include_personal_tooling || !is_personal_tooling_path(path))
                && (include_tests
                    || !crate::domain::FileClassification::for_code_path(path).is_test)
        };

        // Detect glob patterns and handle them with globset.
        let is_glob = normalized_query.contains('*')
            || normalized_query.contains('?')
            || normalized_query.contains('[');
        if is_glob
            && let Ok(glob) = globset::GlobBuilder::new(&normalized_query)
                .literal_separator(false)
                .build()
        {
            let matcher = glob.compile_matcher();
            let mut glob_hits: Vec<String> = self
                .all_files()
                .map(|(path, _)| path.as_str())
                .filter(|path| path_allowed(path))
                .filter(|path| matcher.is_match(path))
                .map(|path| path.to_string())
                .collect();
            glob_hits.sort();
            let tier1_total = glob_hits.len();

            // Tier-2 metadata-only paths also participate in glob matching, but
            // are appended after every Tier-1 hit and carry the metadata label.
            let strong_set: HashSet<&str> = glob_hits.iter().map(String::as_str).collect();
            let mut metadata_hits: Vec<(String, String)> = self
                .metadata_only_skipped_paths()
                .filter(|(path, _)| path_allowed(path))
                .filter(|(path, _)| !strong_set.contains(*path))
                .filter(|(path, _)| matcher.is_match(path))
                .map(|(path, reason)| (path.to_string(), reason))
                .collect();
            metadata_hits.sort_by(|(lp, _), (rp, _)| lp.cmp(rp));

            let total_matches = tier1_total + metadata_hits.len();
            if total_matches == 0 {
                return SearchFilesView::NotFound {
                    query: normalized_query,
                };
            }
            let overflow_count = total_matches.saturating_sub(limit);
            // Tier-1 hits fill the limit first; metadata-only hits take any
            // remaining slots, preserving the rank-floor invariant.
            let mut hits: Vec<SearchFilesHit> = glob_hits
                .into_iter()
                .take(limit)
                .map(|path| SearchFilesHit {
                    tier: SearchFilesTier::StrongPath,
                    path,
                    coupling_score: None,
                    shared_commits: None,
                    metadata_reason: None,
                })
                .collect();
            let remaining = limit.saturating_sub(hits.len());
            hits.extend(
                metadata_hits
                    .into_iter()
                    .take(remaining)
                    .map(|(path, reason)| SearchFilesHit {
                        tier: SearchFilesTier::MetadataOnly,
                        path,
                        coupling_score: None,
                        shared_commits: None,
                        metadata_reason: Some(reason),
                    }),
            );
            return SearchFilesView::Found {
                query: normalized_query,
                total_matches,
                overflow_count,
                hits,
            };
            // If glob parsing fails, fall through to normal search.
        }

        let normalized_query_lower = normalized_query.to_ascii_lowercase();
        let tokens = tokenize_path_query(&normalized_query);
        let basename_token = tokens.last().map(String::as_str).unwrap_or("");
        let component_tokens = if tokens.len() > 1 {
            &tokens[..tokens.len() - 1]
        } else {
            &[][..]
        };
        let has_path_context = normalized_query.contains('/');

        // Classify each indexed path into its tier. Order matters: a path that
        // qualifies for a higher tier MUST NOT be double-counted in a lower one.
        // The tier labels are consumed by the formatter; the ordering across
        // tiers is driven by `super::rank_signals::combine` below.
        let mut strong_hits: Vec<String> = self
            .all_files()
            .map(|(path, _)| path.as_str())
            .filter(|path| path_allowed(path))
            .filter(|path| {
                let path_lower = path.to_ascii_lowercase();
                path_lower == normalized_query_lower
                    || (has_path_context && path_lower.ends_with(&normalized_query_lower))
            })
            .map(|path| path.to_string())
            .collect();

        let basename_hits: Vec<String> = if basename_token.is_empty() {
            Vec::new()
        } else {
            self.find_files_by_basename(basename_token)
                .into_iter()
                .filter(|path| path_allowed(path))
                .map(|path| path.to_string())
                .collect()
        };

        if !component_tokens.is_empty() {
            strong_hits.extend(
                basename_hits
                    .iter()
                    .filter(|path| {
                        component_tokens
                            .iter()
                            .all(|component| path_has_component(path, component))
                    })
                    .cloned(),
            );
        }

        // Dedup strong_hits (the basename+components extension above can
        // re-introduce paths already present via the exact/suffix filter).
        {
            let mut seen: HashSet<String> = HashSet::new();
            strong_hits.retain(|p| seen.insert(p.clone()));
        }

        let strong_set: HashSet<&str> = strong_hits.iter().map(String::as_str).collect();
        let basename_only_hits: Vec<String> = basename_hits
            .into_iter()
            .filter(|path| !strong_set.contains(path.as_str()))
            .collect();

        // Prefix matches on basenames (e.g., "orchestrat" matches "orchestrator.rs" and "orchestration.rs")
        let basename_set: HashSet<&str> = strong_hits
            .iter()
            .chain(basename_only_hits.iter())
            .map(String::as_str)
            .collect();
        let prefix_hits: Vec<String> = if basename_token.len() >= 3 {
            let basename_token_lower = basename_token.to_ascii_lowercase();
            self.all_files()
                .map(|(path, _)| path.as_str())
                .filter(|path| path_allowed(path))
                .filter(|path| {
                    let file_basename = std::path::Path::new(path)
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("");
                    file_basename
                        .to_ascii_lowercase()
                        .starts_with(&basename_token_lower)
                })
                .filter(|path| !basename_set.contains(path))
                .map(|path| path.to_string())
                .collect()
        } else {
            Vec::new()
        };

        let strong_or_basename_or_prefix_set: HashSet<&str> = strong_hits
            .iter()
            .chain(basename_only_hits.iter())
            .chain(prefix_hits.iter())
            .map(String::as_str)
            .collect();
        let mut loose_hits: Vec<String> = self
            .all_files()
            .map(|(path, _)| path.as_str())
            .filter(|path| path_allowed(path))
            .filter(|path| !strong_or_basename_or_prefix_set.contains(*path))
            .filter(|path| {
                let path_lower = path.to_ascii_lowercase();
                tokens.iter().all(|token| path_lower.contains(token))
            })
            .map(|path| path.to_string())
            .collect();

        if loose_hits.is_empty()
            && !has_path_context
            && tokens.len() >= 2
            && strong_hits.is_empty()
            && basename_only_hits.is_empty()
            && prefix_hits.is_empty()
        {
            loose_hits = package_manifest_discoverable_paths(self, &tokens, &path_allowed);
        }

        let tier1_total =
            strong_hits.len() + basename_only_hits.len() + prefix_hits.len() + loose_hits.len();

        // Tier-2 metadata-only pass: run the SAME query predicates over the
        // skipped-file paths so demoted lockfiles/oversized files are findable
        // BY PATH instead of vanishing into a NotFound. Exclude any path already
        // present as a Tier-1 candidate (a path can be both indexed and skipped
        // only transiently; dedup keeps the higher tier). These hits are pinned
        // below every Tier-1 hit by the rank floor in the sort comparator.
        let tier1_set: HashSet<&str> = strong_hits
            .iter()
            .chain(basename_only_hits.iter())
            .chain(prefix_hits.iter())
            .chain(loose_hits.iter())
            .map(String::as_str)
            .collect();
        let metadata_predicate = SearchFilesQueryPredicate::new(&normalized_query, &tokens);
        let metadata_hits: Vec<(String, String)> = self
            .metadata_only_skipped_paths()
            .filter(|(path, _)| path_allowed(path))
            .filter(|(path, _)| !tier1_set.contains(path))
            .filter(|(path, _)| metadata_predicate.matches(path))
            .map(|(path, reason)| (path.to_string(), reason))
            .collect();

        let total_matches = tier1_total + metadata_hits.len();
        if total_matches == 0 {
            return SearchFilesView::NotFound {
                query: normalized_query,
            };
        }

        // Collect all classified candidates into a single list, preserving
        // their tier label and (for Tier-2) the metadata reason for the
        // formatter. Ordering across the list is driven by the sort comparator
        // below, where the metadata-only rank floor is the PRIMARY key:
        // a Tier-2 hit can never outrank a Tier-1 hit regardless of path score.
        let mut candidates: Vec<(String, SearchFilesTier, Option<String>)> =
            Vec::with_capacity(total_matches);
        candidates.extend(
            strong_hits
                .into_iter()
                .map(|path| (path, SearchFilesTier::StrongPath, None)),
        );
        candidates.extend(
            basename_only_hits
                .into_iter()
                .map(|path| (path, SearchFilesTier::Basename, None)),
        );
        candidates.extend(
            prefix_hits
                .into_iter()
                .map(|path| (path, SearchFilesTier::LoosePath, None)),
        );
        candidates.extend(
            loose_hits
                .into_iter()
                .map(|path| (path, SearchFilesTier::LoosePath, None)),
        );
        candidates.extend(
            metadata_hits
                .into_iter()
                .map(|(path, reason)| (path, SearchFilesTier::MetadataOnly, Some(reason))),
        );

        let shared_len = |path: &str| -> usize {
            current_file
                .map(|cur| shared_directory_prefix_len(cur, path))
                .unwrap_or(0)
        };

        let coupling_context = coupling_context
            .filter(|(anchor_path, neighbors)| !anchor_path.is_empty() && !neighbors.is_empty());
        let max_coupling_weight = coupling_context
            .map(|(_, neighbors)| {
                neighbors
                    .iter()
                    .filter(|(path, _)| path_allowed(path.as_str()))
                    .map(|(_, evidence)| evidence.weighted_score)
                    .filter(|score| score.is_finite() && *score > 0.0)
                    .fold(0.0_f32, f32::max)
            })
            .unwrap_or(0.0);
        candidates.sort_by(|(lp, l_tier, _), (rp, r_tier, _)| {
            // Rank floor: Tier-2 metadata-only paths ALWAYS sort below every
            // Tier-1 hit, regardless of path-relevance score. `false` (Tier-1)
            // orders before `true` (metadata-only).
            let l_meta = l_tier.is_metadata_only();
            let r_meta = r_tier.is_metadata_only();
            if l_meta != r_meta {
                return l_meta.cmp(&r_meta);
            }

            let l_score = search_files_rank_score(
                lp,
                &normalized_query,
                &tokens,
                current_file,
                coupling_context,
            );
            let r_score = search_files_rank_score(
                rp,
                &normalized_query,
                &tokens,
                current_file,
                coupling_context,
            );
            let l_lower = lp.to_ascii_lowercase();
            let r_lower = rp.to_ascii_lowercase();
            let l_exact = l_lower == normalized_query_lower;
            let r_exact = r_lower == normalized_query_lower;
            let l_suffix = has_path_context && l_lower.ends_with(&normalized_query_lower);
            let r_suffix = has_path_context && r_lower.ends_with(&normalized_query_lower);
            r_score
                .partial_cmp(&l_score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(r_exact.cmp(&l_exact))
                .then(r_suffix.cmp(&l_suffix))
                .then(shared_len(rp).cmp(&shared_len(lp)))
                .then(lp.len().cmp(&rp.len()))
                .then(lp.cmp(rp))
        });

        let overflow_count = total_matches.saturating_sub(limit);
        candidates.truncate(limit);

        let hits: Vec<SearchFilesHit> = candidates
            .into_iter()
            .map(|(path, tier, metadata_reason)| {
                // Metadata-only hits never participate in co-change promotion:
                // they are not real source and must stay on the rank floor.
                let coupling_evidence = if tier.is_metadata_only() {
                    None
                } else {
                    usable_search_files_coupling_evidence(
                        &path,
                        &normalized_query,
                        &tokens,
                        current_file,
                        coupling_context,
                    )
                };
                let coupling_score = coupling_evidence.and_then(|evidence| {
                    if max_coupling_weight > 0.0 {
                        Some((evidence.weighted_score / max_coupling_weight).clamp(0.0, 1.0))
                    } else {
                        None
                    }
                });
                SearchFilesHit {
                    tier: if coupling_evidence.is_some() {
                        SearchFilesTier::CoChange
                    } else {
                        tier
                    },
                    path,
                    coupling_score,
                    shared_commits: coupling_evidence.map(|evidence| evidence.shared_commits),
                    metadata_reason,
                }
            })
            .collect();

        SearchFilesView::Found {
            query: normalized_query,
            total_matches,
            overflow_count,
            hits,
        }
    }

    /// Capture the grouped data needed for `find_dependents` without holding the read lock.
    pub fn capture_find_dependents_view(&self, target_path: &str) -> FindDependentsView {
        let deps = self.find_dependents_for_file(target_path);
        let mut by_file: std::collections::BTreeMap<String, Vec<DependentLineView>> =
            std::collections::BTreeMap::new();

        for (file_path, reference) in deps {
            let line_number = reference.line_range.0 + 1;
            let line_content = self
                .get_file(file_path)
                .map(|file| {
                    String::from_utf8_lossy(&file.content)
                        .lines()
                        .nth(reference.line_range.0 as usize)
                        .unwrap_or("")
                        .to_string()
                })
                .unwrap_or_default();

            by_file
                .entry(file_path.to_string())
                .or_default()
                .push(DependentLineView {
                    line_number,
                    line_content,
                    kind: reference.kind.to_string(),
                    name: reference.name.clone(),
                });
        }

        FindDependentsView {
            files: by_file
                .into_iter()
                .map(|(file_path, lines)| DependentFileView { file_path, lines })
                .collect(),
        }
    }

    /// Capture the grouped data needed for `find_references` without holding the read lock.
    pub fn capture_find_references_view(
        &self,
        name: &str,
        kind_filter: Option<&str>,
        total_limit: usize,
    ) -> FindReferencesView {
        self.capture_find_references_view_with_context(
            name,
            kind_filter,
            total_limit,
            REFERENCE_CONTEXT_LINES,
        )
    }

    pub fn capture_find_references_view_with_context(
        &self,
        name: &str,
        kind_filter: Option<&str>,
        total_limit: usize,
        context_lines: usize,
    ) -> FindReferencesView {
        let kind_enum = parse_reference_kind_filter(kind_filter);
        let refs = self.find_references_for_name(name, kind_enum, false);
        self.build_find_references_view(&refs, total_limit, name, context_lines)
    }

    /// Find all implementations of a trait/interface, or all traits a type implements.
    ///
    /// `name` is the trait or type to search for.
    /// `direction`: `None` or `Some("auto")` searches both directions.
    ///   `Some("trait")` treats `name` as a trait and returns implementors.
    ///   `Some("type")` treats `name` as a type and returns its traits.
    pub fn capture_implementations_view(
        &self,
        name: &str,
        direction: Option<&str>,
    ) -> ImplementationsView {
        let mut entries: Vec<ImplementationEntryView> = Vec::new();

        for (file_path, file) in &self.files {
            for reference in &file.references {
                if reference.kind != ReferenceKind::Implements {
                    continue;
                }
                let trait_name = &reference.name;
                let implementor = match &reference.qualified_name {
                    Some(qn) => qn,
                    None => continue,
                };

                let matches = match direction {
                    Some("trait") => trait_name == name,
                    Some("type") => implementor == name,
                    _ => trait_name == name || implementor == name,
                };

                if matches {
                    entries.push(ImplementationEntryView {
                        trait_name: trait_name.clone(),
                        implementor: implementor.clone(),
                        file_path: file_path.clone(),
                        line: reference.line_range.0 + 1,
                    });
                }
            }
        }

        // Sort: group by trait name, then by implementor
        entries.sort_by(|a, b| {
            a.trait_name
                .cmp(&b.trait_name)
                .then(a.implementor.cmp(&b.implementor))
                .then(a.file_path.cmp(&b.file_path))
                .then(a.line.cmp(&b.line))
        });

        ImplementationsView {
            entries,
            test_implementations_excluded: None,
        }
    }

    pub fn capture_find_references_view_for_symbol(
        &self,
        path: &str,
        name: &str,
        symbol_kind: Option<&str>,
        symbol_line: Option<u32>,
        kind_filter: Option<&str>,
        total_limit: usize,
    ) -> Result<FindReferencesView, String> {
        self.capture_find_references_view_for_symbol_with_context(
            path,
            name,
            symbol_kind,
            symbol_line,
            kind_filter,
            total_limit,
            REFERENCE_CONTEXT_LINES,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn capture_find_references_view_for_symbol_with_context(
        &self,
        path: &str,
        name: &str,
        symbol_kind: Option<&str>,
        symbol_line: Option<u32>,
        kind_filter: Option<&str>,
        total_limit: usize,
        context_lines: usize,
    ) -> Result<FindReferencesView, String> {
        let kind_enum = parse_reference_kind_filter(kind_filter);
        let refs =
            self.find_exact_references_for_symbol(path, name, symbol_kind, symbol_line, kind_enum)?;
        Ok(self.build_find_references_view(&refs, total_limit, name, context_lines))
    }

    pub fn find_exact_references_for_symbol<'a>(
        &'a self,
        path: &'a str,
        name: &str,
        symbol_kind: Option<&str>,
        symbol_line: Option<u32>,
        kind_filter: Option<ReferenceKind>,
    ) -> Result<Vec<(&'a str, &'a ReferenceRecord)>, String> {
        let Some(file) = self.get_file(path) else {
            return Err(format!("File not found: {path}"));
        };

        match resolve_symbol_selector(file, name, symbol_kind, symbol_line) {
            SymbolSelectorMatch::NotFound => {
                let selector = render_symbol_selector(name, symbol_kind, symbol_line);
                Err(format!("Symbol not found in {path}: {selector}"))
            }
            SymbolSelectorMatch::Ambiguous(candidate_lines) => {
                let candidate_lines = candidate_lines
                    .iter()
                    .map(u32::to_string)
                    .collect::<Vec<_>>()
                    .join(", ");
                Err(format!(
                    "Ambiguous symbol selector for {name} in {path}; pass `symbol_line` to disambiguate. Candidates: {candidate_lines}"
                ))
            }
            SymbolSelectorMatch::Selected(_, symbol) => {
                Ok(self.collect_exact_symbol_references(path, file, symbol, kind_filter))
            }
        }
    }

    /// Same-name Rust uses that are not in `exact` and are not shown
    /// by their own text to mean something else. Kotlin calls on a receiver other
    /// than `this` move here out of `exact`: their type is not known.
    pub(crate) fn split_unproven_uses<'a>(
        &'a self,
        path: &str,
        name: &str,
        symbol_kind: Option<&str>,
        symbol_line: Option<u32>,
        kind_filter: Option<ReferenceKind>,
        exact: &mut Vec<(&str, &ReferenceRecord)>,
    ) -> UnprovenUses<'a> {
        let mut unproven = UnprovenUses::default();
        let Some(file) = self.get_file(path) else {
            return unproven;
        };
        let SymbolSelectorMatch::Selected(_, target) =
            resolve_symbol_selector(file, name, symbol_kind, symbol_line)
        else {
            return unproven;
        };
        let kotlin = file.language == LanguageId::Kotlin;
        let callable = matches!(target.kind, SymbolKind::Function | SymbolKind::Method);
        if !kotlin && !(file.language == LanguageId::Rust && callable) {
            return unproven;
        }
        let container = enclosing_container_type(file, target);
        let linked: HashSet<&str> = self
            .find_dependents_for_file(path)
            .into_iter()
            .map(|(path, _)| path)
            .collect();
        let target_trait = file
            .symbols
            .iter()
            .filter(|outer| {
                matches!(outer.kind, SymbolKind::Trait | SymbolKind::Impl)
                    && outer.byte_range.0 <= target.byte_range.0
                    && target.byte_range.1 <= outer.byte_range.1
            })
            .max_by_key(|outer| outer.byte_range.0)
            .and_then(|outer| match outer.kind {
                SymbolKind::Trait => Some(outer.name.as_str()),
                _ => outer.name.rsplit_once(" for ").map(|(left, _)| left),
            });
        let mut modules: HashMap<String, Vec<&IndexedFile>> = HashMap::new();
        if !kotlin {
            for (path, file) in self.all_files() {
                if file.language == LanguageId::Rust
                    && let Some(module) = resolve_module_path(path, &file.language)
                {
                    modules.entry(module).or_default().push(file);
                }
            }
        }
        let has_link = |ref_path: &str, ref_file: &IndexedFile| {
            ref_path == path
                || linked.contains(ref_path)
                || container.as_ref().is_none_or(|(target_type, generic)| {
                    file_mentions_type_token(ref_file, target_type, *generic)
                })
        };
        let known: HashSet<_> = exact
            .iter()
            .map(|(path, reference)| (path.to_string(), reference.byte_range))
            .collect();
        if kotlin {
            exact.retain(|(ref_path, reference)| {
                self.get_file(ref_path)
                    .is_none_or(|file| !is_unproven_kotlin_call(file, reference))
            });
        }
        let mut uses = self.find_references_for_name(name, kind_filter, false);
        uses.sort_by_key(|(path, reference)| (*path, reference.byte_range));
        for (ref_path, reference) in uses {
            let Some(ref_file) = self
                .get_file(ref_path)
                .filter(|ref_file| ref_file.language == file.language)
            else {
                continue;
            };
            let listed = known.contains(&(ref_path.to_string(), reference.byte_range));
            let (possible, by_receiver) = if kotlin {
                (is_unproven_kotlin_call(ref_file, reference), !listed)
            } else {
                (
                    !listed
                        && is_possible_rust_use(
                            ref_file,
                            reference,
                            name,
                            container.as_ref(),
                            target_trait,
                            &modules,
                        ),
                    is_receiver_method_call(ref_file, reference),
                )
            };
            if !possible {
                continue;
            }
            if by_receiver && !has_link(ref_path, ref_file) {
                unproven.unlinked.push((ref_path, reference));
            } else {
                unproven.uses.push((ref_path, reference));
            }
        }
        unproven
    }

    pub(super) fn collect_exact_symbol_references<'a>(
        &'a self,
        path: &'a str,
        file: &'a IndexedFile,
        target_symbol: &'a SymbolRecord,
        kind_filter: Option<ReferenceKind>,
    ) -> Vec<(&'a str, &'a ReferenceRecord)> {
        self.collect_exact_symbol_references_with_confidence(path, file, target_symbol, kind_filter)
            .into_iter()
            .map(|(p, r, _)| (p, r))
            .collect()
    }

    pub(super) fn collect_exact_symbol_references_with_confidence<'a>(
        &'a self,
        path: &'a str,
        file: &'a IndexedFile,
        target_symbol: &'a SymbolRecord,
        kind_filter: Option<ReferenceKind>,
    ) -> Vec<(&'a str, &'a ReferenceRecord, &'static str)> {
        let target_name = target_symbol.name.as_str();
        let module_path = resolve_module_path(path, &file.language);
        let mut module_paths = vec![module_path.clone()];
        if file.language == LanguageId::Rust {
            let inline = super::disambiguation::inline_modules(file, target_symbol.byte_range);
            if !inline.is_empty() {
                let inline = inline.join("::");
                module_paths.push(Some(match &module_path {
                    Some(base) => format!("{base}::{inline}"),
                    None => inline,
                }));
            }
        }
        let target_scope = declared_scope(file);
        let target_container = enclosing_container_type(file, target_symbol);

        let csharp_global_usings: HashSet<String> = if file.language == LanguageId::CSharp {
            let mut set = HashSet::new();
            for f in self.files.values() {
                if f.language == LanguageId::CSharp
                    && f.content.windows(12).any(|w| w == b"global using")
                {
                    for line in String::from_utf8_lossy(&f.content).lines() {
                        let trimmed = line.split("//").next().unwrap_or("").trim();
                        if let Some(rest) = trimmed.strip_prefix("global using ") {
                            let ns: String = rest
                                .trim_start()
                                .chars()
                                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '.')
                                .collect();
                            if !ns.is_empty() {
                                set.insert(ns);
                            }
                        }
                    }
                }
            }
            set
        } else {
            HashSet::new()
        };

        let target_symbol_index = file
            .symbols
            .iter()
            .position(|symbol| symbol.byte_range == target_symbol.byte_range)
            .map(|idx| idx as u32);

        let uses_callable_bindings =
            super::callable_values::uses_callable_value_bindings(file.language);
        let python_class_value = file.language == LanguageId::Python
            && target_symbol.kind == SymbolKind::Class
            && !file.symbols.iter().any(|symbol| {
                symbol.name == target_name && symbol.byte_range != target_symbol.byte_range
            });
        let mut refs: Vec<(&str, &ReferenceRecord, &'static str)> = file
            .references
            .iter()
            .filter(|reference| {
                if uses_callable_bindings && reference.kind == ReferenceKind::ValueUse {
                    if let Some(declaration) = self.local_callable_declaration(path, reference) {
                        // The outer same-named symbol may contain the declaration.
                        return matches!(kind_filter, None | Some(ReferenceKind::ValueUse))
                            && reference.name == target_name
                            && declaration == target_symbol.byte_range;
                    }
                    // Python separately emits class-name value uses (e.g.
                    // `isinstance(obj, Model)`). Keep that path for classes,
                    // but never fall back to spelling for a callback target.
                    if !python_class_value || reference.qualified_name.is_some() {
                        return false;
                    }
                }
                if reference.kind == ReferenceKind::Call
                    && target_symbol_index.is_some()
                    && reference.enclosing_symbol_index == target_symbol_index
                    && is_receiver_method_call(file, reference)
                {
                    return false;
                }
                if reference.kind == ReferenceKind::Call
                    && let Some((ref target_ty, target_gen)) = target_container
                    && matches!(
                        classify_call_receiver(file, reference, target_ty, target_gen),
                        ReceiverCheck::Contradicted
                    )
                {
                    return false;
                }
                module_paths.iter().any(|module_path| {
                    matches_exact_symbol_reference(
                        reference,
                        target_name,
                        &file.language,
                        target_symbol.kind,
                        module_path.as_deref(),
                        Some(file),
                        kind_filter,
                    )
                })
            })
            .map(|reference| (path, reference, "exact"))
            .collect();
        let mut seen: HashSet<_> = refs
            .iter()
            .map(|(ref_path, reference, _)| (*ref_path, reference.byte_range))
            .collect();
        if uses_callable_bindings && matches!(kind_filter, None | Some(ReferenceKind::ValueUse)) {
            for value in self.imported_bound_values(
                target_name,
                Some(path),
                file.language == LanguageId::Python && target_symbol.kind == SymbolKind::Class,
            ) {
                if target_symbol.byte_range == value.definition_range
                    && seen.insert((value.path, value.reference.byte_range))
                {
                    refs.push((value.path, value.reference, "exact"));
                }
            }
        }

        let dependent_refs = self.find_dependents_for_file(path);
        let dependent_paths: HashSet<&str> = dependent_refs.iter().map(|(fp, _)| *fp).collect();

        let evaluate_cross_file =
            |ref_path: &'a str, ref_record: &'a ReferenceRecord| -> Option<&'static str> {
                let ref_file = self.get_file(ref_path)?;
                if !import_languages_compatible(&ref_file.language, &file.language) {
                    return None;
                }
                if uses_callable_bindings && ref_record.kind == ReferenceKind::ValueUse {
                    // Already joined to a specific import binding above. An
                    // unrelated same-name local value in a dependent file is
                    // not evidence of a use of this symbol.
                    return None;
                }
                if !module_paths.iter().any(|module_path| {
                    matches_exact_symbol_reference(
                        ref_record,
                        target_name,
                        &file.language,
                        target_symbol.kind,
                        module_path.as_deref(),
                        Some(ref_file),
                        kind_filter,
                    )
                }) {
                    return None;
                }

                let is_dep = dependent_paths.contains(ref_path);
                let is_qual_exact = ref_record.qualified_name.as_deref().is_some_and(|qn| {
                    module_paths.iter().any(|module_path| {
                        matches_qualified_name_from(
                            Some((ref_file, ref_record)),
                            &file.language,
                            qn,
                            target_name,
                            module_path.as_deref(),
                        )
                    })
                });
                let same_go_pkg = file.language == LanguageId::Go
                    && ref_file.language == LanguageId::Go
                    && same_parent_dir(path, ref_path);

                if ref_record.kind != ReferenceKind::Call {
                    return if is_dep || is_qual_exact || same_go_pkg {
                        Some("exact")
                    } else {
                        None
                    };
                }

                // Free / module-level callable (not enclosed by a type/impl container)
                let Some((ref target_ty, target_gen)) = target_container else {
                    if is_dep || is_qual_exact {
                        return Some("exact");
                    }
                    if same_go_pkg && !is_receiver_method_call(ref_file, ref_record) {
                        return Some("exact");
                    }
                    return None;
                };

                // Method / associated callable on `target_ty`
                let same_partial_type = ref_file.symbols.iter().any(|s| {
                    super::disambiguation::container_target_type(s) == Some(target_ty.as_str())
                        && (!matches!(ref_file.language, LanguageId::CSharp | LanguageId::Java)
                            || container_has_generic_params(ref_file, s, target_ty) == target_gen)
                });
                let scope_in_reach = is_dep
                    || is_qual_exact
                    || same_go_pkg
                    || same_partial_type
                    || (file.language == LanguageId::Java
                        && can_match_type_dependents(
                            ref_file,
                            &LanguageId::Java,
                            target_scope.as_deref(),
                        ))
                    || (file.language == LanguageId::CSharp
                        && csharp_namespace_in_scope(
                            ref_file,
                            target_scope.as_deref(),
                            &csharp_global_usings,
                        ));

                match classify_call_receiver(ref_file, ref_record, target_ty, target_gen) {
                    ReceiverCheck::Exact => Some("exact"),
                    ReceiverCheck::Contradicted => None,
                    ReceiverCheck::Unknown => {
                        if ref_file.content.is_empty() && (is_dep || is_qual_exact) {
                            return Some("exact");
                        }
                        if scope_in_reach
                            && (same_partial_type
                                || file_mentions_type_token(ref_file, target_ty, target_gen))
                        {
                            Some("heuristic_receiver")
                        } else {
                            None
                        }
                    }
                }
            };

        for (file_path, reference) in dependent_refs {
            if let Some(conf) = evaluate_cross_file(file_path, reference)
                && seen.insert((file_path, reference.byte_range))
            {
                refs.push((file_path, reference, conf));
            }
        }

        // The exact import join has already run with the selected declaration.
        for (ref_path, ref_record) in
            self.find_references_for_name_impl(target_name, kind_filter, false, false)
        {
            let key = (ref_path, ref_record.byte_range);
            if ref_path == path || seen.contains(&key) {
                continue;
            }
            if let Some(conf) = evaluate_cross_file(ref_path, ref_record) {
                seen.insert(key);
                refs.push((ref_path, ref_record, conf));
            }
        }

        for (ref_path, reference, confidence) in &mut refs {
            if self
                .get_file(ref_path)
                .is_some_and(|file| is_unproven_kotlin_call(file, reference))
            {
                *confidence = "heuristic_receiver";
            }
        }

        refs.sort_by(|a, b| {
            a.0.cmp(b.0)
                .then(a.1.line_range.0.cmp(&b.1.line_range.0))
                .then(a.1.byte_range.0.cmp(&b.1.byte_range.0))
        });

        refs
    }

    pub(crate) fn file_path_is_test(&self, file_path: &str) -> bool {
        self.get_file(file_path)
            .map(|file| file.classification.is_test)
            .unwrap_or_else(|| FileClassification::for_code_path(file_path).is_test)
    }

    /// Interleave test and non-test file paths so compact `find_references` output
    /// is not starved of `tests/**` hits by pure lexicographic ordering under file caps.
    pub(crate) fn order_find_references_file_paths_fair(&self, paths: Vec<String>) -> Vec<String> {
        let mut tests = Vec::new();
        let mut non_tests = Vec::new();
        for path in paths {
            if self.file_path_is_test(&path) {
                tests.push(path);
            } else {
                non_tests.push(path);
            }
        }
        tests.sort();
        non_tests.sort();

        let mut out = Vec::with_capacity(tests.len() + non_tests.len());
        let (mut test_idx, mut non_test_idx) = (0usize, 0usize);
        while test_idx < tests.len() || non_test_idx < non_tests.len() {
            if non_test_idx < non_tests.len() {
                out.push(non_tests[non_test_idx].clone());
                non_test_idx += 1;
            }
            if test_idx < tests.len() {
                out.push(tests[test_idx].clone());
                test_idx += 1;
            }
        }
        out
    }

    pub(crate) fn build_find_references_view(
        &self,
        refs: &[(&str, &ReferenceRecord)],
        total_limit: usize,
        target_name: &str,
        context_lines: usize,
    ) -> FindReferencesView {
        let mut by_file: HashMap<String, Vec<&ReferenceRecord>> = HashMap::new();
        for (file_path, reference) in refs {
            by_file
                .entry((*file_path).to_string())
                .or_default()
                .push(*reference);
        }
        for file_refs in by_file.values_mut() {
            file_refs.sort_by_key(|reference| (reference.line_range.0, reference.byte_range.0));
        }

        let total_files = by_file.len();
        let ordered_paths =
            self.order_find_references_file_paths_fair(by_file.keys().cloned().collect());

        let mut files: Vec<ReferenceFileView> = Vec::new();
        let mut built = 0usize;
        let mut metadata_headers_remaining = MAX_REFERENCE_METADATA_HEADERS;
        let mut metadata_header_bytes_remaining = MAX_REFERENCE_METADATA_HEADER_BYTES;

        for file_path in ordered_paths {
            if built >= total_limit {
                break;
            }
            let Some(file_refs) = by_file.get(&file_path) else {
                continue;
            };
            let Some(file) = self.get_file(&file_path) else {
                continue;
            };
            let content = String::from_utf8_lossy(&file.content);
            let content_lines: Vec<&str> = content.lines().collect();
            let evidence_index = crate::parsing::reference_evidence::ReferenceEvidenceIndex::new(
                &file.content,
                &file.language,
                file.relative_path.ends_with(".tsx"),
            );

            let mut hits = Vec::new();
            let mut declarations = HashMap::<(u32, u32), ReferenceDeclarationView>::new();
            let mut caller_header_unavailable_count = 0usize;
            for reference in file_refs {
                if built >= total_limit {
                    break;
                }
                let ref_line_0 = reference.line_range.0 as usize;
                let ctx_start = ref_line_0.saturating_sub(context_lines);
                let ctx_end = if content_lines.is_empty() {
                    0
                } else {
                    (ref_line_0 + context_lines).min(content_lines.len() - 1)
                };
                let evidence = evidence_index
                    .as_ref()
                    .map(|index| index.for_reference(reference.byte_range))
                    .unwrap_or_default();
                let enclosing_annotation = reference_context_annotation(&evidence);
                if let Some(caller) = evidence.caller {
                    let caller_view = ReferenceDeclarationView {
                        definition_byte_range: caller.definition_byte_range,
                        definition_line_range: caller.definition_line_range,
                        byte_range: caller.byte_range,
                        line_number: caller.line_number,
                        signature_start_line: caller.signature_start_line,
                        is_callable: caller.is_callable,
                        node_kind: caller.node_kind,
                        scope: "caller".to_string(),
                        identity: caller.identity.map(|identity| {
                            ReferenceDeclarationIdentityView {
                                name: identity.name,
                                byte_range: identity.byte_range,
                            }
                        }),
                        text: caller.text,
                    };
                    declarations
                        .entry(caller.byte_range)
                        .and_modify(|existing| *existing = caller_view.clone())
                        .or_insert(caller_view);
                } else {
                    caller_header_unavailable_count += 1;
                }
                for declaration in evidence.lexical_parents {
                    declarations.entry(declaration.byte_range).or_insert(
                        ReferenceDeclarationView {
                            definition_byte_range: declaration.definition_byte_range,
                            definition_line_range: declaration.definition_line_range,
                            byte_range: declaration.byte_range,
                            line_number: declaration.line_number,
                            signature_start_line: declaration.signature_start_line,
                            is_callable: declaration.is_callable,
                            node_kind: declaration.node_kind,
                            scope: if declaration.is_callable {
                                "lexical parent function"
                            } else {
                                "lexical parent type"
                            }
                            .to_string(),
                            identity: declaration.identity.map(|identity| {
                                ReferenceDeclarationIdentityView {
                                    name: identity.name,
                                    byte_range: identity.byte_range,
                                }
                            }),
                            text: declaration.text,
                        },
                    );
                }

                let context_lines = if content_lines.is_empty() {
                    Vec::new()
                } else {
                    content_lines[ctx_start..=ctx_end]
                        .iter()
                        .enumerate()
                        .map(|(i, line)| {
                            let zero_based_line = ctx_start + i;
                            ReferenceContextLineView {
                                line_number: (zero_based_line + 1) as u32,
                                text: (*line).to_string(),
                                is_reference_line: zero_based_line == ref_line_0,
                                enclosing_annotation: if zero_based_line == ref_line_0 {
                                    enclosing_annotation.clone()
                                } else {
                                    None
                                },
                            }
                        })
                        .collect()
                };

                hits.push(ReferenceHitView { context_lines });
                built += 1;
            }

            if !hits.is_empty() {
                let mut all_declarations: Vec<_> = declarations.into_values().collect();
                all_declarations.sort_by_key(|declaration| {
                    (declaration.scope != "caller", declaration.byte_range)
                });
                let caller_declaration_count = all_declarations.len();
                let mut caller_declarations = Vec::new();
                let mut visible_bytes = 0usize;
                for declaration in all_declarations {
                    let cost = declaration.text.len() + declaration.node_kind.len() + 48;
                    if caller_declarations.len() < metadata_headers_remaining
                        && cost <= metadata_header_bytes_remaining.saturating_sub(visible_bytes)
                    {
                        visible_bytes += cost;
                        caller_declarations.push(declaration);
                    }
                }
                let shown_headers = caller_declarations.len();
                metadata_headers_remaining =
                    metadata_headers_remaining.saturating_sub(shown_headers);
                metadata_header_bytes_remaining =
                    metadata_header_bytes_remaining.saturating_sub(visible_bytes);
                files.push(ReferenceFileView {
                    file_path,
                    hits,
                    caller_declarations,
                    caller_declaration_count,
                    caller_declarations_omitted: caller_declaration_count - shown_headers,
                    caller_header_unavailable_count,
                });
            }
        }

        let mut target_candidates = Vec::new();
        let mut target_indexed_file_parse_coverage_complete =
            self.metadata_only_skipped_paths().next().is_none();
        for (path, indexed_file) in self.all_files() {
            if !matches!(
                indexed_file.parse_status,
                crate::live_index::store::ParseStatus::Parsed
            ) {
                target_indexed_file_parse_coverage_complete = false;
            }
            let matching_symbols: Vec<_> = indexed_file
                .symbols
                .iter()
                .filter(|symbol| symbol.name == target_name)
                .collect();
            let evidence_index = (!matching_symbols.is_empty())
                .then(|| {
                    crate::parsing::reference_evidence::ReferenceEvidenceIndex::new(
                        &indexed_file.content,
                        &indexed_file.language,
                        indexed_file.relative_path.ends_with(".tsx"),
                    )
                })
                .flatten();
            for symbol in matching_symbols {
                target_candidates.push(ReferenceTargetCandidateView {
                    path: path.clone(),
                    name: symbol.name.clone(),
                    kind: symbol.kind.to_string(),
                    line_range: symbol.line_range,
                    byte_range: symbol.byte_range,
                    header: evidence_index
                        .as_ref()
                        .and_then(|index| index.for_declaration(symbol.byte_range))
                        .map(|header| header.text),
                });
            }
        }
        target_candidates.sort_by(|left, right| {
            (&left.path, left.byte_range, &left.kind, &left.name).cmp(&(
                &right.path,
                right.byte_range,
                &right.kind,
                &right.name,
            ))
        });
        let target_candidate_count = target_candidates.len();
        let mut visible_target_candidates = Vec::new();
        let mut visible_target_bytes = 0usize;
        for candidate in target_candidates {
            let cost = candidate.path.len()
                + candidate.name.len()
                + candidate.kind.len()
                + candidate.header.as_ref().map_or(32, String::len)
                + 48;
            if visible_target_candidates.len() < MAX_REFERENCE_TARGET_CANDIDATES
                && visible_target_bytes + cost <= MAX_REFERENCE_TARGET_BYTES
            {
                visible_target_bytes += cost;
                visible_target_candidates.push(candidate);
            }
        }

        FindReferencesView {
            total_refs: refs.len(),
            total_files,
            files,
            target_candidate_count,
            target_candidates: visible_target_candidates,
            target_indexed_file_parse_coverage_complete,
            test_references_excluded: None,
            unproven_uses: Vec::new(),
            unlinked_uses: 0,
        }
    }

    /// Capture a full trace view for a symbol, composing existing captures.
    ///
    /// This is the one-call semantic investigation that replaces the common
    /// search_symbols → get_symbol_context(bundle) → find_dependents → get_file_context pattern.
    pub fn capture_trace_symbol_view(
        &self,
        path: &str,
        name: &str,
        kind_filter: Option<&str>,
        symbol_line: Option<u32>,
        sections: Option<&[String]>,
        _include_tests: bool,
    ) -> TraceSymbolView {
        // Reuse context_bundle for the core symbol + callers + callees + type_usages + deps.
        let bundle = self.capture_context_bundle_view(path, name, kind_filter, symbol_line);

        let found = match bundle {
            ContextBundleView::FileNotFound { path } => {
                return TraceSymbolView::FileNotFound { path };
            }
            ContextBundleView::AmbiguousSymbol {
                path,
                name,
                candidate_lines,
            } => {
                return TraceSymbolView::AmbiguousSymbol {
                    path,
                    name,
                    candidate_lines,
                };
            }
            ContextBundleView::SymbolNotFound {
                relative_path,
                symbol_names,
                name,
            } => {
                return TraceSymbolView::SymbolNotFound {
                    relative_path,
                    symbol_names,
                    name,
                };
            }
            ContextBundleView::Found(view) => *view,
        };

        let wants = |section: &str| -> bool {
            sections
                .map(|s| s.iter().any(|v| v.eq_ignore_ascii_case(section)))
                .unwrap_or(true)
        };

        // Dependents: files that import the target file.
        let dependents = if wants("dependents") {
            self.capture_find_dependents_view(path)
        } else {
            FindDependentsView { files: vec![] }
        };

        // Siblings: symbols at the same depth in the same file.
        let siblings = if wants("siblings") {
            self.get_file(path)
                .map(|file| {
                    // Find the target symbol to get its depth.
                    let target_depth = file
                        .symbols
                        .iter()
                        .find(|s| {
                            s.name == name
                                && kind_filter
                                    .map(|k| super::search::symbol_kind_filter_matches(k, &s.kind))
                                    .unwrap_or(true)
                                && symbol_line.map(|l| s.line_range.0 + 1 == l).unwrap_or(true)
                        })
                        .map(|s| s.depth)
                        .unwrap_or(0);

                    file.symbols
                        .iter()
                        .filter(|s| s.depth == target_depth && s.name != name)
                        .map(|s| SiblingSymbolView {
                            name: s.name.clone(),
                            kind_label: s.kind.to_string(),
                            line_range: (s.line_range.0 + 1, s.line_range.1 + 1),
                        })
                        .collect()
                })
                .unwrap_or_default()
        } else {
            vec![]
        };

        // Trait implementations.
        let implementations = if wants("implementations") {
            self.capture_implementations_view(name, None)
        } else {
            ImplementationsView {
                entries: vec![],
                test_implementations_excluded: None,
            }
        };

        TraceSymbolView::Found(Box::new(TraceSymbolFoundView {
            context_bundle: found,
            dependents,
            siblings,
            implementations,
            git_activity: None, // Filled in by the tool method which has access to git_temporal.
        }))
    }

    /// Capture a focused inspection view around a specific line.
    pub fn capture_inspect_match_view(
        &self,
        path: &str,
        line: u32,
        context_lines: Option<u32>,
        sibling_limit: Option<u32>,
    ) -> InspectMatchView {
        let Some(file) = self.get_file(path) else {
            return InspectMatchView::FileNotFound {
                path: path.to_string(),
            };
        };

        // 1. Render excerpt (simple around-line logic).
        let content = String::from_utf8_lossy(&file.content);
        let lines: Vec<&str> = content.lines().collect();

        if line as usize > lines.len() || line == 0 {
            return InspectMatchView::LineOutOfBounds {
                path: file.relative_path.clone(),
                line,
                total_lines: lines.len(),
            };
        }

        let anchor = line as usize;
        let context = context_lines.unwrap_or(3) as usize;
        let start = anchor.saturating_sub(context).max(1);
        let end = anchor.saturating_add(context).min(lines.len());

        let excerpt = if start > end || start > lines.len() {
            String::new()
        } else {
            (start..=end)
                .map(|ln| format!("{ln}: {}", lines[ln - 1]))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let excerpt = crate::knowledge::masking::with_masked_values_header(
            crate::knowledge::masking::masked_values_header(
                &file.relative_path,
                &file.content,
                file.masks(),
                Some((
                    u32::try_from(start).unwrap_or(u32::MAX),
                    u32::try_from(end).unwrap_or(u32::MAX),
                )),
            ),
            excerpt,
        );

        // 2. Find enclosing symbol (deepest symbol containing the line).
        // `line` input is 1-based, symbol ranges are 0-based inclusive.
        let target_line_0 = line.saturating_sub(1);
        let enclosing_symbol = file
            .symbols
            .iter()
            .filter(|s| s.line_range.0 <= target_line_0 && s.line_range.1 >= target_line_0)
            .max_by_key(|s| s.depth);

        let enclosing = enclosing_symbol.map(|s| EnclosingSymbolView {
            name: s.name.clone(),
            kind_label: s.kind.to_string(),
            line_range: (s.line_range.0 + 1, s.line_range.1 + 1),
        });

        // 2b. Build parent chain: all enclosing symbols sorted by depth
        // (outermost first), e.g. [module, class, method].
        let mut parent_chain: Vec<EnclosingSymbolView> = {
            let mut by_depth: std::collections::BTreeMap<u32, &SymbolRecord> =
                std::collections::BTreeMap::new();
            for s in file
                .symbols
                .iter()
                .filter(|s| s.line_range.0 <= target_line_0 && s.line_range.1 >= target_line_0)
            {
                by_depth
                    .entry(s.depth)
                    .and_modify(|existing| {
                        // Keep the tightest (smallest) range at each depth.
                        let existing_span = existing.line_range.1 - existing.line_range.0;
                        let new_span = s.line_range.1 - s.line_range.0;
                        if new_span < existing_span {
                            *existing = s;
                        }
                    })
                    .or_insert(s);
            }
            by_depth
                .into_values()
                .map(|s| EnclosingSymbolView {
                    name: s.name.clone(),
                    kind_label: s.kind.to_string(),
                    line_range: (s.line_range.0 + 1, s.line_range.1 + 1),
                })
                .collect()
        };
        parent_chain.sort_by_key(|v| v.line_range.0);

        // 3. Find siblings (same depth as enclosing, or depth 0).
        let target_depth = enclosing_symbol.map(|s| s.depth).unwrap_or(0);
        let limit = sibling_limit.unwrap_or(10) as usize;
        let mut siblings: Vec<SiblingSymbolView> = file
            .symbols
            .iter()
            .filter(|s| s.depth == target_depth)
            .map(|s| SiblingSymbolView {
                name: s.name.clone(),
                kind_label: s.kind.to_string(),
                line_range: (s.line_range.0 + 1, s.line_range.1 + 1),
            })
            .collect();
        let siblings_overflow = if limit == 0 {
            // sibling_limit=0 means suppress siblings entirely — no overflow hint either.
            siblings.clear();
            0
        } else if siblings.len() > limit {
            let overflow = siblings.len() - limit;
            siblings.truncate(limit);
            overflow
        } else {
            0
        };

        InspectMatchView::Found(InspectMatchFoundView {
            path: file.relative_path.clone(),
            line,
            excerpt,
            enclosing,
            parent_chain,
            siblings,
            siblings_overflow,
        })
    }

    /// Capture the data needed to render `repo_outline` without holding the read lock.
    pub fn capture_repo_outline_view(&self) -> RepoOutlineView {
        use crate::live_index::search::NoisePolicy;
        let gi_ref = self
            .gitignore
            .as_ref()
            .and_then(|rules| rules.noise.as_ref());
        // US3 / SC-004: when the index knows its canonical root, drop any stored
        // path that resolves outside it (absolute-escape or `..`-escape). No root
        // recorded (empty/bootstrap index) => no filtering.
        let root = self.indexed_root.as_deref();
        let mut files: Vec<RepoOutlineFileView> = self
            .all_files()
            .filter(|(relative_path, _)| {
                root.is_none_or(|root| path_within_indexed_root(relative_path.as_str(), root))
            })
            .map(|(relative_path, file)| RepoOutlineFileView {
                noise_class: NoisePolicy::classify_path(relative_path, gi_ref),
                relative_path: relative_path.clone(),
                language: file.language,
                symbol_count: file.symbols.len(),
            })
            .collect();
        files.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));

        let total_symbols = files.iter().map(|file| file.symbol_count).sum();

        RepoOutlineView {
            total_files: files.len(),
            total_symbols,
            files,
        }
    }

    /// Return sorted relative paths matching a basename, case-insensitively.
    pub fn find_files_by_basename(&self, basename: &str) -> Vec<&str> {
        self.files_by_basename
            .get(&basename.to_ascii_lowercase())
            .map(|paths| paths.iter().map(|path| path.as_str()).collect())
            .unwrap_or_default()
    }

    /// Return sorted relative paths containing the given directory component, case-insensitively.
    pub fn find_files_by_dir_component(&self, component: &str) -> Vec<&str> {
        self.files_by_dir_component
            .get(&component.to_ascii_lowercase())
            .map(|paths| paths.iter().map(|path| path.as_str()).collect())
            .unwrap_or_default()
    }

    // -----------------------------------------------------------------------
    // Cross-reference query methods (Phase 4, Plan 02)
    // -----------------------------------------------------------------------

    /// Find all `ReferenceRecord`s across the repo that match `name`.
    ///
    /// # Arguments
    /// * `name` — the reference name to look up. If it contains `::` or `.`,
    ///   it is treated as a qualified name and matched against `qualified_name`.
    ///   Otherwise matched against `name`.
    /// * `kind_filter` — when `Some(k)`, only references of kind `k` are returned.
    /// * `include_filtered` — when `false` (default), built-in type names and
    ///   single-letter generic parameters are silently filtered out (returns empty).
    ///   Set to `true` to bypass that filter.
    ///
    /// # Alias resolution (XREF-05)
    /// In addition to the direct reverse-index lookup, the method also checks
    /// every file's `alias_map`. If a file declares `alias_map["Map"] = "HashMap"`,
    /// then searching for `"HashMap"` will also yield references stored under `"Map"`.
    ///
    /// Returns a `Vec` of `(file_path, &ReferenceRecord)` tuples.
    pub fn find_references_for_name(
        &self,
        name: &str,
        kind_filter: Option<ReferenceKind>,
        include_filtered: bool,
    ) -> Vec<(&str, &ReferenceRecord)> {
        self.find_references_for_name_impl(name, kind_filter, include_filtered, true)
    }

    fn find_references_for_name_impl(
        &self,
        name: &str,
        kind_filter: Option<ReferenceKind>,
        include_filtered: bool,
        include_imported_values: bool,
    ) -> Vec<(&str, &ReferenceRecord)> {
        let is_qualified = name.contains("::") || name.contains('.');

        let mut results: Vec<(&str, &ReferenceRecord)> = Vec::new();

        if is_qualified {
            // Qualified lookup: the reverse index is keyed by simple name, not qualified name.
            // We must scan all files and match against the qualified_name field.
            for (file_path, file) in &self.files {
                for reference in &file.references {
                    if let Some(qn) = reference.qualified_name.as_deref() {
                        if qn != name {
                            continue;
                        }
                    } else {
                        continue;
                    }
                    if let Some(kf) = kind_filter
                        && reference.kind != kf
                    {
                        continue;
                    }
                    if !include_filtered && is_filtered_name(&reference.name, &file.language) {
                        continue;
                    }
                    results.push((file_path.as_str(), reference));
                }
            }
        } else {
            // Simple lookup: use the reverse index for O(1) name lookup.
            self.collect_refs_for_key(name, kind_filter, include_filtered, &mut results);

            // Alias resolution: find any alias that resolves to `name`.
            // e.g. alias_map["Map"] = "HashMap" means we also look up "Map".
            // Query each alias key once even when many importers use it.
            let mut seen_aliases = HashSet::new();
            let aliases = self
                .files
                .values()
                .flat_map(|file| {
                    file.alias_map
                        .iter()
                        .filter(|(alias, original)| {
                            alias.as_str() != name && original.as_str() == name
                        })
                        .map(|(alias, _)| alias.as_str())
                })
                .filter(|&alias| seen_aliases.insert(alias));

            for alias in aliases {
                let mut alias_hits = Vec::new();
                self.collect_refs_for_key(alias, kind_filter, include_filtered, &mut alias_hits);
                // A proven value is associated with its lexical binding, not
                // with an alias of the same spelling in some other file.
                results.extend(alias_hits.into_iter().filter(|(path, reference)| {
                    reference.kind != ReferenceKind::ValueUse
                        || self.get_file(path).is_some_and(|file| {
                            !matches!(
                                file.language,
                                LanguageId::Python
                                    | LanguageId::JavaScript
                                    | LanguageId::TypeScript
                            )
                        })
                }));
            }

            // D13 recall: qualified-call construction sites (`Foo::new()`,
            // `Foo::default()`, C++ `Foo::method()`) are keyed in `reverse_index`
            // under the leaf segment (`new`), not the qualifier (`Foo`). They DO
            // retain the full `qualified_name` (`Foo::new`, `a::b::Foo::new`), so
            // also match any ref whose IMMEDIATE QUALIFIER (the segment directly
            // before the leaf) == `name`. So `find_references(X)` surfaces every
            // qualified-call site where X is the immediate qualifier of the call,
            // at any path depth: `X::method()`, `a::b::X::method()`,
            // `Color::Red`. Struct/composite literals already land under the head
            // via the unscoped `(type_identifier)` capture, so they need nothing
            // here.
            //
            // Limitation: it matches the IMMEDIATE qualifier only. In
            // `X::Inner::method()` the immediate qualifier is `Inner`, so the
            // site is recalled by `find_references("Inner")`, NOT
            // `find_references("X")` (X is an outer module/type, not the
            // call's receiver). This is the correct receiver-of-the-call
            // semantics, not a recall gap for the constructed type.
            // ponytail: O(all refs) scan, mirroring the qualified branch above; an
            // explicit head index would make it O(1) if find_references is ever hot.
            //
            // Dedup head-match pushes against refs already collected by the
            // reverse-index/alias passes (keyed by file path + byte range). The
            // `reference.name == name` skip below covers the common case, but a ref
            // whose simple name equals a resolved alias AND whose qualified-name head
            // equals `name` could otherwise be pushed twice.
            let already: HashSet<(&str, (u32, u32))> =
                results.iter().map(|(p, r)| (*p, r.byte_range)).collect();
            for (file_path, file) in &self.files {
                for reference in &file.references {
                    // Skip Implements refs: `impl Trait for Foo` carries
                    // name="Trait", qualified_name="Foo" with a byte_range at the
                    // TRAIT token, so a head-match would add a same-line entry
                    // pointing at the WRONG token (the implementor is already found
                    // as its own `type_identifier` ref). Other multi-segment-qn
                    // kinds DO flow through this branch, not calls only: imports
                    // (`use a::b::C`) and type usages also head-match on their
                    // immediate qualifier (e.g. `find_references("collections")`
                    // surfaces `use std::collections::HashMap`). That is
                    // count-neutral vs the prior first-segment match (one head
                    // either way) and a defensible "who uses <segment>" result,
                    // though its byte_range points at the leaf token. Tracked as a
                    // minor head-match noise class in the defect ledger; tighten by
                    // gating to call kinds if it ever matters.
                    if reference.kind == ReferenceKind::Implements {
                        continue;
                    }
                    let Some(qn) = reference.qualified_name.as_deref() else {
                        continue;
                    };
                    // Immediate qualifier = the segment right before the leaf.
                    // Split on `.`/`:`, drop empties (Rust/C++ `::` yields an
                    // empty between the colons), and take the second-to-last
                    // segment; single-segment names use themselves.
                    let segs: Vec<&str> = qn
                        .split(['.', ':'])
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .collect();
                    let head = match segs.len() {
                        0 => continue,
                        1 => segs[0],
                        n => segs[n - 2],
                    };
                    if head != name || reference.name == name {
                        // `reference.name == name` was already covered by the
                        // reverse-index hit above; skip to avoid duplicates.
                        continue;
                    }
                    if let Some(kf) = kind_filter
                        && reference.kind != kf
                    {
                        continue;
                    }
                    if !include_filtered && is_filtered_name(&reference.name, &file.language) {
                        continue;
                    }
                    if already.contains(&(file_path.as_str(), reference.byte_range)) {
                        continue;
                    }
                    results.push((file_path.as_str(), reference));
                }
            }
        }

        if include_imported_values
            && !is_qualified
            && matches!(kind_filter, None | Some(ReferenceKind::ValueUse))
        {
            let mut already: HashSet<_> = results
                .iter()
                .map(|(path, reference)| (*path, reference.byte_range))
                .collect();
            results.extend(
                self.imported_callable_values(name, None)
                    .into_iter()
                    .filter(|value| {
                        (include_filtered
                            || self.get_file(value.path).is_some_and(|file| {
                                !is_filtered_name(&value.reference.name, &file.language)
                            }))
                            && already.insert((value.path, value.reference.byte_range))
                    })
                    .map(|value| (value.path, value.reference)),
            );
        }
        results
    }

    /// Internal helper: look up `lookup_key` in `reverse_index`, resolve each location,
    /// apply kind filter (no qualified-name check), and append matching results.
    ///
    /// Only used for simple (non-qualified) name lookups.
    fn collect_refs_for_key<'a>(
        &'a self,
        lookup_key: &str,
        kind_filter: Option<ReferenceKind>,
        include_filtered: bool,
        results: &mut Vec<(&'a str, &'a ReferenceRecord)>,
    ) {
        if let Some(locations) = self.reverse_index.get(lookup_key) {
            for loc in locations {
                let file = match self.files.get(&loc.file_path) {
                    Some(f) => f,
                    None => continue,
                };
                let reference = match file.references.get(loc.reference_idx as usize) {
                    Some(r) => r,
                    None => continue,
                };
                if let Some(kf) = kind_filter
                    && reference.kind != kf
                {
                    continue;
                }
                if !include_filtered && is_filtered_name(&reference.name, &file.language) {
                    continue;
                }
                results.push((loc.file_path.as_str(), reference));
            }
        }
    }

    /// Check whether a file exports a public symbol with the given name.
    /// Uses a text scan of file content since SymbolRecord has no visibility field.
    #[cfg(test)]
    pub(crate) fn has_pub_symbol(file: &IndexedFile, name: &str) -> bool {
        let is_word_match = |content: &str, pattern: &str| -> bool {
            let mut start = 0;
            while let Some(pos) = content[start..].find(pattern) {
                let abs_pos = start + pos;
                let after = abs_pos + pattern.len();
                if after >= content.len() {
                    return true;
                }
                let ch = content.as_bytes()[after];
                if !(ch.is_ascii_alphanumeric() || ch == b'_') {
                    return true;
                }
                start = abs_pos + 1;
            }
            false
        };

        match file.language {
            LanguageId::Rust => {
                let content = String::from_utf8_lossy(&file.content);
                for keyword in &[
                    "fn", "struct", "enum", "trait", "type", "const", "static", "mod",
                ] {
                    for vis in &["pub ", "pub(crate) ", "pub(super) ", "pub(self) "] {
                        if is_word_match(&content, &format!("{vis}{keyword} {name}")) {
                            return true;
                        }
                    }
                }
                false
            }
            LanguageId::JavaScript | LanguageId::TypeScript => {
                let content = String::from_utf8_lossy(&file.content);
                is_word_match(&content, &format!("export {{ {name}"))
                    || is_word_match(&content, &format!("export {name}"))
                    || is_word_match(&content, &format!("export default {name}"))
                    || is_word_match(&content, &format!("export function {name}"))
                    || is_word_match(&content, &format!("export class {name}"))
                    || is_word_match(&content, &format!("export const {name}"))
                    || is_word_match(&content, &format!("export interface {name}"))
                    || is_word_match(&content, &format!("export type {name}"))
            }
            // Python: all module-level symbols are importable, skip filter
            // Other languages: skip filter to avoid false negatives
            _ => true,
        }
    }

    fn exported_symbol_names(
        file: &IndexedFile,
        target_symbol_names: &HashSet<&str>,
    ) -> HashSet<String> {
        match file.language {
            LanguageId::Rust => {
                let content = String::from_utf8_lossy(&file.content);
                let mut exported = HashSet::new();
                for keyword in [
                    "fn", "struct", "enum", "trait", "type", "const", "static", "mod",
                ] {
                    for prefix in ["pub ", "pub(crate) ", "pub(super) ", "pub(self) "] {
                        let pattern = format!("{prefix}{keyword} ");
                        let mut start = 0usize;
                        while let Some(pos) = content[start..].find(&pattern) {
                            let ident_start = start + pos + pattern.len();
                            let ident_end = content[ident_start..]
                                .find(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_'))
                                .map(|offset| ident_start + offset)
                                .unwrap_or(content.len());
                            if ident_end > ident_start {
                                let name = &content[ident_start..ident_end];
                                if target_symbol_names.contains(name) {
                                    exported.insert(name.to_string());
                                }
                            }
                            start = ident_start.saturating_add(1);
                        }
                    }
                }
                exported
            }
            LanguageId::JavaScript | LanguageId::TypeScript => {
                let content = String::from_utf8_lossy(&file.content);
                let export_tails: Vec<&[u8]> = content
                    .match_indices("export ")
                    .flat_map(|(position, keyword)| {
                        let rest = &content.as_bytes()[position + keyword.len()..];
                        JS_EXPORT_FORMS
                            .iter()
                            .filter_map(move |form| rest.strip_prefix(form.as_bytes()))
                    })
                    .collect();
                target_symbol_names
                    .iter()
                    .copied()
                    .filter(|name| {
                        export_tails
                            .iter()
                            .any(|tail| starts_with_whole_word(tail, name))
                    })
                    .map(str::to_string)
                    .collect()
            }
            _ => target_symbol_names
                .iter()
                .copied()
                .map(str::to_string)
                .collect(),
        }
    }

    /// Find all files that import (depend on) `target_path`.
    ///
    /// Uses two strategies:
    /// 1. **Stem matching** — the import's `name`/`qualified_name` contains the file stem
    ///    as a path segment (e.g. `import db` matches `src/db.rs`).
    /// 2. **Module path matching** — resolves the file to its logical module path
    ///    (e.g. `src/live_index/mod.rs` → `crate::live_index`) and checks if any import
    ///    starts with that module path. This handles `lib.rs`, `mod.rs`, `__init__.py`,
    ///    and `index.js`/`index.ts` which stem matching misses.
    ///
    /// Returns a `Vec` of `(importing_file_path, &import_reference)` tuples.
    pub fn find_dependents_for_file(&self, target_path: &str) -> Vec<(&str, &ReferenceRecord)> {
        self.dependents_among(target_path, None)
    }

    pub(crate) fn find_dependents_for_files<'a>(
        &'a self,
        target_paths: &[&str],
    ) -> Vec<Vec<(&'a str, &'a ReferenceRecord)>> {
        let per_file = target_paths.len() < 2;
        #[cfg(test)]
        let per_file = per_file || PER_FILE_DEPENDENTS.with(std::cell::Cell::get);
        if per_file {
            return target_paths
                .iter()
                .map(|path| self.find_dependents_for_file(path))
                .collect();
        }
        #[cfg(test)]
        DEPENDENT_INDEX_BUILDS.with(|count| count.set(count.get() + 1));
        let candidates = DependentCandidates::build(&self.files);
        super::store::ordered_parallel_map(target_paths, |path| {
            self.dependents_among(path, Some(&candidates))
        })
    }

    fn dependents_among<'a>(
        &'a self,
        target_path: &str,
        among: Option<&DependentCandidates<'a>>,
    ) -> Vec<(&'a str, &'a ReferenceRecord)> {
        let Some(target_file) = self.files.get(target_path) else {
            return vec![];
        };

        // Extract the file stem: "src/db.rs" → "db"
        let stem = std::path::Path::new(target_path)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(target_path);

        // Resolve the logical module path for the target file.
        let module_path = resolve_module_path(target_path, &target_file.language);

        let target_language = target_file.language;
        let target_scope = declared_scope(target_file);
        let target_symbol_names: HashSet<&str> = target_file
            .symbols
            .iter()
            .map(|symbol| symbol.name.as_str())
            .filter(|name| !name.is_empty())
            .collect();
        let exported_target_symbol_names =
            Self::exported_symbol_names(target_file, &target_symbol_names);
        let scan = among.map(|candidates| {
            candidates.for_target(target_path, &target_language, &exported_target_symbol_names)
        });
        let import_scan = |path: &str| among.map(|candidates| candidates.importers_of(path));

        let mut results = Vec::new();

        for (file_path, file) in scan_files(&self.files, scan.as_deref()) {
            #[cfg(test)]
            DEPENDENT_FILES_SCANNED.with(|count| count.set(count.get() + 1));
            // Don't report a file as depending on itself.
            if file_path.as_str() == target_path {
                continue;
            }

            let matching_imports: Vec<&ReferenceRecord> = file
                .references
                .iter()
                .filter(|reference| {
                    matches_target_import(
                        &self.files,
                        file,
                        &target_language,
                        reference,
                        stem,
                        module_path.as_deref(),
                        target_path,
                    )
                })
                .collect();

            if !target_symbol_names.is_empty()
                && (can_match_type_dependents(file, &target_language, target_scope.as_deref())
                    || !matching_imports.is_empty())
            {
                let symbol_refs: Vec<&ReferenceRecord> = file
                    .references
                    .iter()
                    .filter(|reference| {
                        reference.kind != ReferenceKind::Import
                            && target_symbol_names.contains(reference.name.as_str())
                            && exported_target_symbol_names.contains(reference.name.as_str())
                            && (reference.kind == ReferenceKind::TypeUsage
                                || (reference.kind == ReferenceKind::Call
                                    && (reference.qualified_name.as_deref().is_some_and(|qn| {
                                        matches_qualified_name_from(
                                            Some((file, reference)),
                                            &target_language,
                                            qn,
                                            &reference.name,
                                            module_path.as_deref(),
                                        )
                                    }) || (reference.qualified_name.is_none()
                                        && matching_imports
                                            .iter()
                                            .any(|import| import.name == reference.name)))))
                    })
                    .collect();

                if !symbol_refs.is_empty() {
                    results.extend(
                        symbol_refs
                            .into_iter()
                            .map(|reference| (file_path.as_str(), reference)),
                    );
                    continue;
                }
            }

            results.extend(
                matching_imports
                    .into_iter()
                    .map(|reference| (file_path.as_str(), reference)),
            );
        }

        // --- Qualified-call dependents (no import required) ---
        //
        // Files that use fully-qualified calls (e.g. `engine::optimize()`) without
        // a separate `use engine;` import are not caught by matching_imports above.
        // Scan for Call references whose qualified_name suffix-matches the target's
        // module path, so find_dependents stays consistent with find_references.
        if let Some(ref mp) = module_path {
            let already_found: HashSet<&str> = results.iter().map(|(p, _)| *p).collect();

            for (file_path, file) in scan_files(&self.files, scan.as_deref()) {
                if file_path.as_str() == target_path || already_found.contains(file_path.as_str()) {
                    continue;
                }

                // Qualified calls resolve within the importer's own language; a
                // cross-language file cannot depend on this target via a call.
                if !import_languages_compatible(&file.language, &target_language) {
                    continue;
                }

                let qualified_refs: Vec<&ReferenceRecord> = file
                    .references
                    .iter()
                    .filter(|reference| {
                        reference.kind == ReferenceKind::Call
                            && reference.qualified_name.as_deref().is_some_and(|qn| {
                                // The qualified_name must refer to a symbol in the target file.
                                // Check: the ref's simple name is a public symbol in target,
                                // AND the qualified_name suffix-matches the module path.
                                target_symbol_names.contains(reference.name.as_str())
                                    && exported_target_symbol_names
                                        .contains(reference.name.as_str())
                                    && matches_qualified_name_from(
                                        Some((file, reference)),
                                        &target_language,
                                        qn,
                                        &reference.name,
                                        Some(mp),
                                    )
                            })
                    })
                    .collect();

                if !qualified_refs.is_empty() {
                    results.extend(
                        qualified_refs
                            .into_iter()
                            .map(|reference| (file_path.as_str(), reference)),
                    );
                }
            }
        }

        // --- Re-export chain resolution (Rust only, max 2 hops) ---
        //
        // If file X is re-exported via `pub use` in file Y, then files that
        // import from Y are also dependents of X.  We use a BFS with a depth
        // limit to avoid infinite loops and keep the search bounded.
        if target_language == LanguageId::Rust {
            let mut already_found: HashSet<&str> = results.iter().map(|(path, _)| *path).collect();

            let mut visited: HashSet<&str> = HashSet::new();
            visited.insert(target_path);

            // Seed: find files that pub-use-re-export from target
            let mut queue: VecDeque<(&str, u8)> = VecDeque::new();
            let target_import_scan = import_scan(target_path);
            let reexporters = find_reexporters(
                &self.files,
                target_import_scan.as_deref(),
                target_path,
                module_path.as_deref(),
                &target_language,
                stem,
            );
            for re_path in reexporters {
                if visited.insert(re_path) {
                    queue.push_back((re_path, 1));
                }
            }

            while let Some((reexporter_path, depth)) = queue.pop_front() {
                let Some(re_file) = self.files.get(reexporter_path) else {
                    continue;
                };

                let re_stem = std::path::Path::new(reexporter_path)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or(reexporter_path);
                let re_module_path = resolve_module_path(reexporter_path, &re_file.language);

                let reexporter_scan = import_scan(reexporter_path);
                for (file_path, file) in scan_files(&self.files, reexporter_scan.as_deref()) {
                    if file_path.as_str() == target_path
                        || file_path.as_str() == reexporter_path
                        || already_found.contains(file_path.as_str())
                    {
                        continue;
                    }

                    let transitive_imports: Vec<&ReferenceRecord> = file
                        .references
                        .iter()
                        .filter(|reference| {
                            matches_target_import(
                                &self.files,
                                file,
                                &target_language,
                                reference,
                                re_stem,
                                re_module_path.as_deref(),
                                reexporter_path,
                            )
                        })
                        .collect();

                    if !transitive_imports.is_empty() {
                        // Prefer symbol-level usage refs when target symbol names match
                        if !target_symbol_names.is_empty() {
                            let symbol_refs: Vec<&ReferenceRecord> = file
                                .references
                                .iter()
                                .filter(|reference| {
                                    reference.kind != ReferenceKind::Import
                                        && target_symbol_names.contains(reference.name.as_str())
                                        && exported_target_symbol_names
                                            .contains(reference.name.as_str())
                                })
                                .collect();
                            if !symbol_refs.is_empty() {
                                already_found.insert(file_path.as_str());
                                results.extend(
                                    symbol_refs.into_iter().map(|r| (file_path.as_str(), r)),
                                );
                                continue;
                            }
                        }

                        already_found.insert(file_path.as_str());
                        results.extend(
                            transitive_imports
                                .into_iter()
                                .map(|r| (file_path.as_str(), r)),
                        );
                    }
                }

                // Follow the chain one more hop if the re-exporter is itself
                // re-exported by another file (depth limit: 2).
                if depth < 2 {
                    let next_reexporters = find_reexporters(
                        &self.files,
                        reexporter_scan.as_deref(),
                        reexporter_path,
                        re_module_path.as_deref(),
                        &target_language,
                        re_stem,
                    );
                    for next_path in next_reexporters {
                        if visited.insert(next_path) {
                            queue.push_back((next_path, depth + 1));
                        }
                    }
                }
            }
        }

        results.sort_by(|a, b| {
            a.0.cmp(b.0)
                .then(a.1.line_range.0.cmp(&b.1.line_range.0))
                .then(a.1.byte_range.0.cmp(&b.1.byte_range.0))
        });

        // Deduplicate (same file + same byte range = same reference)
        results.dedup_by(|a, b| a.0 == b.0 && a.1.byte_range == b.1.byte_range);

        results
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AdmissionTierLookupView, ContextBundleView, SearchFilesCouplingEvidence,
        SearchFilesCouplingNeighbors, SearchFilesHit, SearchFilesResolveView, SearchFilesTier,
        SearchFilesView,
    };
    use crate::domain::index::{AdmissionTier, SkipReason};
    use crate::domain::{LanguageId, ReferenceKind, ReferenceRecord, SymbolKind, SymbolRecord};
    use crate::live_index::store::{
        CircuitBreakerState, IndexState, IndexedFile, LiveIndex, ParseStatus,
    };
    use crate::watcher_state::{WatcherInfo, WatcherState};
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::time::{Duration, Instant, SystemTime};

    fn make_symbol(name: &str) -> SymbolRecord {
        let byte_range = (0, 10);
        SymbolRecord {
            name: name.to_string(),
            kind: SymbolKind::Function,
            depth: 0,
            sort_order: 0,
            byte_range,
            item_byte_range: Some(byte_range),
            line_range: (0, 1),
            doc_byte_range: None,
        }
    }

    fn make_indexed_file(
        path: &str,
        symbols: Vec<SymbolRecord>,
        status: ParseStatus,
    ) -> IndexedFile {
        IndexedFile {
            relative_path: path.to_string(),
            language: LanguageId::Rust,
            classification: crate::domain::FileClassification::for_code_path(path),
            content: b"fn test() {}".to_vec(),
            symbols,
            parse_status: status,
            parse_diagnostic: None,
            byte_len: 12,
            content_hash: "abc".to_string(),
            references: vec![],
            alias_map: std::collections::HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        }
    }

    fn make_indexed_file_with_language(
        path: &str,
        language: LanguageId,
        symbols: Vec<SymbolRecord>,
        status: ParseStatus,
    ) -> IndexedFile {
        let mut file = make_indexed_file(path, symbols, status);
        file.language = language;
        file
    }

    fn make_index(files: Vec<(&str, IndexedFile)>, tripped: bool) -> LiveIndex {
        let cb = CircuitBreakerState::new(0.20);
        if tripped {
            // Force-trip by recording enough failures
            for i in 0..10 {
                cb.record_success();
                if i < 7 {
                    cb.record_success();
                }
            }
            for i in 0..5 {
                cb.record_failure(&format!("f{i}.rs"), "error");
            }
            cb.should_abort();
        }

        let files_map: std::collections::HashMap<String, std::sync::Arc<IndexedFile>> = files
            .into_iter()
            .map(|(p, f)| (p.to_string(), std::sync::Arc::new(f)))
            .collect();
        let trigram_index = crate::live_index::trigram::TrigramIndex::build_from_files(&files_map);
        let mut index = LiveIndex {
            files: files_map,
            loaded_at: Instant::now(),
            loaded_at_system: std::time::SystemTime::now(),
            load_duration: Duration::from_millis(50),
            cb_state: cb,
            is_empty: false,
            load_source: crate::live_index::store::IndexLoadSource::FreshLoad,
            snapshot_verify_state: crate::live_index::store::SnapshotVerifyState::NotNeeded,
            reverse_index: std::collections::HashMap::new(),
            callable_values: Default::default(),
            files_by_basename: std::collections::HashMap::new(),
            files_by_dir_component: std::collections::HashMap::new(),
            trigram_index,
            gitignore: None,
            manifest_entries: Vec::new(),
            coupling_store: None,
            local_empty_reason: Arc::new(parking_lot::RwLock::new(None)),
            indexed_root: None,
            restore_unproven_paths: Vec::new(),
        };
        // Rebuild the reverse index so xref query tests work.
        index.rebuild_reverse_index();
        index.rebuild_path_indices();
        index
    }

    // --- xref test helpers ---

    fn make_ref(
        name: &str,
        qualified_name: Option<&str>,
        kind: ReferenceKind,
        enclosing: Option<u32>,
        byte_start: u32,
    ) -> ReferenceRecord {
        ReferenceRecord {
            name: name.to_string(),
            qualified_name: qualified_name.map(|s| s.to_string()),
            kind,
            byte_range: (byte_start, byte_start + 10),
            line_range: (byte_start / 100, byte_start / 100),
            enclosing_symbol_index: enclosing,
        }
    }

    /// Build a `Call` reference with byte_range and line_range decoupled.
    ///
    /// `make_ref` hardcodes `line_range = (byte_start/100, byte_start/100)`, which
    /// couples the two and makes it impossible to land a ref both at a real byte
    /// offset (needed for the SF-002 byte-before-`.` receiver check) AND inside a
    /// method's line range (needed for the callee line-containment filter). This
    /// builder lets a test pass the exact byte offset of a call name together with
    /// the line it sits on.
    fn make_call_ref_lines(
        name: &str,
        byte_start: u32,
        line: u32,
        enclosing: Option<u32>,
    ) -> ReferenceRecord {
        ReferenceRecord {
            name: name.to_string(),
            qualified_name: None,
            kind: ReferenceKind::Call,
            byte_range: (byte_start, byte_start + name.len() as u32),
            line_range: (line, line),
            enclosing_symbol_index: enclosing,
        }
    }

    fn make_file_with_refs(
        path: &str,
        refs: Vec<ReferenceRecord>,
        alias_map: HashMap<String, String>,
    ) -> IndexedFile {
        IndexedFile {
            relative_path: path.to_string(),
            language: LanguageId::Rust,
            classification: crate::domain::FileClassification::for_code_path(path),
            content: b"fn test() {}".to_vec(),
            symbols: vec![],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: 12,
            content_hash: "abc".to_string(),
            references: refs,
            alias_map,
            mtime_secs: 0,
            secrets: None,
        }
    }

    fn make_file_with_refs_and_content(
        path: &str,
        language: LanguageId,
        content: &str,
        refs: Vec<ReferenceRecord>,
        symbols: Vec<SymbolRecord>,
    ) -> IndexedFile {
        IndexedFile {
            relative_path: path.to_string(),
            language,
            classification: crate::domain::FileClassification::for_code_path(path),
            content: content.as_bytes().to_vec(),
            symbols,
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: content.len() as u64,
            content_hash: "abc".to_string(),
            references: refs,
            alias_map: HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        }
    }

    fn make_symbol_with_kind_and_line(name: &str, kind: SymbolKind, line: u32) -> SymbolRecord {
        let byte_range = (0, 10);
        SymbolRecord {
            name: name.to_string(),
            kind,
            depth: 0,
            sort_order: 0,
            byte_range,
            item_byte_range: Some(byte_range),
            line_range: (line, line),
            doc_byte_range: None,
        }
    }

    fn make_symbol_with_kind_line_and_bytes(
        name: &str,
        kind: SymbolKind,
        line: u32,
        byte_range: (u32, u32),
    ) -> SymbolRecord {
        SymbolRecord {
            name: name.to_string(),
            kind,
            depth: 0,
            sort_order: 0,
            byte_range,
            item_byte_range: Some(byte_range),
            line_range: (line, line),
            doc_byte_range: None,
        }
    }

    #[test]
    fn test_get_file_returns_some_for_existing() {
        let f = make_indexed_file(
            "src/main.rs",
            vec![make_symbol("main")],
            ParseStatus::Parsed,
        );
        let index = make_index(vec![("src/main.rs", f)], false);
        assert!(index.get_file("src/main.rs").is_some());
    }

    #[test]
    fn test_has_pub_symbol_recognizes_restricted_pub_visibilities() {
        let mut file = make_indexed_file("src/lib.rs", vec![], ParseStatus::Parsed);
        file.content =
            b"pub(super) fn restricted_fn() {}\npub(self) struct Inner {}\nfn private_fn() {}"
                .to_vec();
        assert!(
            super::LiveIndex::has_pub_symbol(&file, "restricted_fn"),
            "pub(super) fn must count as an exported symbol"
        );
        assert!(
            super::LiveIndex::has_pub_symbol(&file, "Inner"),
            "pub(self) struct must count as an exported symbol"
        );
        assert!(
            !super::LiveIndex::has_pub_symbol(&file, "private_fn"),
            "a non-pub fn must not count as exported"
        );
    }

    #[test]
    fn test_get_file_returns_none_for_missing() {
        let index = make_index(vec![], false);
        assert!(index.get_file("nonexistent.rs").is_none());
    }

    #[test]
    fn test_symbols_for_file_returns_slice() {
        let sym = make_symbol("foo");
        let f = make_indexed_file("src/main.rs", vec![sym.clone()], ParseStatus::Parsed);
        let index = make_index(vec![("src/main.rs", f)], false);
        let syms = index.symbols_for_file("src/main.rs");
        assert_eq!(syms.len(), 1);
        assert_eq!(syms[0].name, "foo");
    }

    #[test]
    fn test_symbols_for_file_returns_empty_for_missing() {
        let index = make_index(vec![], false);
        let syms = index.symbols_for_file("nonexistent.rs");
        assert!(syms.is_empty());
    }

    #[test]
    fn test_all_files_returns_all_entries() {
        let f1 = make_indexed_file("a.rs", vec![], ParseStatus::Parsed);
        let f2 = make_indexed_file("b.rs", vec![], ParseStatus::Parsed);
        let index = make_index(vec![("a.rs", f1), ("b.rs", f2)], false);
        let pairs: Vec<_> = index.all_files().collect();
        assert_eq!(pairs.len(), 2);
    }

    #[test]
    fn test_capture_admission_tier_lookup_view_returns_tier1_indexed_metadata() {
        let file = make_indexed_file(
            "src/main.rs",
            vec![make_symbol("main")],
            ParseStatus::Parsed,
        );
        let index = make_index(vec![("src/main.rs", file)], false);
        let expected = || AdmissionTierLookupView {
            tier: AdmissionTier::Normal,
            path: "src/main.rs".to_string(),
            size: Some(12),
            extension: None,
            language: Some(LanguageId::Rust),
            reason: None,
        };
        assert_eq!(
            index.capture_admission_tier_lookup_view("./src/main.rs"),
            Some(expected())
        );
        #[cfg(windows)]
        assert_eq!(
            index.capture_admission_tier_lookup_view("./src\\main.rs"),
            Some(expected())
        );
        #[cfg(not(windows))]
        assert_eq!(
            index.capture_admission_tier_lookup_view("./src\\main.rs"),
            None
        );
    }

    #[test]
    fn test_capture_admission_tier_lookup_view_returns_tier2_skipped_metadata() {
        let mut index = make_index(vec![], false);
        add_metadata_only_skip(
            &mut index,
            "models/v1.safetensors",
            SkipReason::DenylistedExtension,
        );

        let expected = || AdmissionTierLookupView {
            tier: AdmissionTier::MetadataOnly,
            path: "models/v1.safetensors".to_string(),
            size: Some(4096),
            extension: Some("safetensors".to_string()),
            language: None,
            reason: Some(SkipReason::DenylistedExtension),
        };
        assert_eq!(
            index.capture_admission_tier_lookup_view("models/v1.safetensors"),
            Some(expected())
        );
        #[cfg(windows)]
        assert_eq!(
            index.capture_admission_tier_lookup_view("models\\v1.safetensors"),
            Some(expected())
        );
        #[cfg(not(windows))]
        assert_eq!(
            index.capture_admission_tier_lookup_view("models\\v1.safetensors"),
            None
        );
    }

    #[test]
    fn test_capture_admission_tier_lookup_view_returns_tier3_reason() {
        let mut index = make_index(vec![], false);
        add_manifest_disposition(
            &mut index,
            "artifacts/huge.bin",
            150 * 1024 * 1024,
            crate::domain::FileDisposition::HardSkip {
                reason: crate::domain::HardSkipReason::PerFileCeiling,
            },
        );

        let expected = || AdmissionTierLookupView {
            tier: AdmissionTier::HardSkip,
            path: "artifacts/huge.bin".to_string(),
            size: Some(150 * 1024 * 1024),
            extension: Some("bin".to_string()),
            language: None,
            reason: Some(SkipReason::SizeCeiling),
        };
        assert_eq!(
            index.capture_admission_tier_lookup_view("./artifacts/huge.bin"),
            Some(expected())
        );
        #[cfg(windows)]
        assert_eq!(
            index.capture_admission_tier_lookup_view("./artifacts\\huge.bin"),
            Some(expected())
        );
        #[cfg(not(windows))]
        assert_eq!(
            index.capture_admission_tier_lookup_view("./artifacts\\huge.bin"),
            None
        );
    }

    #[test]
    fn test_capture_repo_outline_view_sorts_paths_and_counts_symbols() {
        let f1 = make_indexed_file(
            "src/zeta.rs",
            vec![make_symbol("zeta"), make_symbol("helper")],
            ParseStatus::Parsed,
        );
        let f2 = make_indexed_file(
            "src/alpha.rs",
            vec![make_symbol("alpha")],
            ParseStatus::Parsed,
        );
        let index = make_index(vec![("src/zeta.rs", f1), ("src/alpha.rs", f2)], false);

        let view = index.capture_repo_outline_view();

        assert_eq!(view.total_files, 2);
        assert_eq!(view.total_symbols, 3);
        assert_eq!(
            view.files
                .iter()
                .map(|file| file.relative_path.as_str())
                .collect::<Vec<_>>(),
            vec!["src/alpha.rs", "src/zeta.rs"]
        );
        assert_eq!(view.files[0].symbol_count, 1);
        assert_eq!(view.files[1].symbol_count, 2);
    }

    #[test]
    fn test_capture_repo_outline_view_drops_out_of_root_paths() {
        // US3 / SC-004: with a known workspace root, the full outline must not
        // surface a stored path that escapes it (absolute or `..`-escape).
        let root = std::env::temp_dir().join("sf_us3_root");
        let outside = std::env::temp_dir().join("sf_us3_outside").join("leak.rs");
        let abs_key = outside.to_string_lossy().into_owned();

        let in_root = make_indexed_file(
            "src/main.rs",
            vec![make_symbol("main")],
            ParseStatus::Parsed,
        );
        let dotdot =
            make_indexed_file("../evil.rs", vec![make_symbol("evil")], ParseStatus::Parsed);
        let abs = make_indexed_file(&abs_key, vec![make_symbol("leak")], ParseStatus::Parsed);

        let mut index = make_index(
            vec![
                ("src/main.rs", in_root),
                ("../evil.rs", dotdot),
                (abs_key.as_str(), abs),
            ],
            false,
        );
        index.indexed_root = Some(root);

        let view = index.capture_repo_outline_view();
        let paths: Vec<&str> = view
            .files
            .iter()
            .map(|file| file.relative_path.as_str())
            .collect();
        assert_eq!(
            paths,
            vec!["src/main.rs"],
            "out-of-root and `..`-escaping paths must be omitted"
        );
        assert_eq!(view.total_files, 1);

        // Fallback: no recorded root => no filtering (leave the set unchanged).
        index.indexed_root = None;
        let unguarded = index.capture_repo_outline_view();
        assert_eq!(
            unguarded.total_files, 3,
            "with no indexed_root the guard must not drop anything"
        );
    }

    #[test]
    fn test_capture_repo_outline_view_keeps_all_in_root_paths() {
        // US3 guard (must stay green): a clean in-root repo's full outline
        // file count is unchanged by the containment guard.
        let root = std::env::temp_dir().join("sf_us3_clean_root");
        let f1 = make_indexed_file(
            "src/alpha.rs",
            vec![make_symbol("alpha")],
            ParseStatus::Parsed,
        );
        let f2 = make_indexed_file(
            "src/nested/beta.rs",
            vec![make_symbol("beta")],
            ParseStatus::Parsed,
        );
        let mut index = make_index(
            vec![("src/alpha.rs", f1), ("src/nested/beta.rs", f2)],
            false,
        );
        index.indexed_root = Some(root);

        let view = index.capture_repo_outline_view();
        assert_eq!(view.total_files, 2, "in-root files must be unaffected");
        let paths: Vec<&str> = view
            .files
            .iter()
            .map(|file| file.relative_path.as_str())
            .collect();
        assert_eq!(paths, vec!["src/alpha.rs", "src/nested/beta.rs"]);
    }

    #[test]
    fn test_capture_file_outline_view_clones_path_and_symbols() {
        let f = make_indexed_file(
            "src/main.rs",
            vec![make_symbol("main"), make_symbol("helper")],
            ParseStatus::Parsed,
        );
        let index = make_index(vec![("src/main.rs", f)], false);

        let view = index
            .capture_file_outline_view("src/main.rs")
            .expect("captured outline view");

        assert_eq!(view.relative_path, "src/main.rs");
        assert_eq!(
            view.symbols
                .iter()
                .map(|symbol| symbol.name.as_str())
                .collect::<Vec<_>>(),
            vec!["main", "helper"]
        );
    }

    #[test]
    fn test_capture_symbol_detail_view_clones_content_and_symbols() {
        let f = make_indexed_file(
            "src/lib.rs",
            vec![make_symbol("foo"), make_symbol("bar")],
            ParseStatus::Parsed,
        );
        let index = make_index(vec![("src/lib.rs", f)], false);

        let view = index
            .capture_symbol_detail_view("src/lib.rs")
            .expect("captured symbol detail view");

        assert_eq!(view.relative_path, "src/lib.rs");
        assert_eq!(view.content, b"fn test() {}".to_vec());
        assert_eq!(
            view.symbols
                .iter()
                .map(|symbol| symbol.name.as_str())
                .collect::<Vec<_>>(),
            vec!["foo", "bar"]
        );
    }

    #[test]
    fn test_capture_file_content_view_clones_path_and_content() {
        let f = make_indexed_file("src/lib.rs", vec![], ParseStatus::Parsed);
        let index = make_index(vec![("src/lib.rs", f)], false);

        let view = index
            .capture_file_content_view("src/lib.rs")
            .expect("captured file content view");

        assert_eq!(view.relative_path, "src/lib.rs");
        assert_eq!(view.content, b"fn test() {}".to_vec());
    }

    #[test]
    fn test_capture_shared_file_returns_same_arc_entry() {
        let f = make_indexed_file("src/lib.rs", vec![], ParseStatus::Parsed);
        let index = make_index(vec![("src/lib.rs", f)], false);

        let shared = index
            .capture_shared_file("src/lib.rs")
            .expect("captured shared file");
        let stored = index.files.get("src/lib.rs").expect("stored file");

        assert!(std::sync::Arc::ptr_eq(stored, &shared));
        assert_eq!(shared.relative_path, "src/lib.rs");
        assert_eq!(shared.content, b"fn test() {}".to_vec());
    }

    #[test]
    fn test_capture_shared_file_for_scope_exact_returns_same_arc_entry() {
        let f = make_indexed_file("src/lib.rs", vec![], ParseStatus::Parsed);
        let index = make_index(vec![("src/lib.rs", f)], false);

        let shared = index
            .capture_shared_file_for_scope(&super::PathScope::exact("src/lib.rs"))
            .expect("captured scoped shared file");
        let stored = index.files.get("src/lib.rs").expect("stored file");

        assert!(std::sync::Arc::ptr_eq(stored, &shared));
    }

    #[test]
    fn test_capture_shared_file_for_scope_unique_prefix_returns_only_match() {
        let index = make_index(
            vec![
                (
                    "src/lib.rs",
                    make_indexed_file("src/lib.rs", vec![], ParseStatus::Parsed),
                ),
                (
                    "src/main.rs",
                    make_indexed_file("src/main.rs", vec![], ParseStatus::Parsed),
                ),
                (
                    "tests/lib_test.rs",
                    make_indexed_file("tests/lib_test.rs", vec![], ParseStatus::Parsed),
                ),
            ],
            false,
        );

        let unique = index
            .capture_shared_file_for_scope(&super::PathScope::prefix("tests/"))
            .expect("unique prefix should resolve");
        assert_eq!(unique.relative_path, "tests/lib_test.rs");

        // When multiple files match a prefix, the function returns the shortest
        // path (sorted by length). "src/lib.rs" (10 chars) < "src/main.rs" (11).
        let multi_match = index
            .capture_shared_file_for_scope(&super::PathScope::prefix("src/"))
            .expect("prefix with multiple matches should return shortest path");
        assert_eq!(multi_match.relative_path, "src/lib.rs");

        let any = index.capture_shared_file_for_scope(&super::PathScope::any());
        assert!(any.is_none(), "Any scope should not guess a single file");
    }

    #[test]
    fn test_capture_what_changed_timestamp_view_sorts_paths() {
        let f1 = make_indexed_file("src/z.rs", vec![], ParseStatus::Parsed);
        let f2 = make_indexed_file("src/a.rs", vec![], ParseStatus::Parsed);
        let index = make_index(vec![("src/z.rs", f1), ("src/a.rs", f2)], false);

        let view = index.capture_what_changed_timestamp_view();

        assert!(view.loaded_secs >= 0);
        assert_eq!(
            view.paths,
            vec!["src/a.rs".to_string(), "src/z.rs".to_string()]
        );
    }

    fn add_manifest_disposition(
        index: &mut LiveIndex,
        path: &str,
        size: u64,
        disposition: crate::domain::FileDisposition,
    ) {
        index.manifest_entries.push(crate::domain::CatalogEntry {
            path: crate::domain::CatalogPath {
                public_id: path.to_string(),
                normalized_utf8: Some(path.to_string()),
            },
            size,
            language: None,
            classification: crate::domain::FileClassification {
                class: crate::domain::FileClass::Text,
                is_generated: false,
                is_test: false,
                is_vendor: false,
                is_config: false,
            },
            disposition,
            content_hash: None,
        });
    }

    fn add_metadata_only_skip(index: &mut LiveIndex, path: &str, reason: SkipReason) {
        let reason = match reason {
            SkipReason::DependencyLockfile => crate::domain::MetadataOnlyReason::Lockfile,
            SkipReason::BinaryContent => crate::domain::MetadataOnlyReason::Binary,
            SkipReason::SizeThreshold | SkipReason::SizeCeiling => {
                crate::domain::MetadataOnlyReason::OversizedData
            }
            SkipReason::DenylistedExtension
            | SkipReason::Untracked
            | SkipReason::GeneratedOutput => crate::domain::MetadataOnlyReason::GeneratedOrVendor,
            SkipReason::UnsupportedLanguage
            | SkipReason::UnsupportedTextEncoding
            | SkipReason::PolicyWithheld
            | SkipReason::LfsPointer
            | SkipReason::UnsupportedPath
            | SkipReason::Unreadable => crate::domain::MetadataOnlyReason::UnsupportedTextEncoding,
        };
        add_manifest_disposition(
            index,
            path,
            4096,
            crate::domain::FileDisposition::MetadataOnly { reason },
        );
    }

    // Fix 1(a): a query matching only a Tier-2 lockfile returns it labeled
    // metadata-only instead of NotFound.
    #[test]
    fn test_capture_search_files_view_surfaces_tier2_metadata_only_path() {
        let mut index = make_index(vec![], false);
        add_metadata_only_skip(
            &mut index,
            "backend/package-lock.json",
            SkipReason::DependencyLockfile,
        );

        let view = index.capture_search_files_view("package-lock", 20, None, None);

        match view {
            SearchFilesView::Found {
                total_matches,
                hits,
                ..
            } => {
                assert_eq!(total_matches, 1, "the Tier-2 path counts toward matches");
                assert_eq!(hits.len(), 1);
                assert_eq!(hits[0].tier, SearchFilesTier::MetadataOnly);
                assert_eq!(hits[0].path, "backend/package-lock.json");
                assert_eq!(hits[0].metadata_reason.as_deref(), Some("lockfile"));
            }
            other => panic!("expected Found with a metadata-only hit, got {other:?}"),
        }
    }

    // Fix 1(b): a query matching both real source AND a Tier-2 path ranks every
    // source hit above the Tier-2 hit (the rank floor), regardless of path score.
    #[test]
    fn test_capture_search_files_view_ranks_all_source_above_tier2() {
        // The lockfile's path scores higher on the loose-token query "lock"
        // than the source files, yet the rank floor must still pin it last.
        let mut index = make_index(
            vec![
                (
                    "src/lock_manager.rs",
                    make_indexed_file("src/lock_manager.rs", vec![], ParseStatus::Parsed),
                ),
                (
                    "src/util/locking.rs",
                    make_indexed_file("src/util/locking.rs", vec![], ParseStatus::Parsed),
                ),
            ],
            false,
        );
        add_metadata_only_skip(&mut index, "Cargo.lock", SkipReason::DependencyLockfile);

        let view = index.capture_search_files_view("lock", 20, None, None);

        match view {
            SearchFilesView::Found {
                total_matches,
                hits,
                ..
            } => {
                assert_eq!(total_matches, 3);
                let metadata_pos = hits
                    .iter()
                    .position(|h| h.tier == SearchFilesTier::MetadataOnly)
                    .expect("metadata-only hit present");
                // Every hit before the metadata hit must be Tier-1 (non-metadata),
                // and the metadata hit must be the LAST hit.
                assert_eq!(
                    metadata_pos,
                    hits.len() - 1,
                    "metadata-only hit must sort last: {hits:?}"
                );
                assert!(
                    hits[..metadata_pos]
                        .iter()
                        .all(|h| h.tier != SearchFilesTier::MetadataOnly),
                    "all source hits must precede the metadata hit: {hits:?}"
                );
                assert_eq!(hits[metadata_pos].path, "Cargo.lock");
            }
            other => panic!("expected Found, got {other:?}"),
        }
    }

    // Fix 1(c): a vendored Tier-2 path stays suppressed under the default
    // vendor filter (include_vendor=false), exactly like vendored Tier-1 paths.
    #[test]
    fn test_capture_search_files_view_vendor_filter_suppresses_tier2() {
        let mut index = make_index(vec![], false);
        add_metadata_only_skip(
            &mut index,
            "node_modules/leftpad/package-lock.json",
            SkipReason::DependencyLockfile,
        );

        // Default (vendor hidden): the vendored lockfile must NOT surface.
        let hidden = index.capture_search_files_view_with_noise(
            "package-lock",
            20,
            None,
            None,
            false,
            true,
            &super::PathScope::Any,
        );
        assert!(
            matches!(hidden, SearchFilesView::NotFound { .. }),
            "vendored Tier-2 path must be suppressed by default: {hidden:?}"
        );

        // include_vendor=true: now it surfaces as metadata-only.
        let shown = index.capture_search_files_view_with_noise(
            "package-lock",
            20,
            None,
            None,
            true,
            true,
            &super::PathScope::Any,
        );
        match shown {
            SearchFilesView::Found { hits, .. } => {
                assert_eq!(hits.len(), 1);
                assert_eq!(hits[0].tier, SearchFilesTier::MetadataOnly);
                assert_eq!(hits[0].path, "node_modules/leftpad/package-lock.json");
            }
            other => panic!("expected Found with vendor included, got {other:?}"),
        }
    }

    // Fix 1(d): resolve=true on an exact Tier-2 path resolves with the
    // metadata-only label instead of returning NotFound.
    #[test]
    fn test_capture_search_files_resolve_view_resolves_tier2_with_label() {
        let mut index = make_index(vec![], false);
        add_metadata_only_skip(
            &mut index,
            "backend/package-lock.json",
            SkipReason::DependencyLockfile,
        );

        let expected = || SearchFilesResolveView::ResolvedMetadataOnly {
            path: "backend/package-lock.json".to_string(),
            reason: "lockfile".to_string(),
        };
        assert_eq!(
            index.capture_search_files_resolve_view("./backend/package-lock.json"),
            expected()
        );
        #[cfg(windows)]
        assert_eq!(
            index.capture_search_files_resolve_view("./backend\\package-lock.json"),
            expected()
        );
        #[cfg(not(windows))]
        assert!(matches!(
            index.capture_search_files_resolve_view("./backend\\package-lock.json"),
            SearchFilesResolveView::NotFound { .. }
        ));
    }

    // Coverage honesty (spec 021 / testpilot receipt): resolve=true by BASENAME
    // must also find a Tier-2 path when no parsed file matches — a real,
    // addressable file must never be reported nonexistent just because the hint
    // was not the full relative path.
    #[test]
    fn test_capture_search_files_resolve_view_resolves_tier2_by_basename() {
        let mut index = make_index(vec![], false);
        add_metadata_only_skip(
            &mut index,
            "src/app/services/recorder.service.ts",
            SkipReason::SizeThreshold,
        );

        let view = index.capture_search_files_resolve_view("recorder.service.ts");

        assert_eq!(
            view,
            SearchFilesResolveView::ResolvedMetadataOnly {
                path: "src/app/services/recorder.service.ts".to_string(),
                reason: SkipReason::SizeThreshold.to_string(),
            }
        );
    }

    // Parsed candidates keep precedence: a Tier-1 basename match wins over a
    // Tier-2 path with the same basename (the fallback fires only when the
    // parsed candidate set is empty).
    #[test]
    fn test_resolve_tier2_fallback_never_shadows_parsed_candidates() {
        let mut index = make_index(
            vec![(
                "src/util.ts",
                make_indexed_file("src/util.ts", vec![], ParseStatus::Parsed),
            )],
            false,
        );
        add_metadata_only_skip(&mut index, "dist/util.ts", SkipReason::GeneratedOutput);

        let view = index.capture_search_files_resolve_view("util.ts");

        assert_eq!(
            view,
            SearchFilesResolveView::Resolved {
                path: "src/util.ts".to_string(),
            }
        );
    }

    // Fix 1 (glob): a glob query also matches Tier-2 paths, appended below the
    // Tier-1 hits and carrying the metadata label.
    #[test]
    fn test_capture_search_files_view_glob_includes_tier2_below_source() {
        let mut index = make_index(
            vec![(
                "src/config.json",
                make_indexed_file("src/config.json", vec![], ParseStatus::Parsed),
            )],
            false,
        );
        add_metadata_only_skip(
            &mut index,
            "package-lock.json",
            SkipReason::DependencyLockfile,
        );

        let view = index.capture_search_files_view("*.json", 20, None, None);

        match view {
            SearchFilesView::Found {
                total_matches,
                hits,
                ..
            } => {
                assert_eq!(total_matches, 2);
                // Tier-1 source first, Tier-2 metadata last.
                assert_eq!(hits[0].path, "src/config.json");
                assert_eq!(hits[0].tier, SearchFilesTier::StrongPath);
                assert_eq!(hits[1].path, "package-lock.json");
                assert_eq!(hits[1].tier, SearchFilesTier::MetadataOnly);
                assert_eq!(hits[1].metadata_reason.as_deref(), Some("lockfile"));
            }
            other => panic!("expected Found, got {other:?}"),
        }
    }

    #[test]
    fn test_capture_search_files_resolve_view_returns_exact_path_match() {
        let index = make_index(
            vec![(
                "src/protocol/tools.rs",
                make_indexed_file("src/protocol/tools.rs", vec![], ParseStatus::Parsed),
            )],
            false,
        );

        let expected = || SearchFilesResolveView::Resolved {
            path: "src/protocol/tools.rs".to_string(),
        };
        assert_eq!(
            index.capture_search_files_resolve_view("./src/protocol/tools.rs"),
            expected()
        );
        #[cfg(windows)]
        assert_eq!(
            index.capture_search_files_resolve_view("./src\\protocol\\tools.rs"),
            expected()
        );
        #[cfg(not(windows))]
        assert!(matches!(
            index.capture_search_files_resolve_view("./src\\protocol\\tools.rs"),
            SearchFilesResolveView::NotFound { .. }
        ));
    }

    #[test]
    fn test_capture_search_files_resolve_view_uses_basename_and_dir_component_narrowing() {
        let index = make_index(
            vec![
                (
                    "src/protocol/tools.rs",
                    make_indexed_file("src/protocol/tools.rs", vec![], ParseStatus::Parsed),
                ),
                (
                    "src/sidecar/tools.rs",
                    make_indexed_file("src/sidecar/tools.rs", vec![], ParseStatus::Parsed),
                ),
            ],
            false,
        );

        let view = index.capture_search_files_resolve_view("protocol/tools.rs");

        assert_eq!(
            view,
            SearchFilesResolveView::Resolved {
                path: "src/protocol/tools.rs".to_string()
            }
        );
    }

    #[test]
    fn test_capture_search_files_resolve_view_falls_back_to_partial_path_match() {
        let index = make_index(
            vec![(
                "src/protocol/tools.rs",
                make_indexed_file("src/protocol/tools.rs", vec![], ParseStatus::Parsed),
            )],
            false,
        );

        let view = index.capture_search_files_resolve_view("protocol/tools");

        assert_eq!(
            view,
            SearchFilesResolveView::Resolved {
                path: "src/protocol/tools.rs".to_string()
            }
        );
    }

    #[test]
    fn test_capture_search_files_resolve_view_returns_bounded_ambiguous_matches() {
        let index = make_index(
            vec![
                (
                    "src/lib.rs",
                    make_indexed_file("src/lib.rs", vec![], ParseStatus::Parsed),
                ),
                (
                    "tests/lib.rs",
                    make_indexed_file("tests/lib.rs", vec![], ParseStatus::Parsed),
                ),
            ],
            false,
        );

        let view = index.capture_search_files_resolve_view("lib.rs");

        assert_eq!(
            view,
            SearchFilesResolveView::Ambiguous {
                hint: "lib.rs".to_string(),
                matches: vec!["src/lib.rs".to_string(), "tests/lib.rs".to_string()],
                overflow_count: 0,
            }
        );
    }

    #[test]
    fn test_capture_search_files_view_groups_tiers_and_caps_results() {
        let index = make_index(
            vec![
                (
                    "src/protocol/tools.rs",
                    make_indexed_file("src/protocol/tools.rs", vec![], ParseStatus::Parsed),
                ),
                (
                    "src/sidecar/tools.rs",
                    make_indexed_file("src/sidecar/tools.rs", vec![], ParseStatus::Parsed),
                ),
                (
                    "src/protocol/tools_helper.rs",
                    make_indexed_file("src/protocol/tools_helper.rs", vec![], ParseStatus::Parsed),
                ),
            ],
            false,
        );

        let view = index.capture_search_files_view("protocol/tools.rs", 2, None, None);

        assert_eq!(
            view,
            SearchFilesView::Found {
                query: "protocol/tools.rs".to_string(),
                total_matches: 2,
                overflow_count: 0,
                hits: vec![
                    SearchFilesHit {
                        tier: SearchFilesTier::StrongPath,
                        path: "src/protocol/tools.rs".to_string(),
                        coupling_score: None,
                        shared_commits: None,
                        metadata_reason: None,
                    },
                    SearchFilesHit {
                        tier: SearchFilesTier::Basename,
                        path: "src/sidecar/tools.rs".to_string(),
                        coupling_score: None,
                        shared_commits: None,
                        metadata_reason: None,
                    },
                ],
            }
        );
    }

    #[test]
    fn test_capture_search_files_view_returns_loose_path_matches_for_component_query() {
        let index = make_index(
            vec![
                (
                    "src/live_index/query.rs",
                    make_indexed_file("src/live_index/query.rs", vec![], ParseStatus::Parsed),
                ),
                (
                    "src/live_index/store.rs",
                    make_indexed_file("src/live_index/store.rs", vec![], ParseStatus::Parsed),
                ),
            ],
            false,
        );

        let view = index.capture_search_files_view("live_index", 20, None, None);

        assert_eq!(
            view,
            SearchFilesView::Found {
                query: "live_index".to_string(),
                total_matches: 2,
                overflow_count: 0,
                hits: vec![
                    SearchFilesHit {
                        tier: SearchFilesTier::LoosePath,
                        path: "src/live_index/query.rs".to_string(),
                        coupling_score: None,
                        shared_commits: None,
                        metadata_reason: None,
                    },
                    SearchFilesHit {
                        tier: SearchFilesTier::LoosePath,
                        path: "src/live_index/store.rs".to_string(),
                        coupling_score: None,
                        shared_commits: None,
                        metadata_reason: None,
                    },
                ],
            }
        );
    }

    #[test]
    fn test_capture_search_files_view_matches_package_manifest_hints() {
        let manifest = br#"{"name":"is-plain-obj","description":"Check if a value is a plain object","files":["index.js"],"exports":"./index.js","keywords":["object","test"]}"#;
        let mut package = make_indexed_file("package.json", vec![], ParseStatus::Parsed);
        package.content = manifest.to_vec();
        package.byte_len = manifest.len() as u64;

        let index = make_index(
            vec![
                ("package.json", package),
                (
                    "index.js",
                    make_indexed_file("index.js", vec![], ParseStatus::Parsed),
                ),
                (
                    "test.js",
                    make_indexed_file("test.js", vec![], ParseStatus::Parsed),
                ),
            ],
            false,
        );

        let view = index.capture_search_files_view("test files for plain object", 20, None, None);

        if let SearchFilesView::Found { hits, .. } = view {
            let paths: Vec<&str> = hits.iter().map(|h| h.path.as_str()).collect();
            assert!(
                paths.contains(&"index.js"),
                "expected index.js from package manifest: {paths:?}"
            );
            assert!(
                paths.contains(&"test.js"),
                "expected test.js when query mentions tests: {paths:?}"
            );
        } else {
            panic!("expected Found view for package manifest hint, got {view:?}");
        }
    }

    #[test]
    fn test_capture_search_files_view_prefix_matching() {
        let index = make_index(
            vec![
                (
                    "src/orchestrator.rs",
                    make_indexed_file("src/orchestrator.rs", vec![], ParseStatus::Parsed),
                ),
                (
                    "src/orchestration.rs",
                    make_indexed_file("src/orchestration.rs", vec![], ParseStatus::Parsed),
                ),
                (
                    "src/other.rs",
                    make_indexed_file("src/other.rs", vec![], ParseStatus::Parsed),
                ),
            ],
            false,
        );

        // "orchestrat" should find both orchestrator.rs and orchestration.rs via prefix matching.
        let view = index.capture_search_files_view("orchestrat", 10, None, None);
        if let SearchFilesView::Found { hits, .. } = view {
            let paths: Vec<&str> = hits.iter().map(|h| h.path.as_str()).collect();
            assert!(
                paths.contains(&"src/orchestrator.rs"),
                "expected orchestrator.rs in results: {paths:?}"
            );
            assert!(
                paths.contains(&"src/orchestration.rs"),
                "expected orchestration.rs in results: {paths:?}"
            );
            assert!(
                !paths.contains(&"src/other.rs"),
                "unexpected other.rs in results: {paths:?}"
            );
        } else {
            panic!("expected found view for prefix query 'orchestrat'");
        }
    }

    #[test]
    fn test_capture_search_files_view_boosts_local_results() {
        let index = make_index(
            vec![
                (
                    "src/client/utils.rs",
                    make_indexed_file("src/client/utils.rs", vec![], ParseStatus::Parsed),
                ),
                (
                    "src/server/utils.rs",
                    make_indexed_file("src/server/utils.rs", vec![], ParseStatus::Parsed),
                ),
            ],
            false,
        );

        // When in server context, server utils should rank first.
        let view_server =
            index.capture_search_files_view("utils.rs", 10, Some("src/server/main.rs"), None);
        if let SearchFilesView::Found { hits, .. } = view_server {
            assert_eq!(hits[0].path, "src/server/utils.rs");
        } else {
            panic!("expected found view");
        }

        // When in client context, client utils should rank first.
        let view_client =
            index.capture_search_files_view("utils.rs", 10, Some("src/client/main.rs"), None);
        if let SearchFilesView::Found { hits, .. } = view_client {
            assert_eq!(hits[0].path, "src/client/utils.rs");
        } else {
            panic!("expected found view");
        }
    }

    #[test]
    fn test_capture_search_files_with_coupling_filters_obsidian_internals() {
        let index = make_index(
            vec![
                (
                    "wiki/notes.md",
                    make_indexed_file("wiki/notes.md", vec![], ParseStatus::Parsed),
                ),
                (
                    "wiki/.obsidian/notes.md",
                    make_indexed_file("wiki/.obsidian/notes.md", vec![], ParseStatus::Parsed),
                ),
                (
                    ".obsidian/plugins/dataview/styles.css",
                    make_indexed_file(
                        ".obsidian/plugins/dataview/styles.css",
                        vec![],
                        ParseStatus::Parsed,
                    ),
                ),
            ],
            false,
        );
        let mut neighbors = SearchFilesCouplingNeighbors::new();
        neighbors.insert(
            "wiki/notes.md".to_string(),
            SearchFilesCouplingEvidence {
                shared_commits: 3,
                weighted_score: 3.0,
            },
        );
        neighbors.insert(
            "wiki/.obsidian/notes.md".to_string(),
            SearchFilesCouplingEvidence {
                shared_commits: 9,
                weighted_score: 9.0,
            },
        );

        let view = index.capture_search_files_view_with_noise(
            "notes.md",
            10,
            None,
            Some(("wiki/notes.md", &neighbors)),
            true,
            false,
            &super::PathScope::Any,
        );

        assert_eq!(
            view,
            SearchFilesView::Found {
                query: "notes.md".to_string(),
                total_matches: 1,
                overflow_count: 0,
                hits: vec![SearchFilesHit {
                    tier: SearchFilesTier::CoChange,
                    path: "wiki/notes.md".to_string(),
                    coupling_score: Some(1.0),
                    shared_commits: Some(3),
                    metadata_reason: None,
                }],
            }
        );
    }

    #[test]
    fn test_capture_find_dependents_view_groups_files_and_lines() {
        let target = make_file_with_refs_and_content(
            "src/db.rs",
            LanguageId::Rust,
            "pub fn connect() {}\n",
            vec![],
            vec![SymbolRecord {
                name: "connect".to_string(),
                kind: SymbolKind::Function,
                depth: 0,
                sort_order: 0,
                byte_range: (0, 18),
                line_range: (0, 0),
                doc_byte_range: None,
                item_byte_range: None,
            }],
        );
        let importer = make_file_with_refs_and_content(
            "src/app.rs",
            LanguageId::Rust,
            "use crate::db;\nfn run() { db::connect(); }\n",
            vec![
                make_ref("db", Some("crate::db"), ReferenceKind::Import, None, 0),
                make_ref(
                    "connect",
                    Some("db::connect"),
                    ReferenceKind::Call,
                    Some(0),
                    100,
                ),
            ],
            vec![SymbolRecord {
                name: "run".to_string(),
                kind: SymbolKind::Function,
                depth: 0,
                sort_order: 0,
                byte_range: (15, 38),
                line_range: (1, 1),
                doc_byte_range: None,
                item_byte_range: None,
            }],
        );
        let index = make_index(vec![("src/db.rs", target), ("src/app.rs", importer)], false);

        let view = index.capture_find_dependents_view("src/db.rs");

        assert_eq!(view.files.len(), 1);
        assert_eq!(view.files[0].file_path, "src/app.rs");
        assert_eq!(view.files[0].lines[0].line_number, 2);
        assert!(view.files[0].lines[0].line_content.contains("connect"));
    }

    #[test]
    fn find_references_includes_zero_hit_target_and_exact_header() {
        let content = "fn target() {}";
        let symbol = make_symbol_with_kind_line_and_bytes(
            "target",
            SymbolKind::Function,
            0,
            (0, content.len() as u32),
        );
        let file = make_file_with_refs_and_content(
            "src/target.rs",
            LanguageId::Rust,
            content,
            vec![],
            vec![symbol],
        );
        let index = make_index(vec![("src/target.rs", file)], false);
        let view = index.capture_find_references_view("target", Some("call"), 10);

        assert_eq!(view.total_refs, 0);
        assert_eq!(view.target_candidate_count, 1);
        assert!(view.target_indexed_file_parse_coverage_complete);
        assert!(
            view.target_candidates[0]
                .header
                .as_deref()
                .is_some_and(|header| header.contains("fn target()"))
        );
        #[cfg(feature = "server")]
        {
            let rendered = crate::protocol::format::find_references_result_view(
                &view,
                "target",
                &crate::protocol::format::OutputLimits::default(),
            );
            assert!(rendered.contains("Unique among indexed records: yes"));
            assert!(rendered.contains("fn target()"));
        }
    }

    #[test]
    fn find_references_counts_all_exact_candidates_before_display_cap() {
        let mut content = String::new();
        let mut symbols = Vec::new();
        for line in 0..40 {
            let start = content.len();
            content.push_str("fn target() {}\n");
            let end = content.len() - 1;
            symbols.push(make_symbol_with_kind_line_and_bytes(
                "target",
                SymbolKind::Function,
                line,
                (start as u32, end as u32),
            ));
        }
        let file = make_file_with_refs_and_content(
            "src/overloads.rs",
            LanguageId::Rust,
            &content,
            vec![],
            symbols,
        );
        let index = make_index(vec![("src/overloads.rs", file)], false);
        let view = index.capture_find_references_view("target", Some("call"), 10);
        assert_eq!(view.total_refs, 0);
        assert_eq!(view.target_candidate_count, 40);
        assert_eq!(view.target_candidates.len(), 32);
        #[cfg(feature = "server")]
        {
            let rendered = crate::protocol::format::find_references_result_view(
                &view,
                "target",
                &crate::protocol::format::OutputLimits::default(),
            );
            assert!(rendered.contains("8 more candidates omitted"));
            assert!(rendered.contains("Unique among indexed records: no / unproven"));
        }
    }

    #[test]
    fn find_references_bounds_many_caller_headers_with_truthful_omission_count() {
        let mut content = String::new();
        let mut symbols = Vec::new();
        let mut references = Vec::new();
        for index in 0..40 {
            let start = content.len();
            content.push_str(&format!("fn caller_{index}() {{ target(); }}\n"));
            let end = content.len() - 1;
            let call_start = content[start..end].find("target").unwrap() + start;
            symbols.push(make_symbol_with_kind_line_and_bytes(
                &format!("caller_{index}"),
                SymbolKind::Function,
                index,
                (start as u32, end as u32),
            ));
            references.push(make_call_ref_lines(
                "target",
                call_start as u32,
                index,
                Some(index),
            ));
        }
        let file = make_file_with_refs_and_content(
            "src/callers.rs",
            LanguageId::Rust,
            &content,
            references,
            symbols,
        );
        let index = make_index(vec![("src/callers.rs", file)], false);
        let view = index.capture_find_references_view("target", Some("call"), 100);
        assert_eq!(view.total_refs, 40);
        assert_eq!(view.files[0].caller_declaration_count, 40);
        assert_eq!(view.files[0].caller_declarations.len(), 32);
        assert_eq!(view.files[0].caller_declarations_omitted, 8);
        #[cfg(feature = "server")]
        {
            let rendered = crate::protocol::format::find_references_result_view(
                &view,
                "target",
                &crate::protocol::format::OutputLimits::default(),
            );
            assert!(rendered.contains("8 omitted by metadata cap"));
        }
    }

    #[test]
    fn find_references_respects_aggregate_caller_header_byte_cap() {
        let mut content = String::new();
        let mut symbols = Vec::new();
        let mut references = Vec::new();
        for index in 0..10 {
            let start = content.len();
            let params = (0..19)
                .map(|parameter| {
                    format!("arg{parameter}: SomeReallyLongParameterTypeName{parameter}")
                })
                .collect::<Vec<_>>()
                .join(", ");
            content.push_str(&format!("fn caller_{index}({params}) {{ target(); }}\n"));
            let end = content.len() - 1;
            let call_start = content[start..end].find("target").unwrap() + start;
            symbols.push(make_symbol_with_kind_line_and_bytes(
                &format!("caller_{index}"),
                SymbolKind::Function,
                index,
                (start as u32, end as u32),
            ));
            references.push(make_call_ref_lines(
                "target",
                call_start as u32,
                index,
                Some(index),
            ));
        }
        let file = make_file_with_refs_and_content(
            "src/long-callers.rs",
            LanguageId::Rust,
            &content,
            references,
            symbols,
        );
        let index = make_index(vec![("src/long-callers.rs", file)], false);
        let view = index.capture_find_references_view("target", Some("call"), 1000);
        let headers = &view.files[0].caller_declarations;
        assert!(
            headers.len() < 10,
            "aggregate cap should omit at least one header"
        );
        let cost = headers
            .iter()
            .map(|header| header.text.len() + header.node_kind.len() + 48)
            .sum::<usize>();
        assert!(cost <= super::MAX_REFERENCE_METADATA_HEADER_BYTES);
        assert_eq!(
            view.files[0].caller_declarations_omitted,
            10 - headers.len()
        );
    }

    #[test]
    fn nested_scope_is_promoted_to_caller_when_it_has_its_own_reference() {
        let content = "fn outer() { fn inner() { target(); } target(); }\n";
        let first_call = content.find("target").unwrap();
        let second_call = content.rfind("target").unwrap();
        let file = make_file_with_refs_and_content(
            "src/nested.rs",
            LanguageId::Rust,
            content,
            vec![
                make_call_ref_lines("target", first_call as u32, 0, Some(0)),
                make_call_ref_lines("target", second_call as u32, 0, Some(0)),
            ],
            vec![make_symbol_with_kind_line_and_bytes(
                "outer",
                SymbolKind::Function,
                0,
                (0, content.len() as u32),
            )],
        );
        let index = make_index(vec![("src/nested.rs", file)], false);
        let view = index.capture_find_references_view("target", Some("call"), 1000);
        let outer = view.files[0]
            .caller_declarations
            .iter()
            .find(|declaration| declaration.text.starts_with("fn outer"))
            .expect("outer caller is retained");
        assert_eq!(outer.scope, "caller");
    }

    #[test]
    fn test_capture_find_references_view_groups_context_lines() {
        let target = make_file_with_refs_and_content(
            "src/lib.rs",
            LanguageId::Rust,
            "fn process() {}\n",
            vec![],
            vec![SymbolRecord {
                name: "process".to_string(),
                kind: SymbolKind::Function,
                depth: 0,
                sort_order: 0,
                byte_range: (0, 14),
                line_range: (0, 0),
                doc_byte_range: None,
                item_byte_range: None,
            }],
        );
        let caller = make_file_with_refs_and_content(
            "src/app.rs",
            LanguageId::Rust,
            "fn run() {\n    process();\n}\n",
            vec![make_ref("process", None, ReferenceKind::Call, Some(0), 100)],
            vec![SymbolRecord {
                name: "run".to_string(),
                kind: SymbolKind::Function,
                depth: 0,
                sort_order: 0,
                byte_range: (0, 28),
                line_range: (0, 1),
                doc_byte_range: None,
                item_byte_range: None,
            }],
        );
        let index = make_index(vec![("src/lib.rs", target), ("src/app.rs", caller)], false);

        let view = index.capture_find_references_view("process", Some("call"), 200);

        assert_eq!(view.total_refs, 1);
        assert_eq!(view.files.len(), 1);
        assert_eq!(view.files[0].file_path, "src/app.rs");
        assert_eq!(view.files[0].hits[0].context_lines[1].line_number, 2);
        assert!(
            view.files[0].hits[0].context_lines[1]
                .text
                .contains("process")
        );
        assert!(view.files[0].caller_declarations.is_empty());
        assert_eq!(view.files[0].caller_header_unavailable_count, 1);
    }

    #[test]
    fn test_find_references_annotation_accepts_proven_eof_row_boundary() {
        let content = "fn caller() { hit(); }\n";
        let call_start = content.find("hit").unwrap();
        let caller = make_file_with_refs_and_content(
            "src/eof.rs",
            LanguageId::Rust,
            content,
            vec![make_call_ref_lines("hit", call_start as u32, 0, None)],
            vec![SymbolRecord {
                name: "caller".to_string(),
                kind: SymbolKind::Function,
                depth: 0,
                sort_order: 0,
                byte_range: (0, content.len() as u32),
                line_range: (0, 1),
                doc_byte_range: None,
                item_byte_range: None,
            }],
        );
        let index = make_index(vec![("src/eof.rs", caller)], false);

        let view = index.capture_find_references_view("hit", Some("call"), 10);
        let reference_line = view.files[0].hits[0]
            .context_lines
            .iter()
            .find(|line| line.is_reference_line)
            .unwrap();

        assert_eq!(view.total_refs, 1);
        assert!(
            reference_line
                .enclosing_annotation
                .as_deref()
                .is_some_and(|annotation| annotation.contains("AST caller function_item"))
        );
        assert_eq!(view.files[0].caller_header_unavailable_count, 0);
    }

    #[test]
    fn test_find_references_annotation_selects_callable_inside_nested_impl() {
        let content = "fn outer(){ impl Local { fn inner(){ hit(); } } }";
        let inner_start = content.find("fn inner").unwrap();
        let inner_end = content[inner_start..].find("}").unwrap() + inner_start + 1;
        let impl_start = content.find("impl Local").unwrap();
        let impl_end = content[impl_start..].find("} }").unwrap() + impl_start + 1;
        let call_start = content.find("hit").unwrap();
        let symbols = vec![
            make_symbol_with_kind_line_and_bytes(
                "outer",
                SymbolKind::Function,
                0,
                (0, content.len() as u32),
            ),
            make_symbol_with_kind_line_and_bytes(
                "Local",
                SymbolKind::Impl,
                0,
                (impl_start as u32, impl_end as u32),
            ),
            make_symbol_with_kind_line_and_bytes(
                "inner",
                SymbolKind::Function,
                0,
                (inner_start as u32, inner_end as u32),
            ),
        ];
        let caller = make_file_with_refs_and_content(
            "src/caller.rs",
            LanguageId::Rust,
            content,
            vec![make_call_ref_lines("hit", call_start as u32, 0, Some(1))],
            symbols,
        );
        let index = make_index(vec![("src/caller.rs", caller)], false);

        let view = index.capture_find_references_view("hit", Some("call"), 10);
        let hit = &view.files[0].hits[0];
        let annotation = hit.context_lines[0]
            .enclosing_annotation
            .as_deref()
            .unwrap();

        assert_eq!(view.total_refs, 1);
        assert_eq!(hit.context_lines[0].line_number, 1);
        assert_eq!(hit.context_lines[0].text, content);
        assert!(annotation.contains("AST caller function_item"));
        let headers = &view.files[0].caller_declarations;
        assert!(
            headers
                .iter()
                .any(|header| header.scope == "caller" && header.text.contains("fn inner"))
        );
        assert!(
            headers
                .iter()
                .any(|header| header.scope == "lexical parent type"
                    && header.text.contains("impl Local"))
        );
        assert!(headers.iter().any(|header| {
            header.scope == "lexical parent function" && header.text.contains("fn outer")
        }));
    }

    #[test]
    fn test_find_references_annotation_distinguishes_duplicate_overload_names() {
        let content = "impl First { fn value() { hit(); } }\nimpl Second { fn value() { hit(); } }";
        let method_starts: Vec<usize> = content
            .match_indices("fn value")
            .map(|(index, _)| index)
            .collect();
        let impl_starts: Vec<usize> = content
            .match_indices("impl ")
            .map(|(index, _)| index)
            .collect();
        let method_end = |start: usize| content[start..].find('}').unwrap() + start + 1;
        let first_call = content.find("hit").unwrap();
        let second_call = content.rfind("hit").unwrap();
        let first_method_end = method_end(method_starts[0]);
        let second_method_end = method_end(method_starts[1]);
        let first_impl_end = content[impl_starts[0]..].find(" }").unwrap() + impl_starts[0] + 2;
        let second_impl_end = content[impl_starts[1]..].find(" }").unwrap() + impl_starts[1] + 2;
        let symbols = vec![
            make_symbol_with_kind_line_and_bytes(
                "First",
                SymbolKind::Impl,
                0,
                (impl_starts[0] as u32, first_impl_end as u32),
            ),
            make_symbol_with_kind_line_and_bytes(
                "value",
                SymbolKind::Method,
                0,
                (method_starts[0] as u32, first_method_end as u32),
            ),
            make_symbol_with_kind_line_and_bytes(
                "Second",
                SymbolKind::Impl,
                1,
                (impl_starts[1] as u32, second_impl_end as u32),
            ),
            make_symbol_with_kind_line_and_bytes(
                "value",
                SymbolKind::Method,
                1,
                (method_starts[1] as u32, second_method_end as u32),
            ),
        ];
        let caller = make_file_with_refs_and_content(
            "src/overloads.rs",
            LanguageId::Rust,
            content,
            vec![
                make_call_ref_lines("hit", first_call as u32, 0, Some(0)),
                make_call_ref_lines("hit", second_call as u32, 1, Some(2)),
            ],
            symbols,
        );
        let index = make_index(vec![("src/overloads.rs", caller)], false);

        let view = index.capture_find_references_view("hit", Some("call"), 10);
        let annotation_for = |hit: &super::ReferenceHitView| {
            hit.context_lines
                .iter()
                .find(|line| line.is_reference_line)
                .and_then(|line| line.enclosing_annotation.clone())
                .unwrap()
        };
        let first = annotation_for(&view.files[0].hits[0]);
        let second = annotation_for(&view.files[0].hits[1]);

        assert_eq!(view.total_refs, 2);
        assert_eq!(
            view.files[0].hits[0]
                .context_lines
                .iter()
                .find(|line| line.is_reference_line)
                .unwrap()
                .line_number,
            1,
        );
        assert_eq!(
            view.files[0].hits[1]
                .context_lines
                .iter()
                .find(|line| line.is_reference_line)
                .unwrap()
                .line_number,
            2,
        );
        assert!(first.contains("AST caller function_item"));
        assert!(second.contains("AST caller function_item"));
        let headers = &view.files[0].caller_declarations;
        assert!(
            headers
                .iter()
                .any(|header| header.scope == "caller" && header.text.contains("fn value()"))
        );
        assert!(
            headers
                .iter()
                .any(|header| header.scope == "lexical parent type"
                    && header.text.contains("impl First"))
        );
        assert!(
            headers
                .iter()
                .any(|header| header.scope == "lexical parent type"
                    && header.text.contains("impl Second"))
        );
    }

    #[test]
    fn test_find_references_annotation_omits_ambiguous_callable_tie() {
        let content = "fn outer(){ fn first(){ hit(); } }";
        let outer_end = content.len() as u32;
        let inner_start = content.find("fn first").unwrap();
        let inner_end = content[inner_start..].find("}").unwrap() + inner_start + 1;
        let call_start = content.find("hit").unwrap();
        let ambiguous_range = (inner_start as u32, inner_end as u32);
        let caller = make_file_with_refs_and_content(
            "src/ambiguous.rs",
            LanguageId::Rust,
            content,
            vec![make_call_ref_lines("hit", call_start as u32, 0, Some(0))],
            vec![
                make_symbol_with_kind_line_and_bytes(
                    "outer",
                    SymbolKind::Function,
                    0,
                    (0, outer_end),
                ),
                make_symbol_with_kind_line_and_bytes(
                    "first",
                    SymbolKind::Function,
                    0,
                    ambiguous_range,
                ),
                make_symbol_with_kind_line_and_bytes(
                    "other",
                    SymbolKind::Function,
                    0,
                    ambiguous_range,
                ),
            ],
        );
        let index = make_index(vec![("src/ambiguous.rs", caller)], false);

        let view = index.capture_find_references_view("hit", Some("call"), 10);
        let reference_line = view.files[0].hits[0]
            .context_lines
            .iter()
            .find(|line| line.is_reference_line)
            .unwrap();

        assert_eq!(view.total_refs, 1);
        assert_eq!(reference_line.line_number, 1);
        assert!(
            reference_line
                .enclosing_annotation
                .as_deref()
                .is_some_and(|annotation| { annotation.contains("AST caller function_item") })
        );
    }
    #[test]
    fn test_find_references_annotation_uses_byte_containment_for_same_line_scopes() {
        let content = "fn outer(){fn inner(){ hit(); }}";
        let outer_start = content.find("fn outer").unwrap();
        let inner_start = content.find("fn inner").unwrap();
        let inner_end = content.rfind("}").unwrap();
        let call_start = content.find("hit").unwrap();
        let caller = make_file_with_refs_and_content(
            "src/same_line.rs",
            LanguageId::Rust,
            content,
            vec![make_call_ref_lines("hit", call_start as u32, 0, Some(0))],
            vec![
                make_symbol_with_kind_line_and_bytes(
                    "outer",
                    SymbolKind::Function,
                    0,
                    (outer_start as u32, content.len() as u32),
                ),
                make_symbol_with_kind_line_and_bytes(
                    "inner",
                    SymbolKind::Function,
                    0,
                    (inner_start as u32, inner_end as u32 + 1),
                ),
            ],
        );
        let index = make_index(vec![("src/same_line.rs", caller)], false);

        let view = index.capture_find_references_view("hit", Some("call"), 10);
        let annotation = view.files[0].hits[0].context_lines[0]
            .enclosing_annotation
            .as_deref()
            .unwrap();

        assert_eq!(view.total_refs, 1);
        assert_eq!(view.files[0].hits[0].context_lines[0].line_number, 1);
        assert!(annotation.contains("AST caller function_item"));
        assert!(
            view.files[0]
                .caller_declarations
                .iter()
                .any(|header| { header.scope == "caller" && header.text.contains("fn inner") })
        );
    }

    #[test]
    fn test_capture_find_references_view_interleaves_test_files() {
        let source_ref = make_file_with_refs_and_content(
            "src/lib.rs",
            LanguageId::Rust,
            "pub fn target() {}\n",
            vec![],
            vec![],
        );
        let bench_ref = make_file_with_refs_and_content(
            "benches/bench.rs",
            LanguageId::Rust,
            "fn bench() { target(); }\n",
            vec![make_ref("target", None, ReferenceKind::Call, None, 0)],
            vec![],
        );
        let test_ref = make_file_with_refs_and_content(
            "tests/unit.rs",
            LanguageId::Rust,
            "fn test_target() { target(); }\n",
            vec![make_ref("target", None, ReferenceKind::Call, None, 0)],
            vec![],
        );
        let index = make_index(
            vec![
                ("src/lib.rs", source_ref),
                ("benches/bench.rs", bench_ref),
                ("tests/unit.rs", test_ref),
            ],
            false,
        );

        let view = index.capture_find_references_view("target", None, 200);

        assert_eq!(view.files.len(), 2);
        assert_eq!(view.files[0].file_path, "benches/bench.rs");
        assert_eq!(view.files[1].file_path, "tests/unit.rs");
    }

    #[test]
    fn test_capture_context_bundle_view_collects_owned_sections() {
        let target = make_file_with_refs_and_content(
            "src/db.rs",
            LanguageId::Rust,
            "fn process() {\n    helper();\n}\nfn helper() {}\n",
            vec![make_ref("helper", None, ReferenceKind::Call, Some(0), 100)],
            vec![
                SymbolRecord {
                    name: "process".to_string(),
                    kind: SymbolKind::Function,
                    depth: 0,
                    sort_order: 0,
                    byte_range: (0, 30),
                    line_range: (0, 2),
                    doc_byte_range: None,
                    item_byte_range: None,
                },
                SymbolRecord {
                    name: "helper".to_string(),
                    kind: SymbolKind::Function,
                    depth: 0,
                    sort_order: 1,
                    byte_range: (31, 45),
                    line_range: (3, 3),
                    doc_byte_range: None,
                    item_byte_range: None,
                },
            ],
        );
        let caller = make_file_with_refs_and_content(
            "src/app.rs",
            LanguageId::Rust,
            "use crate::db::process;\nfn run() {\n    process();\n    let value: process;\n}\n",
            vec![
                make_ref("db", Some("crate::db"), ReferenceKind::Import, Some(0), 0),
                make_ref(
                    "process",
                    Some("crate::db::process"),
                    ReferenceKind::Call,
                    Some(0),
                    100,
                ),
                make_ref(
                    "process",
                    Some("crate::db::process"),
                    ReferenceKind::TypeUsage,
                    Some(0),
                    200,
                ),
            ],
            vec![SymbolRecord {
                name: "run".to_string(),
                kind: SymbolKind::Function,
                depth: 0,
                sort_order: 0,
                byte_range: (0, 52),
                line_range: (0, 3),
                doc_byte_range: None,
                item_byte_range: None,
            }],
        );
        let index = make_index(vec![("src/db.rs", target), ("src/app.rs", caller)], false);

        let view = index.capture_context_bundle_view("src/db.rs", "process", None, None);

        let super::ContextBundleView::Found(found) = view else {
            panic!("expected found context bundle view");
        };

        assert!(found.body.contains("fn process"));
        assert_eq!(found.kind_label, "fn");
        assert_eq!(found.callers.total_count, 1);
        assert_eq!(found.callers.entries[0].file_path, "src/app.rs");
        assert_eq!(found.callers.entries[0].line_number, 2);
        assert!(
            found.callers.entries[0]
                .enclosing
                .as_deref()
                .unwrap_or("")
                .contains("run")
        );
        assert_eq!(found.callees.total_count, 1);
        assert_eq!(found.callees.entries[0].display_name, "helper");
        assert_eq!(found.type_usages.total_count, 1);
    }

    #[test]
    fn test_capture_context_bundle_view_requires_line_for_ambiguous_selector() {
        let content = "fn connect() { first(); }\nfn connect() { second(); }\n";
        let first_body = "fn connect() { first(); }";
        let second_body = "fn connect() { second(); }";
        let second_start = content.find(second_body).unwrap() as u32;
        let target = make_file_with_refs_and_content(
            "src/db.rs",
            LanguageId::Rust,
            content,
            vec![],
            vec![
                make_symbol_with_kind_line_and_bytes(
                    "connect",
                    SymbolKind::Function,
                    1,
                    (0, first_body.len() as u32),
                ),
                make_symbol_with_kind_line_and_bytes(
                    "connect",
                    SymbolKind::Function,
                    2,
                    (second_start, second_start + second_body.len() as u32),
                ),
            ],
        );
        let index = make_index(vec![("src/db.rs", target)], false);

        let view = index.capture_context_bundle_view("src/db.rs", "connect", Some("fn"), None);

        match view {
            ContextBundleView::AmbiguousSymbol {
                path,
                name,
                candidate_lines,
            } => {
                assert_eq!(path, "src/db.rs");
                assert_eq!(name, "connect");
                assert_eq!(candidate_lines, vec![1, 2]);
            }
            _ => panic!("expected ambiguous selector"),
        }
    }

    #[test]
    fn test_capture_context_bundle_view_uses_symbol_line_and_exact_callers() {
        let content = "fn connect() { first(); }\nfn connect() { second(); }\n";
        let first_body = "fn connect() { first(); }";
        let second_body = "fn connect() { second(); }";
        let second_start = content.find(second_body).unwrap() as u32;
        let target = make_file_with_refs_and_content(
            "src/db.rs",
            LanguageId::Rust,
            content,
            vec![],
            vec![
                make_symbol_with_kind_line_and_bytes(
                    "connect",
                    SymbolKind::Function,
                    1,
                    (0, first_body.len() as u32),
                ),
                make_symbol_with_kind_line_and_bytes(
                    "connect",
                    SymbolKind::Function,
                    2,
                    (second_start, second_start + second_body.len() as u32),
                ),
            ],
        );
        let dependent = make_file_with_refs_and_content(
            "src/service.rs",
            LanguageId::Rust,
            "use crate::db::connect;\nfn run() { connect(); }\n",
            vec![
                make_ref("db", Some("crate::db"), ReferenceKind::Import, Some(0), 0),
                make_ref(
                    "connect",
                    Some("crate::db::connect"),
                    ReferenceKind::Call,
                    Some(0),
                    100,
                ),
            ],
            vec![make_symbol("run")],
        );
        let unrelated = make_file_with_refs_and_content(
            "src/other.rs",
            LanguageId::Rust,
            "fn run() { connect(); }\n",
            vec![make_ref("connect", None, ReferenceKind::Call, Some(0), 0)],
            vec![make_symbol("run")],
        );
        let index = make_index(
            vec![
                ("src/db.rs", target),
                ("src/service.rs", dependent),
                ("src/other.rs", unrelated),
            ],
            false,
        );

        let view = index.capture_context_bundle_view("src/db.rs", "connect", Some("fn"), Some(3));

        let ContextBundleView::Found(found) = view else {
            panic!("expected found view");
        };

        assert!(found.body.contains("second();"), "got: {}", found.body);
        assert!(!found.body.contains("first();"), "got: {}", found.body);
        assert_eq!(found.callers.total_count, 1);
        assert_eq!(found.callers.entries.len(), 1);
        assert_eq!(found.callers.entries[0].file_path, "src/service.rs");
    }

    #[test]
    fn test_sf002_ts_same_name_member_call_not_self_caller_or_callee() {
        // SF-002: a TS method whose body delegates to a same-named method on
        // another object (`this.testingService.startExploration()`) must NOT be
        // reported as its own caller or its own callee. The cross-object call is
        // surfaced in the unresolved-same-name-member-call section instead.
        let line0 = "class TestingService { startExploration() {} }";
        let line1 = "class TestingController { startExploration() { return this.testingService.startExploration(); } }";
        let content = format!("{line0}\n{line1}\n");

        let service_method_byte = content.find("startExploration() {}").unwrap() as u32;
        let controller_method_byte = content.find("startExploration() { return").unwrap() as u32;
        // The delegated member call: the `startExploration` that follows a `.`.
        let member_call_byte = content.find("testingService.startExploration()").unwrap() as u32
            + "testingService.".len() as u32;
        // Sanity: the byte immediately before the member call must be a `.`.
        assert_eq!(content.as_bytes()[member_call_byte as usize - 1], b'.');

        let target = make_file_with_refs_and_content(
            "src/testing.ts",
            LanguageId::TypeScript,
            &content,
            vec![make_call_ref_lines(
                "startExploration",
                member_call_byte,
                1,
                // Enclosed by the controller method (symbol index 1).
                Some(1),
            )],
            vec![
                // Index 0: service method on line 0.
                make_symbol_with_kind_line_and_bytes(
                    "startExploration",
                    SymbolKind::Method,
                    0,
                    (service_method_byte, service_method_byte + 20),
                ),
                // Index 1: controller method on line 1 (the target).
                make_symbol_with_kind_line_and_bytes(
                    "startExploration",
                    SymbolKind::Method,
                    1,
                    (
                        controller_method_byte,
                        controller_method_byte
                            + "startExploration() { return this.testingService.startExploration(); }"
                                .len() as u32,
                    ),
                ),
            ],
        );
        let index = make_index(vec![("src/testing.ts", target)], false);

        let view = index.capture_context_bundle_view(
            "src/testing.ts",
            "startExploration",
            Some("fn"),
            Some(2),
        );

        let ContextBundleView::Found(found) = view else {
            panic!("expected found view");
        };

        // (1) The controller method is NOT its own caller.
        assert_eq!(
            found.callers.total_count, 0,
            "self member-call must not be counted as a caller; got {:?}",
            found.callers.entries
        );
        // (2) The controller method is NOT its own callee.
        assert!(
            found
                .callees
                .entries
                .iter()
                .all(|e| e.display_name != "startExploration"),
            "self member-call must not be rendered as a callee; got {:?}",
            found.callees.entries
        );
        // (3) The cross-object same-name call is surfaced separately.
        assert_eq!(
            found.unresolved_same_name_member_calls.len(),
            1,
            "expected the unresolved member call to be surfaced; got {:?}",
            found.unresolved_same_name_member_calls
        );
        assert_eq!(
            found.unresolved_same_name_member_calls[0].display_name,
            "startExploration"
        );
    }

    #[test]
    fn test_sf002_csharp_same_name_member_call_not_self_caller_or_callee() {
        // C# parallel: `this.testingService.StartExploration()` from inside
        // `Controller.StartExploration` must not be self-caller/self-callee.
        let line0 = "class TestingService { public void StartExploration() {} }";
        let line1 = "class TestingController { public void StartExploration() { this.testingService.StartExploration(); } }";
        let content = format!("{line0}\n{line1}\n");

        let service_method_byte = content.find("StartExploration() {}").unwrap() as u32;
        let controller_method_byte = content.find("StartExploration() { this").unwrap() as u32;
        let member_call_byte = content.find("testingService.StartExploration()").unwrap() as u32
            + "testingService.".len() as u32;
        assert_eq!(content.as_bytes()[member_call_byte as usize - 1], b'.');

        let target = make_file_with_refs_and_content(
            "src/Testing.cs",
            LanguageId::CSharp,
            &content,
            vec![make_call_ref_lines(
                "StartExploration",
                member_call_byte,
                1,
                Some(1),
            )],
            vec![
                make_symbol_with_kind_line_and_bytes(
                    "StartExploration",
                    SymbolKind::Method,
                    0,
                    (service_method_byte, service_method_byte + 20),
                ),
                make_symbol_with_kind_line_and_bytes(
                    "StartExploration",
                    SymbolKind::Method,
                    1,
                    (
                        controller_method_byte,
                        controller_method_byte
                            + "StartExploration() { this.testingService.StartExploration(); }".len()
                                as u32,
                    ),
                ),
            ],
        );
        let index = make_index(vec![("src/Testing.cs", target)], false);

        let view = index.capture_context_bundle_view(
            "src/Testing.cs",
            "StartExploration",
            Some("fn"),
            Some(2),
        );

        let ContextBundleView::Found(found) = view else {
            panic!("expected found view");
        };

        assert_eq!(found.callers.total_count, 0);
        assert!(
            found
                .callees
                .entries
                .iter()
                .all(|e| e.display_name != "StartExploration")
        );
        assert_eq!(found.unresolved_same_name_member_calls.len(), 1);
    }

    #[test]
    fn test_sf002_bare_top_level_call_still_counted_as_caller() {
        // Guard against over-broadening: a true bare `foo()` call (no preceding
        // `.`) from a SIBLING symbol must still be counted as a caller, and a bare
        // intra-body recursive `foo()` must NOT be suppressed by the receiver guard.
        let line0 = "fn target() { target(); }";
        let line1 = "fn sibling() { target(); }";
        let content = format!("{line0}\n{line1}\n");

        let target_byte = content.find("fn target").unwrap() as u32;
        let sibling_byte = content.find("fn sibling").unwrap() as u32;
        // The recursive call inside target's body: the `target` after `{ `.
        let recursive_call_byte = content.find("{ target()").unwrap() as u32 + "{ ".len() as u32;
        // The sibling's call to target.
        let sibling_call_byte = content.find("fn sibling() { target()").unwrap() as u32
            + "fn sibling() { ".len() as u32;
        // Neither call is a receiver method call (no preceding `.`).
        assert_ne!(content.as_bytes()[recursive_call_byte as usize - 1], b'.');
        assert_ne!(content.as_bytes()[sibling_call_byte as usize - 1], b'.');

        let target = make_file_with_refs_and_content(
            "src/recur.rs",
            LanguageId::Rust,
            &content,
            vec![
                // Recursive bare call inside target (enclosing = target, index 0).
                make_call_ref_lines("target", recursive_call_byte, 0, Some(0)),
                // Bare call from sibling (enclosing = sibling, index 1).
                make_call_ref_lines("target", sibling_call_byte, 1, Some(1)),
            ],
            vec![
                make_symbol_with_kind_line_and_bytes(
                    "target",
                    SymbolKind::Function,
                    0,
                    (
                        target_byte,
                        target_byte + "fn target() { target(); }".len() as u32,
                    ),
                ),
                make_symbol_with_kind_line_and_bytes(
                    "sibling",
                    SymbolKind::Function,
                    1,
                    (
                        sibling_byte,
                        sibling_byte + "fn sibling() { target(); }".len() as u32,
                    ),
                ),
            ],
        );
        let index = make_index(vec![("src/recur.rs", target)], false);

        let view = index.capture_context_bundle_view("src/recur.rs", "target", Some("fn"), Some(1));

        let ContextBundleView::Found(found) = view else {
            panic!("expected found view");
        };

        // Both bare calls (recursion + sibling) remain exact callers; the receiver
        // guard suppresses neither because neither is preceded by a `.`.
        assert_eq!(
            found.callers.total_count, 2,
            "bare calls must still be counted as callers; got {:?}",
            found.callers.entries
        );
        assert!(
            found.unresolved_same_name_member_calls.is_empty(),
            "bare calls must not be surfaced as unresolved member calls"
        );
    }

    #[test]
    fn test_capture_context_bundle_view_exact_type_usages_exclude_unrelated_same_name_hits() {
        let target = make_file_with_refs_and_content(
            "src/db.rs",
            LanguageId::Rust,
            "pub struct Client;\npub struct Client;\n",
            vec![],
            vec![
                make_symbol_with_kind_line_and_bytes("Client", SymbolKind::Struct, 1, (0, 18)),
                make_symbol_with_kind_line_and_bytes("Client", SymbolKind::Struct, 2, (19, 37)),
            ],
        );
        let dependent = make_file_with_refs_and_content(
            "src/service.rs",
            LanguageId::Rust,
            "use crate::db::Client;\nstruct Holder { client: Client }\n",
            vec![
                make_ref("db", Some("crate::db"), ReferenceKind::Import, Some(0), 0),
                make_ref(
                    "Client",
                    Some("crate::db::Client"),
                    ReferenceKind::TypeUsage,
                    Some(0),
                    100,
                ),
            ],
            vec![make_symbol_with_kind_and_line(
                "Holder",
                SymbolKind::Struct,
                2,
            )],
        );
        let unrelated = make_file_with_refs_and_content(
            "src/other.rs",
            LanguageId::Rust,
            "struct Holder { client: Client }\n",
            vec![make_ref(
                "Client",
                None,
                ReferenceKind::TypeUsage,
                Some(0),
                0,
            )],
            vec![make_symbol_with_kind_and_line(
                "Holder",
                SymbolKind::Struct,
                1,
            )],
        );
        let index = make_index(
            vec![
                ("src/db.rs", target),
                ("src/service.rs", dependent),
                ("src/other.rs", unrelated),
            ],
            false,
        );

        let view =
            index.capture_context_bundle_view("src/db.rs", "Client", Some("struct"), Some(2));

        let ContextBundleView::Found(found) = view else {
            panic!("expected found view");
        };

        assert_eq!(found.type_usages.total_count, 1);
        assert_eq!(found.type_usages.entries.len(), 1);
        assert_eq!(found.type_usages.entries[0].file_path, "src/service.rs");
    }

    #[test]
    fn test_capture_context_bundle_view_collects_impl_block_suggestions_for_zero_caller_struct() {
        let content = "\
struct MyActor;

impl MyActor {
    fn new() -> Self { Self }
}

impl Actor for MyActor {
    fn handle(&self) {}
}
";
        let struct_start = content.find("struct MyActor;").unwrap() as u32;
        let inherent_impl = "impl MyActor {\n    fn new() -> Self { Self }\n}";
        let trait_impl = "impl Actor for MyActor {\n    fn handle(&self) {}\n}";
        let inherent_start = content.find(inherent_impl).unwrap() as u32;
        let trait_start = content.find(trait_impl).unwrap() as u32;
        let target = make_file_with_refs_and_content(
            "src/actors.rs",
            LanguageId::Rust,
            content,
            vec![],
            vec![
                make_symbol_with_kind_line_and_bytes(
                    "MyActor",
                    SymbolKind::Struct,
                    0,
                    (struct_start, struct_start + "struct MyActor;".len() as u32),
                ),
                make_symbol_with_kind_line_and_bytes(
                    "impl MyActor",
                    SymbolKind::Impl,
                    2,
                    (inherent_start, inherent_start + inherent_impl.len() as u32),
                ),
                make_symbol_with_kind_line_and_bytes(
                    "impl Actor for MyActor",
                    SymbolKind::Impl,
                    6,
                    (trait_start, trait_start + trait_impl.len() as u32),
                ),
            ],
        );
        let index = make_index(vec![("src/actors.rs", target)], false);

        let view =
            index.capture_context_bundle_view("src/actors.rs", "MyActor", Some("struct"), Some(1));

        let ContextBundleView::Found(found) = view else {
            panic!("expected found view");
        };

        assert_eq!(found.callers.total_count, 0);
        assert_eq!(found.implementation_suggestions.len(), 2);
        assert_eq!(
            found.implementation_suggestions[0].display_name,
            "impl MyActor"
        );
        assert_eq!(found.implementation_suggestions[0].line_number, 3);
        assert_eq!(
            found.implementation_suggestions[1].display_name,
            "impl Actor for MyActor"
        );
        assert_eq!(found.implementation_suggestions[1].line_number, 7);
    }

    #[test]
    fn test_find_files_by_basename_returns_sorted_paths() {
        let f1 = make_indexed_file("src/lib.rs", vec![], ParseStatus::Parsed);
        let f2 = make_indexed_file("tests/lib.rs", vec![], ParseStatus::Parsed);
        let f3 = make_indexed_file("src/main.rs", vec![], ParseStatus::Parsed);
        let index = make_index(
            vec![
                ("tests/lib.rs", f2),
                ("src/main.rs", f3),
                ("src/lib.rs", f1),
            ],
            false,
        );

        assert_eq!(
            index.find_files_by_basename("LIB.RS"),
            vec!["src/lib.rs", "tests/lib.rs"]
        );
    }

    #[test]
    fn test_find_files_by_dir_component_returns_sorted_paths() {
        let f1 = make_indexed_file("src/live_index/mod.rs", vec![], ParseStatus::Parsed);
        let f2 = make_indexed_file("src/live_index/store.rs", vec![], ParseStatus::Parsed);
        let f3 = make_indexed_file("tests/store.rs", vec![], ParseStatus::Parsed);
        let index = make_index(
            vec![
                ("src/live_index/store.rs", f2),
                ("tests/store.rs", f3),
                ("src/live_index/mod.rs", f1),
            ],
            false,
        );

        assert_eq!(
            index.find_files_by_dir_component("live_index"),
            vec!["src/live_index/mod.rs", "src/live_index/store.rs"]
        );
        assert_eq!(
            index.find_files_by_dir_component("SRC"),
            vec!["src/live_index/mod.rs", "src/live_index/store.rs"]
        );
    }

    #[test]
    fn test_file_count_correct() {
        let f1 = make_indexed_file("a.rs", vec![], ParseStatus::Parsed);
        let f2 = make_indexed_file("b.rs", vec![], ParseStatus::Parsed);
        let f3 = make_indexed_file("c.rs", vec![], ParseStatus::Parsed);
        let index = make_index(vec![("a.rs", f1), ("b.rs", f2), ("c.rs", f3)], false);
        assert_eq!(index.file_count(), 3);
    }

    #[test]
    fn test_symbol_count_across_all_files() {
        let f1 = make_indexed_file(
            "a.rs",
            vec![make_symbol("x"), make_symbol("y")],
            ParseStatus::Parsed,
        );
        let f2 = make_indexed_file("b.rs", vec![make_symbol("z")], ParseStatus::Parsed);
        let index = make_index(vec![("a.rs", f1), ("b.rs", f2)], false);
        assert_eq!(index.symbol_count(), 3);
    }

    #[test]
    fn test_health_stats_correct_breakdown() {
        let f1 = make_indexed_file("a.rs", vec![make_symbol("x")], ParseStatus::Parsed);
        let f2 = make_indexed_file(
            "b.rs",
            vec![make_symbol("y")],
            ParseStatus::PartialParse {
                warning: "syntax err".to_string(),
            },
        );
        let f3 = make_indexed_file(
            "c.rs",
            vec![],
            ParseStatus::Failed {
                error: "failed".to_string(),
            },
        );
        let index = make_index(vec![("a.rs", f1), ("b.rs", f2), ("c.rs", f3)], false);

        let stats = index.health_stats();
        assert_eq!(stats.file_count, 3);
        assert_eq!(stats.symbol_count, 2);
        assert_eq!(stats.parsed_count, 1);
        assert_eq!(stats.partial_parse_count, 1);
        assert_eq!(stats.failed_count, 1);
        assert_eq!(stats.partial_parse_files, vec!["b.rs".to_string()]);
    }

    #[test]
    fn test_health_stats_categorizes_expected_vendor_scss_parser_partials() {
        let vendor_c = make_indexed_file_with_language(
            "vendor/tree-sitter-scss/src/parser.c",
            LanguageId::C,
            vec![],
            ParseStatus::PartialParse {
                warning: "tree-sitter reported syntax errors".to_string(),
            },
        );
        let vendor_h = make_indexed_file_with_language(
            "vendor/tree-sitter-scss/src/tree_sitter/parser.h",
            LanguageId::C,
            vec![],
            ParseStatus::PartialParse {
                warning: "tree-sitter reported syntax errors".to_string(),
            },
        );
        let repo_rust = make_indexed_file(
            "src/broken.rs",
            vec![],
            ParseStatus::PartialParse {
                warning: "tree-sitter reported syntax errors".to_string(),
            },
        );
        let index = make_index(
            vec![
                ("vendor/tree-sitter-scss/src/parser.c", vendor_c),
                ("vendor/tree-sitter-scss/src/tree_sitter/parser.h", vendor_h),
                ("src/broken.rs", repo_rust),
            ],
            false,
        );

        let stats = index.health_stats();

        assert_eq!(stats.partial_parse_count, 3);
        assert_eq!(stats.unexpected_partial_parse_count, 1);
        assert_eq!(stats.expected_vendor_partial_parse_count, 2);
        assert_eq!(
            stats.unexpected_partial_parse_files,
            vec!["src/broken.rs".to_string()]
        );
        assert_eq!(
            stats.expected_vendor_partial_parse_files,
            vec![
                "vendor/tree-sitter-scss/src/parser.c".to_string(),
                "vendor/tree-sitter-scss/src/tree_sitter/parser.h".to_string(),
            ]
        );
    }

    #[test]
    fn test_health_stats_categorizes_angular_template_partial_as_framework() {
        // POSITIVE control, real parser end-to-end: a clean Angular template whose
        // ONLY parse defect is the `>` relational operator inside `@if (...)`.
        // tree-sitter-html 0.23.2 reports an error, but neutralize-and-reparse
        // proves the operator was the sole cause, so it is bucketed as a framework
        // partial and never counted as an unexpected repo-owned partial. The `@if`
        // symbol is still extracted best-effort.
        let content = "<div>\n  @if (items.length > 0) {\n    <span></span>\n  }\n</div>";
        let app_html = make_real_html_indexed_file("src/app/app.html", content);

        // Sanity: the real parser must have produced a partial parse that still
        // carries the text-scanned `@if` symbol (both halves of the SF-004 root
        // cause), otherwise the test would be vacuous.
        assert!(
            matches!(app_html.parse_status, ParseStatus::PartialParse { .. }),
            "real parser must report a partial parse for the Angular template"
        );
        assert!(
            app_html
                .symbols
                .iter()
                .any(|s| s.name == "@if" && s.kind == SymbolKind::Module),
            "the @if control-flow symbol must survive the partial parse"
        );

        let index = make_index(vec![("src/app/app.html", app_html)], false);

        let stats = index.health_stats();

        assert_eq!(stats.partial_parse_count, 1);
        assert_eq!(stats.expected_framework_partial_parse_count, 1);
        assert_eq!(stats.unexpected_partial_parse_count, 0);
        assert_eq!(
            stats.expected_framework_partial_parse_files,
            vec!["src/app/app.html".to_string()]
        );
        assert!(stats.unexpected_partial_parse_files.is_empty());
    }

    /// Build an `IndexedFile` for an HTML `path`/`content` by running the REAL
    /// parser pipeline (`process_file` -> `IndexedFile::from_parse_result`), the
    /// same path the live index uses. No faked diagnostic, no hand-built symbols:
    /// the classifier under test sees exactly what production sees.
    fn make_real_html_indexed_file(path: &str, content: &str) -> IndexedFile {
        let bytes = content.as_bytes().to_vec();
        let result = crate::parsing::process_file(path, &bytes, LanguageId::Html);
        IndexedFile::from_parse_result(result, bytes)
    }

    #[test]
    fn test_health_stats_angular_if_plus_unclosed_div_stays_unexpected() {
        // NEGATIVE control C1, real parser end-to-end: a valid `@if (x > 0)` PLUS a
        // genuine structural defect (an unclosed `<div`) elsewhere in the file.
        // Neutralizing the `@if` relational operator does NOT clean the unclosed
        // tag, so the whole-file re-parse stays dirty and the file is NOT excused.
        // This is the masked-defect hole the old single-diagnostic-line logic
        // allowed; it must now stay an unexpected partial.
        let content = "<div>\n  @if (items.length > 0) {\n  }\n  <div\n  <span></span\n</div>";
        let broken = make_real_html_indexed_file("src/app/broken_c1.html", content);
        assert!(
            broken
                .symbols
                .iter()
                .any(|s| s.name == "@if" && s.kind == SymbolKind::Module),
            "the @if symbol must be present so the cheap pre-gate fires"
        );
        let index = make_index(vec![("src/app/broken_c1.html", broken)], false);

        let stats = index.health_stats();

        assert_eq!(stats.expected_framework_partial_parse_count, 0);
        assert_eq!(stats.unexpected_partial_parse_count, 1);
        assert_eq!(
            stats.unexpected_partial_parse_files,
            vec!["src/app/broken_c1.html".to_string()]
        );
        assert!(stats.expected_framework_partial_parse_files.is_empty());
    }

    #[test]
    fn test_health_stats_angular_if_plus_stray_end_tag_stays_unexpected() {
        // NEGATIVE control C2, real parser end-to-end: a valid `@if (x > 0)` PLUS a
        // stray trailing `</div>` (an erroneous_end_tag — a real defect that is
        // neither an ERROR nor a MISSING node, so the old no-diagnostic fallback
        // would have excused it). Empirically the diagnostic for THIS arrangement
        // pins to the `@if` opener line, which the old line-correlation logic would
        // also have falsely excused. Neutralizing the `@if` operator leaves the
        // stray end tag, so the re-parse stays dirty and the file is NOT excused.
        let content = "<div>\n  @if (x > 0) {\n  }\n</div>\n</div>";
        let broken = make_real_html_indexed_file("src/app/broken_c2.html", content);
        assert!(
            broken
                .symbols
                .iter()
                .any(|s| s.name == "@if" && s.kind == SymbolKind::Module),
            "the @if symbol must be present so the cheap pre-gate fires"
        );
        let index = make_index(vec![("src/app/broken_c2.html", broken)], false);

        let stats = index.health_stats();

        assert_eq!(stats.expected_framework_partial_parse_count, 0);
        assert_eq!(stats.unexpected_partial_parse_count, 1);
        assert_eq!(
            stats.unexpected_partial_parse_files,
            vec!["src/app/broken_c2.html".to_string()]
        );
        assert!(stats.expected_framework_partial_parse_files.is_empty());
    }

    #[test]
    fn test_health_stats_broken_html_without_angular_stays_unexpected() {
        // NEGATIVE control, real parser end-to-end: broken HTML (unclosed `<a`)
        // with NO Angular construct at all. The cheap symbol-name pre-gate fails
        // (no `@if`/`@for`/... symbol), so the classifier never excuses it. Stays
        // an unexpected partial.
        let content = "<div>\n  <a href=\n</div>";
        let broken = make_real_html_indexed_file("src/app/plain_broken.html", content);
        assert!(
            matches!(broken.parse_status, ParseStatus::PartialParse { .. }),
            "plain broken HTML must be a partial parse for this test to be meaningful"
        );
        assert!(
            !broken.symbols.iter().any(|s| s.kind == SymbolKind::Module
                && ["@if", "@for", "@switch", "@defer"].contains(&s.name.as_str())),
            "there must be no Angular control-flow symbol in this fixture"
        );
        let index = make_index(vec![("src/app/plain_broken.html", broken)], false);

        let stats = index.health_stats();

        assert_eq!(stats.expected_framework_partial_parse_count, 0);
        assert_eq!(stats.unexpected_partial_parse_count, 1);
        assert_eq!(
            stats.unexpected_partial_parse_files,
            vec!["src/app/plain_broken.html".to_string()]
        );
    }

    #[test]
    fn test_health_stats_angular_nested_paren_openers_are_framework_partial() {
        // POSITIVE control, real parser end-to-end, mirroring the real-world
        // testpilot `app.html` shape that the OLD `[^()]*`-bodied opener regex
        // could never neutralize: the control expressions contain NESTED parens
        // (`applications()`), so the single relational `>` was never reached and
        // the file wrongly landed as an unexpected partial. The balanced-paren
        // forward scan handles these, proving the relational operators are the
        // sole cause, so the file is bucketed as a framework partial.
        let content = "<div>\n\
@if (applications().length > 0) {\n\
  <ul>\n\
    @for (a of applications(); track a.id) {\n\
      <li>{{ a.name }}</li>\n\
    }\n\
  </ul>\n\
}\n\
</div>";
        let app_html = make_real_html_indexed_file("src/app/app.html", content);

        // Sanity: real parser produced a partial parse that still carries the
        // text-scanned control-flow symbols (both halves of the SF-004 root
        // cause), otherwise the assertion below would be vacuous.
        assert!(
            matches!(app_html.parse_status, ParseStatus::PartialParse { .. }),
            "real parser must report a partial parse for the nested-paren Angular template"
        );
        assert!(
            app_html
                .symbols
                .iter()
                .any(|s| s.name == "@if" && s.kind == SymbolKind::Module),
            "the @if control-flow symbol must survive the partial parse"
        );

        let index = make_index(vec![("src/app/app.html", app_html)], false);
        let stats = index.health_stats();

        assert_eq!(stats.partial_parse_count, 1);
        assert_eq!(
            stats.expected_framework_partial_parse_count, 1,
            "nested-paren Angular openers must be excused as a framework partial"
        );
        assert_eq!(stats.unexpected_partial_parse_count, 0);
        assert_eq!(
            stats.expected_framework_partial_parse_files,
            vec!["src/app/app.html".to_string()]
        );
        assert!(stats.unexpected_partial_parse_files.is_empty());
    }

    #[test]
    fn test_health_stats_nested_paren_opener_plus_broken_html_stays_unexpected() {
        // NEGATIVE control, real parser end-to-end: a nested-paren `@if
        // (applications().length > 0)` PLUS a genuine structural defect (an
        // unclosed `<div` with attribute garbage) elsewhere. Neutralizing only the
        // opener's relational operators leaves the broken tag, so the whole-file
        // re-parse stays dirty and the file is NOT excused. Proves the balanced
        // scan still validates the WHOLE file, never masking an unrelated defect.
        let content = "<div>\n\
@if (applications().length > 0) {\n\
  <span></span>\n\
}\n\
<div class=\n\
<section></section\n\
</div>";
        let broken = make_real_html_indexed_file("src/app/broken_nested.html", content);
        assert!(
            broken
                .symbols
                .iter()
                .any(|s| s.name == "@if" && s.kind == SymbolKind::Module),
            "the @if symbol must be present so the cheap pre-gate fires"
        );
        let index = make_index(vec![("src/app/broken_nested.html", broken)], false);
        let stats = index.health_stats();

        assert_eq!(
            stats.expected_framework_partial_parse_count, 0,
            "broken HTML alongside a nested-paren opener must NOT be excused"
        );
        assert_eq!(stats.unexpected_partial_parse_count, 1);
        assert_eq!(
            stats.unexpected_partial_parse_files,
            vec!["src/app/broken_nested.html".to_string()]
        );
        assert!(stats.expected_framework_partial_parse_files.is_empty());
    }

    #[test]
    fn test_health_stats_unterminated_opener_paren_stays_unexpected() {
        // NEGATIVE control for the EOF-skip branch of the balanced-paren scan: an
        // `@if (` whose control expression is never closed (the file ends before
        // the matching `)`). An unterminated control expression is itself a
        // genuine defect; the scan must skip that opener (neutralize nothing in
        // it), so the re-parse stays dirty and the file is NOT excused.
        let content = "<div>\n@if (applications().length > 0 {\n  <span></span>\n";
        let broken = make_real_html_indexed_file("src/app/unterminated.html", content);
        assert!(
            broken
                .symbols
                .iter()
                .any(|s| s.name == "@if" && s.kind == SymbolKind::Module),
            "the @if symbol must be present so the cheap pre-gate fires"
        );
        let index = make_index(vec![("src/app/unterminated.html", broken)], false);
        let stats = index.health_stats();

        assert_eq!(
            stats.expected_framework_partial_parse_count, 0,
            "an unterminated `@if (` must NOT be excused"
        );
        assert_eq!(stats.unexpected_partial_parse_count, 1);
        assert!(stats.expected_framework_partial_parse_files.is_empty());
    }

    /// Policy changed by the stress-sweep honesty fix (SF-STRESS-009): a
    /// partial under a vendor/ root is bucketed `expected_vendor` via the
    /// generic heuristic classifier (previously only symforge's own
    /// `vendor/tree-sitter-scss/src/` was excused, so every other repo's
    /// vendored partials screamed "unexpected repo-owned" — corpus-proven
    /// noise on 20/20 stress repos). Real repo-owned source partials staying
    /// UNEXPECTED is pinned separately in health_view tests.
    #[test]
    fn test_health_stats_buckets_generic_vendor_partials_as_expected_vendor() {
        let vendor_c = make_indexed_file_with_language(
            "vendor/other-parser/src/parser.c",
            LanguageId::C,
            vec![],
            ParseStatus::PartialParse {
                warning: "tree-sitter reported syntax errors".to_string(),
            },
        );
        let index = make_index(vec![("vendor/other-parser/src/parser.c", vendor_c)], false);

        let stats = index.health_stats();

        assert_eq!(stats.partial_parse_count, 1);
        assert_eq!(
            stats.expected_vendor_partial_parse_count, 1,
            "vendor/ partial must land in the heuristic expected_vendor bucket"
        );
        assert_eq!(
            stats.unexpected_partial_parse_count, 0,
            "vendor/ partial must not be reported as repo-owned unexpected"
        );
        assert_eq!(
            stats.expected_vendor_partial_parse_files,
            vec!["vendor/other-parser/src/parser.c".to_string()]
        );
        assert!(stats.unexpected_partial_parse_files.is_empty());
    }

    #[test]
    fn test_is_ready_true_when_not_tripped() {
        let index = make_index(vec![], false);
        assert!(index.is_ready());
    }

    #[test]
    fn test_is_ready_false_when_tripped() {
        // Build a tripped circuit breaker by direct manipulation
        let cb = CircuitBreakerState::new(0.20);
        for _ in 0..7 {
            cb.record_success();
        }
        for i in 0..3 {
            cb.record_failure(&format!("f{i}.rs"), "err");
        }
        cb.should_abort(); // This will trip it

        let index = LiveIndex {
            files: HashMap::new(),
            loaded_at: Instant::now(),
            loaded_at_system: std::time::SystemTime::now(),
            load_duration: Duration::from_millis(10),
            cb_state: cb,
            is_empty: false,
            load_source: crate::live_index::store::IndexLoadSource::FreshLoad,
            snapshot_verify_state: crate::live_index::store::SnapshotVerifyState::NotNeeded,
            reverse_index: std::collections::HashMap::new(),
            callable_values: Default::default(),
            files_by_basename: std::collections::HashMap::new(),
            files_by_dir_component: std::collections::HashMap::new(),
            trigram_index: crate::live_index::trigram::TrigramIndex::new(),
            gitignore: None,
            manifest_entries: Vec::new(),
            coupling_store: None,
            local_empty_reason: Arc::new(parking_lot::RwLock::new(None)),
            indexed_root: None,
            restore_unproven_paths: Vec::new(),
        };
        assert!(!index.is_ready());
    }

    #[test]
    fn test_index_state_ready() {
        let index = make_index(vec![], false);
        assert_eq!(index.index_state(), IndexState::Ready);
    }

    #[test]
    fn test_index_state_circuit_breaker_tripped_with_summary() {
        let cb = CircuitBreakerState::new(0.20);
        for _ in 0..7 {
            cb.record_success();
        }
        for i in 0..3 {
            cb.record_failure(&format!("f{i}.rs"), "err");
        }
        cb.should_abort();

        let index = LiveIndex {
            files: HashMap::new(),
            loaded_at: Instant::now(),
            loaded_at_system: std::time::SystemTime::now(),
            load_duration: Duration::from_millis(10),
            cb_state: cb,
            is_empty: false,
            load_source: crate::live_index::store::IndexLoadSource::FreshLoad,
            snapshot_verify_state: crate::live_index::store::SnapshotVerifyState::NotNeeded,
            reverse_index: std::collections::HashMap::new(),
            callable_values: Default::default(),
            files_by_basename: std::collections::HashMap::new(),
            files_by_dir_component: std::collections::HashMap::new(),
            trigram_index: crate::live_index::trigram::TrigramIndex::new(),
            gitignore: None,
            manifest_entries: Vec::new(),
            coupling_store: None,
            local_empty_reason: Arc::new(parking_lot::RwLock::new(None)),
            indexed_root: None,
            restore_unproven_paths: Vec::new(),
        };

        match index.index_state() {
            IndexState::CircuitBreakerTripped { summary } => {
                assert!(!summary.is_empty(), "summary should not be empty");
            }
            other => panic!("expected CircuitBreakerTripped, got {:?}", other),
        }
    }

    // --- Extended HealthStats with watcher fields ---

    #[test]
    fn test_health_stats_default_watcher_fields() {
        let index = make_index(vec![], false);
        let stats = index.health_stats();
        assert_eq!(
            stats.watcher_state,
            WatcherState::Off,
            "default watcher state should be Off"
        );
        assert_eq!(
            stats.events_processed, 0,
            "default events_processed should be 0"
        );
        assert!(
            stats.last_event_at.is_none(),
            "default last_event_at should be None"
        );
        assert_eq!(
            stats.debounce_window_ms, 200,
            "default debounce_window_ms should be 200"
        );
    }

    #[test]
    fn test_health_stats_with_watcher_active() {
        let index = make_index(vec![], false);
        let now = SystemTime::now();
        let watcher = WatcherInfo {
            state: WatcherState::Active,
            events_processed: 42,
            last_event_at: Some(now),
            debounce_window_ms: 500,
            overflow_count: 3,
            last_overflow_at: Some(now),
            stale_files_found: 9,
            last_reconcile_at: Some(now),
            last_degraded_publication: None,
        };
        let stats = index.health_stats_with_watcher(&watcher);
        assert_eq!(stats.watcher_state, WatcherState::Active);
        assert_eq!(stats.events_processed, 42);
        assert_eq!(stats.last_event_at, Some(now));
        assert_eq!(stats.debounce_window_ms, 500);
        assert_eq!(stats.overflow_count, 3);
        assert_eq!(stats.last_overflow_at, Some(now));
        assert_eq!(stats.stale_files_found, 9);
        assert_eq!(stats.last_reconcile_at, Some(now));
    }

    // -----------------------------------------------------------------------
    // Cross-reference query tests (Task 1, Plan 04-02)
    // -----------------------------------------------------------------------

    // --- find_references_for_name: basic ---

    #[test]
    fn test_find_references_for_name_returns_all_matching() {
        // "foo" referenced in two files — both should be returned.
        let refs_a = vec![make_ref("foo", None, ReferenceKind::Call, None, 0)];
        let refs_b = vec![make_ref("foo", None, ReferenceKind::Call, None, 0)];
        let f_a = make_file_with_refs("a.rs", refs_a, HashMap::new());
        let f_b = make_file_with_refs("b.rs", refs_b, HashMap::new());
        let index = make_index(vec![("a.rs", f_a), ("b.rs", f_b)], false);

        let results = index.find_references_for_name("foo", None, false);
        assert_eq!(results.len(), 2, "both files should match");
    }

    /// D13 recall fixture (the decision doc's required runnable check).
    ///
    /// For a type `T`, lay down the five reference shapes that
    /// `find_references("T")` must return, exactly as xref extraction keys them:
    ///   1. definition          -> name "T"               (keyed under "T")
    ///   2. `let a: T`           -> name "T" TypeUsage     (keyed under "T")
    ///   3. `fn f(p: T)`         -> name "T" TypeUsage     (keyed under "T")
    ///   4. `T { .. }` literal   -> name "T" TypeUsage     (keyed under "T")
    ///   5. `T::new()` ctor      -> name "new", qn "T::new" (keyed under "new")
    ///
    /// Pre-fix, site 5 was INVISIBLE to a simple `find_references("T")` because it
    /// is keyed under the leaf "new". The head-match branch closes it. Sites 1-4
    /// already resolve via the unscoped `(type_identifier)` capture (verified in
    /// xref.rs `test_rust_qualified_call_retains_head_and_struct_literal_keyed_under_head`),
    /// so this fixture is non-vacuous: drop the head-match branch and it returns 4,
    /// not 5.
    #[test]
    fn test_d13_find_references_recall_all_five_usage_sites() {
        let refs = vec![
            // 1. definition site (TypeUsage keyed under the head by extraction)
            make_ref("MinimalFilter", None, ReferenceKind::TypeUsage, None, 0),
            // 2. `let a: MinimalFilter`
            make_ref("MinimalFilter", None, ReferenceKind::TypeUsage, None, 20),
            // 3. `fn f(p: MinimalFilter)`
            make_ref("MinimalFilter", None, ReferenceKind::TypeUsage, None, 40),
            // 4. `MinimalFilter { .. }` struct literal (already head-keyed)
            make_ref("MinimalFilter", None, ReferenceKind::TypeUsage, None, 60),
            // 5. `MinimalFilter::new()` — keyed under the leaf "new", head in qn.
            make_ref(
                "new",
                Some("MinimalFilter::new"),
                ReferenceKind::Call,
                None,
                80,
            ),
        ];
        let f = make_file_with_refs("a.rs", refs, HashMap::new());
        let index = make_index(vec![("a.rs", f)], false);

        let results = index.find_references_for_name("MinimalFilter", None, false);
        assert_eq!(
            results.len(),
            5,
            "find_references(MinimalFilter) must return all 5 usage sites incl. the ::new() ctor; got: {:?}",
            results
                .iter()
                .map(|(_, r)| (&r.name, &r.qualified_name))
                .collect::<Vec<_>>()
        );
        // The constructor site (keyed under "new") must be among them.
        assert!(
            results
                .iter()
                .any(|(_, r)| r.qualified_name.as_deref() == Some("MinimalFilter::new")),
            "the MinimalFilter::new() construction site must be recalled"
        );
    }

    /// Head-match must NOT over-capture: searching for a module head like `mem`
    /// (from `mem::swap()`) returns the qualified call, but searching for the
    /// type `T` must not pull in an unrelated `Other::foo()`.
    #[test]
    fn test_d13_head_match_no_false_positive_across_types() {
        let refs = vec![
            make_ref("foo", Some("Other::foo"), ReferenceKind::Call, None, 0),
            make_ref(
                "new",
                Some("MinimalFilter::new"),
                ReferenceKind::Call,
                None,
                20,
            ),
        ];
        let f = make_file_with_refs("a.rs", refs, HashMap::new());
        let index = make_index(vec![("a.rs", f)], false);

        let results = index.find_references_for_name("MinimalFilter", None, false);
        assert_eq!(
            results.len(),
            1,
            "only MinimalFilter::new should match head, got: {:?}",
            results
                .iter()
                .map(|(_, r)| &r.qualified_name)
                .collect::<Vec<_>>()
        );
        assert_eq!(
            results[0].1.qualified_name.as_deref(),
            Some("MinimalFilter::new")
        );
    }

    /// Path-qualified construction recall: `a::b::Widget::new()` is keyed under
    /// the leaf "new" with qn "a::b::Widget::new". The immediate qualifier is
    /// "Widget", so `find_references("Widget")` must return it.
    ///
    /// Non-vacuity: the pre-fix first-segment head was "a" (qn.split.next),
    /// which != "Widget", so this returned 0. The immediate-qualifier head is
    /// the second-to-last non-empty segment ("Widget"), so it now returns 1.
    #[test]
    fn test_d13_path_qualified_construction_recall() {
        let refs = vec![make_ref(
            "new",
            Some("a::b::Widget::new"),
            ReferenceKind::Call,
            None,
            0,
        )];
        let f = make_file_with_refs("a.rs", refs, HashMap::new());
        let index = make_index(vec![("a.rs", f)], false);

        let results = index.find_references_for_name("Widget", None, false);
        assert_eq!(
            results.len(),
            1,
            "path-qualified a::b::Widget::new() must be recalled by find_references(Widget); got: {:?}",
            results
                .iter()
                .map(|(_, r)| &r.qualified_name)
                .collect::<Vec<_>>()
        );
        assert_eq!(
            results[0].1.qualified_name.as_deref(),
            Some("a::b::Widget::new")
        );
    }

    /// Precision lock: intermediate path segments ("a", "b") must NOT head-match
    /// `a::b::Widget::new()`. Only the immediate qualifier "Widget" does. The
    /// pre-fix first-segment head WOULD have matched "a" (a false positive that
    /// labels a module path component as the call receiver).
    #[test]
    fn test_d13_path_qualified_no_false_positive_from_intermediate_segments() {
        let refs = vec![make_ref(
            "new",
            Some("a::b::Widget::new"),
            ReferenceKind::Call,
            None,
            0,
        )];
        let f = make_file_with_refs("a.rs", refs, HashMap::new());
        let index = make_index(vec![("a.rs", f)], false);

        for seg in ["a", "b"] {
            let results = index.find_references_for_name(seg, None, false);
            assert!(
                results
                    .iter()
                    .all(|(_, r)| r.qualified_name.as_deref() != Some("a::b::Widget::new")),
                "intermediate segment {seg:?} must not head-match a::b::Widget::new(); got: {:?}",
                results
                    .iter()
                    .map(|(_, r)| &r.qualified_name)
                    .collect::<Vec<_>>()
            );
        }
    }

    /// Head-match must NOT pull in `Implements` refs. `impl Trait for MyStruct`
    /// produces an Implements ref `name="Trait", qualified_name="MyStruct"` whose
    /// byte_range points at the TRAIT token, not the implementor head. Matching it
    /// for `find_references("MyStruct")` would add a same-line entry pointing at the
    /// wrong token. The implementor is already discoverable as its own TypeUsage.
    #[test]
    fn test_d13_head_match_skips_implements() {
        let refs = vec![
            // The impl line's `MyStruct` token, captured as a TypeUsage under the head.
            make_ref("MyStruct", None, ReferenceKind::TypeUsage, None, 0),
            // The Implements ref: name=trait, qn=bare implementor, range at trait token.
            make_ref(
                "Trait",
                Some("MyStruct"),
                ReferenceKind::Implements,
                None,
                20,
            ),
        ];
        let f = make_file_with_refs("a.rs", refs, HashMap::new());
        let index = make_index(vec![("a.rs", f)], false);

        let results = index.find_references_for_name("MyStruct", None, false);
        assert!(
            results
                .iter()
                .all(|(_, r)| r.kind != ReferenceKind::Implements),
            "head-match must not surface the Implements ref (wrong-token entry); got: {:?}",
            results
                .iter()
                .map(|(_, r)| (&r.name, &r.qualified_name, r.kind))
                .collect::<Vec<_>>()
        );
        assert_eq!(
            results.len(),
            1,
            "only the TypeUsage occurrence of MyStruct should be returned"
        );
    }

    #[test]
    fn test_find_references_for_name_kind_filter_call_only() {
        // Two references to "foo" in same file: one Call, one Import. Kind filter returns only Call.
        let refs = vec![
            make_ref("foo", None, ReferenceKind::Call, None, 0),
            make_ref("foo", None, ReferenceKind::Import, None, 100),
        ];
        let f = make_file_with_refs("a.rs", refs, HashMap::new());
        let index = make_index(vec![("a.rs", f)], false);

        let results = index.find_references_for_name("foo", Some(ReferenceKind::Call), false);
        assert_eq!(results.len(), 1, "only Call reference should be returned");
        assert_eq!(results[0].1.kind, ReferenceKind::Call);
    }

    #[test]
    fn test_find_references_for_name_kind_filter_excludes_import() {
        let refs = vec![make_ref("foo", None, ReferenceKind::Import, None, 0)];
        let f = make_file_with_refs("a.rs", refs, HashMap::new());
        let index = make_index(vec![("a.rs", f)], false);

        let results = index.find_references_for_name("foo", Some(ReferenceKind::Call), false);
        assert!(
            results.is_empty(),
            "Import reference should be excluded when filtering for Call"
        );
    }

    // --- Built-in filter (XREF-04 / XREF-06) ---

    #[test]
    fn test_find_references_builtin_string_filtered() {
        // "string" is a JS/TS built-in — should be filtered.
        let refs = vec![make_ref("string", None, ReferenceKind::TypeUsage, None, 0)];
        let f = make_file_with_refs_and_content(
            "a.ts",
            LanguageId::TypeScript,
            "type Alias = string;",
            refs,
            vec![],
        );
        let index = make_index(vec![("a.ts", f)], false);

        let results = index.find_references_for_name("string", None, false);
        assert!(
            results.is_empty(),
            "built-in 'string' should be filtered by default"
        );
    }

    #[test]
    fn test_find_references_builtin_i32_filtered() {
        let refs = vec![make_ref("i32", None, ReferenceKind::TypeUsage, None, 0)];
        let f = make_file_with_refs("a.rs", refs, HashMap::new());
        let index = make_index(vec![("a.rs", f)], false);

        let results = index.find_references_for_name("i32", None, false);
        assert!(results.is_empty(), "Rust built-in 'i32' should be filtered");
    }

    #[test]
    fn test_find_references_cross_language_builtin_does_not_filter_rust_symbol() {
        let rust_file = make_file_with_refs_and_content(
            "src/model.rs",
            LanguageId::Rust,
            "struct Object;",
            vec![make_ref("Object", None, ReferenceKind::TypeUsage, None, 0)],
            vec![],
        );
        let python_file = make_file_with_refs_and_content(
            "src/model.py",
            LanguageId::Python,
            "value: object",
            vec![make_ref("object", None, ReferenceKind::TypeUsage, None, 0)],
            vec![],
        );
        let index = make_index(
            vec![("src/model.rs", rust_file), ("src/model.py", python_file)],
            false,
        );

        let results = index.find_references_for_name("Object", None, false);
        assert_eq!(
            results.len(),
            1,
            "built-ins from other languages must not hide valid Rust symbols"
        );
        assert_eq!(results[0].0, "src/model.rs");
    }

    #[test]
    fn test_find_references_mystruct_not_filtered() {
        let refs = vec![make_ref(
            "MyStruct",
            None,
            ReferenceKind::TypeUsage,
            None,
            0,
        )];
        let f = make_file_with_refs("a.rs", refs, HashMap::new());
        let index = make_index(vec![("a.rs", f)], false);

        let results = index.find_references_for_name("MyStruct", None, false);
        assert_eq!(
            results.len(),
            1,
            "user-defined type 'MyStruct' should NOT be filtered"
        );
    }

    #[test]
    fn test_find_references_builtin_include_filtered_bypasses() {
        // include_filtered=true should return even built-in matches.
        let refs = vec![make_ref("i32", None, ReferenceKind::TypeUsage, None, 0)];
        let f = make_file_with_refs("a.rs", refs, HashMap::new());
        let index = make_index(vec![("a.rs", f)], false);

        let results = index.find_references_for_name("i32", None, true);
        assert_eq!(
            results.len(),
            1,
            "include_filtered=true should bypass the filter"
        );
    }

    // --- Generic filter ---

    #[test]
    fn test_find_references_single_letter_t_filtered() {
        let refs = vec![make_ref("T", None, ReferenceKind::TypeUsage, None, 0)];
        let f = make_file_with_refs("a.rs", refs, HashMap::new());
        let index = make_index(vec![("a.rs", f)], false);

        let results = index.find_references_for_name("T", None, false);
        assert!(
            results.is_empty(),
            "single-letter generic 'T' should be filtered"
        );
    }

    #[test]
    fn test_find_references_single_letter_k_filtered() {
        let refs = vec![make_ref("K", None, ReferenceKind::TypeUsage, None, 0)];
        let f = make_file_with_refs("a.rs", refs, HashMap::new());
        let index = make_index(vec![("a.rs", f)], false);

        let results = index.find_references_for_name("K", None, false);
        assert!(
            results.is_empty(),
            "single-letter generic 'K' should be filtered"
        );
    }

    #[test]
    fn test_find_references_multi_letter_key_not_filtered() {
        let refs = vec![make_ref("Key", None, ReferenceKind::TypeUsage, None, 0)];
        let f = make_file_with_refs("a.rs", refs, HashMap::new());
        let index = make_index(vec![("a.rs", f)], false);

        let results = index.find_references_for_name("Key", None, false);
        assert_eq!(
            results.len(),
            1,
            "multi-letter name 'Key' should NOT be filtered"
        );
    }

    // --- Alias resolution (XREF-05) ---

    #[test]
    fn test_find_references_alias_resolution_hashmap_via_map() {
        // File b.rs has a reference to "Map" with alias_map["Map"] = "HashMap".
        // Searching for "HashMap" should also return the "Map" reference.
        let mut alias_map = HashMap::new();
        alias_map.insert("Map".to_string(), "HashMap".to_string());

        let refs_b = vec![make_ref("Map", None, ReferenceKind::Call, None, 0)];
        let f_a = make_file_with_refs("a.rs", vec![], HashMap::new()); // no refs
        let f_b = make_file_with_refs("b.rs", refs_b, alias_map);
        let index = make_index(vec![("a.rs", f_a), ("b.rs", f_b)], false);

        let results = index.find_references_for_name("HashMap", None, false);
        // Should find the "Map" reference from b.rs via alias resolution
        assert!(
            !results.is_empty(),
            "alias resolution should find 'Map' when searching 'HashMap'"
        );
        assert_eq!(results[0].1.name, "Map");
    }

    // --- Qualified name matching ---

    #[test]
    fn test_find_references_qualified_name_vec_new() {
        let refs = vec![make_ref(
            "new",
            Some("Vec::new"),
            ReferenceKind::Call,
            None,
            0,
        )];
        let f = make_file_with_refs("a.rs", refs, HashMap::new());
        let index = make_index(vec![("a.rs", f)], false);

        // Qualified search: "Vec::new" matches against qualified_name field.
        let results = index.find_references_for_name("Vec::new", None, false);
        assert_eq!(
            results.len(),
            1,
            "qualified 'Vec::new' should match via qualified_name field"
        );
    }

    #[test]
    fn test_find_references_qualified_does_not_match_unqualified() {
        // "new" (simple) should not match when searching for qualified "Vec::new".
        let refs = vec![make_ref("new", None, ReferenceKind::Call, None, 0)]; // no qualified_name
        let f = make_file_with_refs("a.rs", refs, HashMap::new());
        let index = make_index(vec![("a.rs", f)], false);

        let results = index.find_references_for_name("Vec::new", None, false);
        assert!(
            results.is_empty(),
            "qualified search should not match reference without qualified_name"
        );
    }

    // --- Result fields ---

    #[test]
    fn test_find_references_result_includes_correct_file_path_and_record() {
        let refs = vec![make_ref("load", None, ReferenceKind::Call, None, 0)];
        let f = make_file_with_refs("src/loader.rs", refs, HashMap::new());
        let index = make_index(vec![("src/loader.rs", f)], false);

        let results = index.find_references_for_name("load", None, false);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].0, "src/loader.rs", "file_path should match");
        assert_eq!(results[0].1.name, "load");
    }

    #[test]
    fn test_capture_find_references_view_for_symbol_scopes_to_dependent_files() {
        let target = make_file_with_refs_and_content(
            "src/db.rs",
            LanguageId::Rust,
            "pub fn connect() {}\n",
            vec![],
            vec![make_symbol_with_kind_and_line(
                "connect",
                SymbolKind::Function,
                1,
            )],
        );
        let dependent = make_file_with_refs_and_content(
            "src/service.rs",
            LanguageId::Rust,
            "use crate::db::connect;\nfn run() { connect(); }\n",
            vec![
                make_ref("db", Some("crate::db"), ReferenceKind::Import, None, 0),
                make_ref(
                    "connect",
                    Some("crate::db::connect"),
                    ReferenceKind::Call,
                    None,
                    100,
                ),
            ],
            vec![make_symbol("run")],
        );
        let unrelated = make_file_with_refs_and_content(
            "src/other.rs",
            LanguageId::Rust,
            "fn run() { connect(); }\n",
            vec![make_ref("connect", None, ReferenceKind::Call, None, 0)],
            vec![make_symbol("run")],
        );
        let index = make_index(
            vec![
                ("src/db.rs", target),
                ("src/service.rs", dependent),
                ("src/other.rs", unrelated),
            ],
            false,
        );

        let view = index
            .capture_find_references_view_for_symbol(
                "src/db.rs",
                "connect",
                Some("fn"),
                Some(2),
                Some("call"),
                200,
            )
            .expect("exact selector should resolve");

        assert_eq!(view.total_refs, 1);
        assert_eq!(view.files.len(), 1);
        assert_eq!(view.files[0].file_path, "src/service.rs");
    }

    #[test]
    fn test_capture_find_references_view_for_symbol_requires_line_for_ambiguous_selector() {
        let target = make_file_with_refs_and_content(
            "src/db.rs",
            LanguageId::Rust,
            "fn connect() {}\nfn connect() {}\n",
            vec![],
            vec![
                make_symbol_with_kind_and_line("connect", SymbolKind::Function, 1),
                make_symbol_with_kind_and_line("connect", SymbolKind::Function, 10),
            ],
        );
        let index = make_index(vec![("src/db.rs", target)], false);

        let error = index
            .capture_find_references_view_for_symbol(
                "src/db.rs",
                "connect",
                Some("fn"),
                None,
                Some("call"),
                200,
            )
            .expect_err("selector without line should be ambiguous");

        assert!(error.contains("Ambiguous symbol selector"), "got: {error}");
        assert!(error.contains("1"), "got: {error}");
        assert!(error.contains("10"), "got: {error}");
    }

    #[test]
    fn js_exported_names_match_per_name_export_check() {
        use std::collections::HashSet;
        let content = "export class Foo2 {}\nexport {Bar}\nexport { Baz, Qux }\nexport default Main\nexport const answer = 1;\nexport interface Shape {}\nexport type Alias = Shape;\nexport function run() {}\nexport function runner() {}\nconst hidden = 2;\nexport \u{e9}t\u{e9}\nexport enum Mode {}\nexport Tail";
        let mut bytes = content.as_bytes().to_vec();
        bytes.extend_from_slice(b"\nexport \xff\xfe broken\nexport last_");
        let names: HashSet<&str> = [
            "Foo",
            "Foo2",
            "Bar",
            "Baz",
            "Qux",
            "Main",
            "answer",
            "Shape",
            "Alias",
            "run",
            "runner",
            "hidden",
            "\u{e9}t",
            "\u{e9}t\u{e9}",
            "Mode",
            "enum",
            "Tail",
            "last",
            "last_",
            "\u{fffd}",
            "class Foo2",
            "default",
            "x y",
        ]
        .into_iter()
        .collect();
        for language in [LanguageId::TypeScript, LanguageId::JavaScript] {
            let mut file =
                make_file_with_refs_and_content("web/a.ts", language, "", vec![], vec![]);
            file.content = bytes.clone();
            let batch = LiveIndex::exported_symbol_names(&file, &names);
            let per_name: HashSet<String> = names
                .iter()
                .filter(|name| LiveIndex::has_pub_symbol(&file, name))
                .map(|name| name.to_string())
                .collect();
            assert_eq!(batch, per_name);
            assert!(batch.contains("Foo2") && !batch.contains("Foo") && batch.contains("Tail"));
        }
    }

    // --- find_dependents_for_file ---

    fn make_parsed_rust_file(path: &str, source: &str) -> IndexedFile {
        let (symbols, has_error, _, references, alias_map) =
            crate::parsing::parse_source(source, &LanguageId::Rust, false).unwrap();
        assert!(!has_error, "{path}");
        let mut file =
            make_file_with_refs_and_content(path, LanguageId::Rust, source, references, symbols);
        file.alias_map = alias_map;
        file
    }

    #[test]
    fn test_unproven_rust_uses_are_those_neither_tied_nor_refuted() {
        let target = "pub struct H;\nimpl H { pub fn offers(&self) -> bool { true } }\npub fn free() {}\npub fn make() {}\n";
        let link = "use crate::h::make;\nfn a() -> bool { make().offers() }\n";
        let library = "use std::mem::free;\nfn s() { free(); std::fs::free(); }\n";
        let user = "fn a(w: &W) -> bool { w.inner().offers() }\nfn b() { O::offers(&O); }\nfn c() { prelude::free(); }\nfn d(w: &W) { w.free(); O::free(); }\n";
        let own = "fn free() {}\nfn e() { free(); }\n";
        let index = make_index(
            vec![
                ("src/h.rs", make_parsed_rust_file("src/h.rs", target)),
                ("src/user.rs", make_parsed_rust_file("src/user.rs", user)),
                ("src/own.rs", make_parsed_rust_file("src/own.rs", own)),
                ("src/link.rs", make_parsed_rust_file("src/link.rs", link)),
                (
                    "src/library.rs",
                    make_parsed_rust_file("src/library.rs", library),
                ),
            ],
            false,
        );
        for (name, site) in [("offers", ("src/link.rs", 1)), ("free", ("src/user.rs", 2))] {
            let mut exact = index
                .find_exact_references_for_symbol("src/h.rs", name, None, None, None)
                .unwrap();
            let unproven =
                index.split_unproven_uses("src/h.rs", name, None, None, None, &mut exact);
            let uses: Vec<_> = unproven
                .uses
                .iter()
                .map(|(path, reference)| (*path, reference.line_range.0))
                .collect();
            assert_eq!(uses, [site], "{name}");
            assert_eq!(unproven.unlinked.len(), usize::from(name == "offers"));
        }
    }

    #[test]
    fn test_rust_uses_that_resolve_to_another_module_are_ruled_out() {
        let sources = [
            ("src/a.rs", "pub fn run() {}\n"),
            ("src/own.rs", "fn f() { self::run(); }\n"),
            ("src/bare.rs", "fn f() { run(); }\n"),
            ("src/b.rs", "pub fn run() {}\n"),
            ("src/other.rs", "use crate::b;\nfn f() { b::run(); }\n"),
            ("src/named.rs", "use crate::b::run;\nfn f() { run(); }\n"),
            ("src/hub.rs", "pub use crate::a::run;\n"),
            (
                "src/scoped.rs",
                "use crate::hub::*;\nfn main() { run(); }\nmod tests {\n    use crate::b::run;\n    fn t() { run(); }\n}\n",
            ),
            (
                "src/shadow.rs",
                "use crate::hub::*;\nfn main() { run(); }\nmod tests { fn run() {} }\n",
            ),
            (
                "src/outer.rs",
                "fn run() {}\nmod tests {\n    use super::*;\n    fn t() { run(); }\n}\n",
            ),
            ("src/glob.rs", "use crate::hub::*;\nfn f() { run(); }\n"),
            ("src/up/mod.rs", "use crate::hub::run;\n"),
            ("src/up/down.rs", "use super::*;\nfn f() { run(); }\n"),
            (
                "src/through.rs",
                "use crate::hub;\nfn f() { hub::run(); }\n",
            ),
        ];
        let files = sources
            .iter()
            .map(|(path, source)| (*path, make_parsed_rust_file(path, source)))
            .collect();
        let index = make_index(files, false);
        let mut exact = index
            .find_exact_references_for_symbol("src/a.rs", "run", None, None, None)
            .unwrap();
        let unproven = index.split_unproven_uses("src/a.rs", "run", None, None, None, &mut exact);
        let paths: Vec<&str> = unproven.uses.iter().map(|(path, _)| *path).collect();
        assert_eq!(
            paths,
            [
                "src/glob.rs",
                "src/scoped.rs",
                "src/shadow.rs",
                "src/through.rs",
                "src/up/down.rs"
            ]
        );
    }

    #[test]
    fn test_trait_and_type_parameter_qualifiers_are_unproven() {
        let sources = [
            ("src/shape.rs", "pub trait Shape { fn area(&self) {} }\n"),
            (
                "src/sq.rs",
                "pub struct Sq;\nimpl Shape for Sq { fn area(&self) {} }\nimpl Sq { fn own() {} }\n",
            ),
            (
                "src/uses.rs",
                "fn f<T: Shape>() { T::area(); T::own(); }\nfn g(sq: Sq) { Shape::area(&sq); }\nfn h() { Other::area(); }\n",
            ),
        ];
        let files = sources
            .iter()
            .map(|(path, source)| (*path, make_parsed_rust_file(path, source)))
            .collect();
        let index = make_index(files, false);
        for (path, name, expected) in [
            ("src/shape.rs", "area", vec![0, 1]),
            ("src/sq.rs", "area", vec![0, 1]),
            ("src/sq.rs", "own", vec![]),
        ] {
            let mut exact = index
                .find_exact_references_for_symbol(path, name, None, None, None)
                .unwrap();
            let unproven = index.split_unproven_uses(path, name, None, None, None, &mut exact);
            let lines: Vec<u32> = unproven
                .uses
                .iter()
                .map(|(_, reference)| reference.line_range.0)
                .collect();
            assert_eq!(lines, expected, "{path} {name}");
        }
    }

    #[test]
    fn test_untied_rust_uses_in_the_own_file_are_counted() {
        let source = "struct H { next: Box<H> }\nimpl H {\n    fn offers(&self) -> bool {\n        self.next.offers()\n    }\n}\n";
        let parsed = crate::parsing::process_file("src/h.rs", source.as_bytes(), LanguageId::Rust);
        let file = IndexedFile::from_parse_result(parsed, source.as_bytes().to_vec());
        let index = make_index(vec![("src/h.rs", file)], false);
        let mut exact = index
            .find_exact_references_for_symbol("src/h.rs", "offers", None, None, None)
            .unwrap();
        let unproven =
            index.split_unproven_uses("src/h.rs", "offers", None, None, None, &mut exact);
        assert_eq!(exact.len() + unproven.uses.len(), 1);
    }

    #[test]
    fn test_rust_library_paths_follow_the_imports_of_the_file() {
        for (source, path, library) in [
            (
                "use crate::core;\nfn f() { core::run(); }\n",
                "core::run",
                false,
            ),
            ("mod core;\nfn f() { core::run(); }\n", "core::run", false),
            ("fn f() { core::run(); }\n", "core::run", true),
            (
                "use std::mem;\nfn f() { mem::take(); }\n",
                "mem::take",
                true,
            ),
            (
                "use crate::core;\nfn f() { ::core::run(); }\n",
                "::core::run",
                true,
            ),
        ] {
            let file = make_parsed_rust_file("src/a.rs", source);
            let call = file
                .references
                .iter()
                .find(|reference| reference.kind == ReferenceKind::Call)
                .unwrap();
            assert_eq!(call.qualified_name.as_deref(), Some(path), "{source}");
            let possible =
                super::is_possible_rust_use(&file, call, &call.name, None, None, &HashMap::new());
            assert_eq!(possible, !library, "{source}");
        }
    }

    #[test]
    fn test_kotlin_receiver_calls_are_unproven_unless_on_this() {
        let source = "class Conn {\n    fun close() {}\n    fun a() { this.close() }\n    fun b() { close() }\n    fun c(s: Stream) { s.close() }\n    fun d(s: Stream) { s?.close() }\n}\n";
        let parsed = crate::parsing::process_file("Conn.kt", source.as_bytes(), LanguageId::Kotlin);
        let file = IndexedFile::from_parse_result(parsed, source.as_bytes().to_vec());
        let index = make_index(vec![("Conn.kt", file)], false);
        let mut exact = index
            .find_exact_references_for_symbol("Conn.kt", "close", None, None, None)
            .unwrap();
        let unproven = index.split_unproven_uses("Conn.kt", "close", None, None, None, &mut exact);
        let lines = |refs: &[(&str, &ReferenceRecord)]| -> Vec<u32> {
            refs.iter().map(|(_, r)| r.line_range.0).collect()
        };
        assert_eq!(lines(&exact), [2, 3]);
        assert_eq!(lines(&unproven.uses), [4, 5]);
    }

    #[test]
    fn test_exact_refs_find_inline_module_calls_and_function_values() {
        let source = r#"
pub mod inner {
    pub fn target_fn(x: u32) -> bool { x > 1 }
}
pub fn target_top(x: u32) -> bool { x > 2 }
pub fn a() -> bool { inner::target_fn(3) }
pub fn b() { assert!(inner::target_fn(5)); }
pub fn c() -> String { format!("{}", inner::target_fn(7)) }
pub fn g(v: Option<u32>) -> bool { v.is_some_and(target_top) }
pub fn h(v: Option<u32>) { assert!(v.is_some_and(target_top)); }
pub fn local(target_top: u32) -> Option<u32> { Some(target_top) }
"#;
        for path in ["src/lib.rs", "tests/it.rs"] {
            let file = make_parsed_rust_file(path, source);
            let index = make_index(vec![(path, file)], false);
            let file = index.get_file(path).unwrap();
            for (name, expected) in [("target_fn", vec![5, 6, 7]), ("target_top", vec![8, 9])] {
                let symbol = file.symbols.iter().find(|s| s.name == name).unwrap();
                let lines: Vec<u32> = index
                    .collect_exact_symbol_references(path, file, symbol, None)
                    .iter()
                    .map(|(_, reference)| reference.line_range.0)
                    .collect();
                assert_eq!(lines, expected, "{path} {name}");
            }
        }
    }

    #[test]
    fn test_find_dependents_rust_root_module_identity() {
        let vendor_modules = [
            "vendor/rmcp/src/service.rs",
            "vendor/rmcp/src/service/mod.rs",
        ];
        for (root, modules) in [
            ("vendor/rmcp/src/lib.rs", vendor_modules),
            ("vendor/rmcp/src/main.rs", vendor_modules),
            (
                "src/bin/tool/main.rs",
                ["src/bin/tool/service.rs", "src/bin/tool/service/mod.rs"],
            ),
        ] {
            for module in modules {
                for visibility in ["pub ", ""] {
                    let fixture = "tests/fixtures/rust/service.rs";
                    let root_source = format!(
                        "#[cfg(any(feature = \"client\", feature = \"server\"))]\npub mod service;\n{visibility}use service::Svc;\n"
                    );
                    let index = make_index(
                        vec![
                            (root, make_parsed_rust_file(root, &root_source)),
                            (module, make_parsed_rust_file(module, "pub struct Svc;")),
                            (
                                fixture,
                                make_parsed_rust_file(fixture, "pub struct OrderSnapshot;"),
                            ),
                            (
                                "src/lib.rs",
                                make_parsed_rust_file(
                                    "src/lib.rs",
                                    "pub mod watcher; pub mod consumer;",
                                ),
                            ),
                            (
                                "src/watcher.rs",
                                make_parsed_rust_file("src/watcher.rs", "pub struct WatcherInfo;"),
                            ),
                            (
                                "src/consumer.rs",
                                make_parsed_rust_file(
                                    "src/consumer.rs",
                                    "use crate::watcher::WatcherInfo; fn peek(_: WatcherInfo) {}",
                                ),
                            ),
                        ],
                        false,
                    );
                    assert!(
                        index.find_dependents_for_file(fixture).is_empty(),
                        "{root} {module} {visibility}"
                    );
                    assert!(
                        index
                            .find_dependents_for_file(module)
                            .iter()
                            .any(|(path, _)| *path == root),
                        "{root} {module} {visibility}"
                    );
                    let batch = index.find_dependents_for_files(&[module, fixture]);
                    assert!(batch[0].iter().any(|(path, _)| *path == root));
                    assert!(batch[1].is_empty());
                }
            }
        }
    }

    #[test]
    fn test_find_dependents_rust_root_module_rejects_flat_directory_conflict() {
        let root = "vendor/rmcp/src/lib.rs";
        let flat = "vendor/rmcp/src/service.rs";
        let nested = "vendor/rmcp/src/service/mod.rs";
        let source = "pub mod service; use service::Svc;";
        let index = make_index(
            vec![
                (root, make_parsed_rust_file(root, source)),
                (flat, make_parsed_rust_file(flat, "pub struct Svc;")),
                (nested, make_parsed_rust_file(nested, "pub struct Svc;")),
            ],
            false,
        );
        assert!(
            index
                .find_dependents_for_file(flat)
                .iter()
                .all(|(path, _)| *path != root)
        );
        assert!(
            index
                .find_dependents_for_file(nested)
                .iter()
                .all(|(path, _)| *path != root)
        );
        let batch = index.find_dependents_for_files(&[flat, nested]);
        assert!(batch[0].iter().all(|(path, _)| *path != root));
        assert!(batch[1].iter().all(|(path, _)| *path != root));
    }

    #[test]
    fn test_find_dependents_rust_root_module_preserves_uncertain_bindings() {
        let fixture = "tests/fixtures/rust/service.rs";
        let path_attributes =
            include_str!("../../tests/fixtures/rust/root-module-path-attributes.txt").lines();
        assert_eq!(path_attributes.clone().count(), 3);
        for declaration in path_attributes.chain(["mod service { pub struct OrderSnapshot; }", ""])
        {
            let source = format!(
                "{declaration}\nuse service::OrderSnapshot; fn read(_: OrderSnapshot) {{}}"
            );
            let index = make_index(
                vec![
                    ("src/lib.rs", make_parsed_rust_file("src/lib.rs", &source)),
                    (
                        "src/service.rs",
                        make_parsed_rust_file("src/service.rs", "pub struct Other;"),
                    ),
                    (
                        fixture,
                        make_parsed_rust_file(fixture, "pub struct OrderSnapshot;"),
                    ),
                ],
                false,
            );
            assert!(
                index
                    .find_dependents_for_file(fixture)
                    .iter()
                    .any(|(path, _)| *path == "src/lib.rs"),
                "{declaration}"
            );
        }
    }

    #[test]
    fn test_find_dependents_rust_root_module_preserves_exported_names() {
        let fixture = "tests/fixtures/rust/service.rs";
        for target_source in [
            "pub struct Svc;",
            "pub struct Other;\npub use other::Svc;",
            "",
        ] {
            let index = make_index(
                vec![
                    (
                        "vendor/rmcp/src/lib.rs",
                        make_parsed_rust_file(
                            "vendor/rmcp/src/lib.rs",
                            "pub mod service; pub use service::Svc;",
                        ),
                    ),
                    (
                        "vendor/rmcp/src/service.rs",
                        make_parsed_rust_file("vendor/rmcp/src/service.rs", "pub struct Svc;"),
                    ),
                    (fixture, make_parsed_rust_file(fixture, target_source)),
                ],
                false,
            );
            assert!(
                index
                    .find_dependents_for_file(fixture)
                    .iter()
                    .any(|(path, _)| *path == "vendor/rmcp/src/lib.rs"),
                "{target_source}"
            );
        }
    }

    #[test]
    fn test_find_dependents_for_file_returns_importer() {
        // b.rs imports "db" — should be a dependent of src/db.rs.
        let import_ref = make_ref("db", None, ReferenceKind::Import, None, 0);
        let f_b = make_file_with_refs("src/b.rs", vec![import_ref], HashMap::new());
        let f_db = make_file_with_refs("src/db.rs", vec![], HashMap::new());
        let index = make_index(vec![("src/b.rs", f_b), ("src/db.rs", f_db)], false);

        let deps = index.find_dependents_for_file("src/db.rs");
        assert_eq!(
            deps.len(),
            1,
            "b.rs imports 'db' so it is a dependent of db.rs"
        );
        assert_eq!(deps[0].0, "src/b.rs");
    }

    #[test]
    fn test_find_dependents_no_importers_returns_empty() {
        let f = make_file_with_refs("src/db.rs", vec![], HashMap::new());
        let index = make_index(vec![("src/db.rs", f)], false);

        let deps = index.find_dependents_for_file("src/db.rs");
        assert!(deps.is_empty(), "no importers means empty dependents list");
    }

    #[test]
    fn test_find_dependents_excludes_self() {
        // A file that imports its own stem should not appear as its own dependent.
        let self_import = make_ref("db", None, ReferenceKind::Import, None, 0);
        let f_db = make_file_with_refs("src/db.rs", vec![self_import], HashMap::new());
        let index = make_index(vec![("src/db.rs", f_db)], false);

        let deps = index.find_dependents_for_file("src/db.rs");
        assert!(deps.is_empty(), "a file should not be its own dependent");
    }

    #[test]
    fn test_find_dependents_qualified_import_crate_db() {
        // b.rs has import "crate::db" — should match src/db.rs.
        let import_ref = make_ref("crate::db", None, ReferenceKind::Import, None, 0);
        let f_b = make_file_with_refs("src/b.rs", vec![import_ref], HashMap::new());
        let f_db = make_file_with_refs("src/db.rs", vec![], HashMap::new());
        let index = make_index(vec![("src/b.rs", f_b), ("src/db.rs", f_db)], false);

        let deps = index.find_dependents_for_file("src/db.rs");
        assert_eq!(
            deps.len(),
            1,
            "qualified 'crate::db' should match src/db.rs"
        );
    }

    #[test]
    fn test_find_dependents_workspace_crate_qualified_import() {
        // Workspace layout: crates/core/src/types.rs defines types,
        // crates/api/src/handler.rs imports "crate::types".
        // The module path for "crates/core/src/types.rs" should resolve to
        // "crate::types", matching the import in handler.rs.
        let import_ref = make_ref("crate::types", None, ReferenceKind::Import, None, 0);
        let type_usage = make_ref("MyType", None, ReferenceKind::TypeUsage, None, 5);
        let f_handler = make_file_with_refs(
            "crates/api/src/handler.rs",
            vec![import_ref, type_usage],
            HashMap::new(),
        );
        let my_type_sym = SymbolRecord {
            name: "MyType".to_string(),
            kind: SymbolKind::Struct,
            depth: 0,
            sort_order: 0,
            byte_range: (0, 30),
            line_range: (0, 1),
            doc_byte_range: None,
            item_byte_range: None,
        };
        let mut f_types = make_file_with_refs("crates/core/src/types.rs", vec![], HashMap::new());
        f_types.symbols.push(my_type_sym);
        let index = make_index(
            vec![
                ("crates/api/src/handler.rs", f_handler),
                ("crates/core/src/types.rs", f_types),
            ],
            false,
        );

        let deps = index.find_dependents_for_file("crates/core/src/types.rs");
        assert!(
            !deps.is_empty(),
            "workspace crate types.rs should have dependents, got: {:?}",
            deps.iter().map(|(p, _)| p).collect::<Vec<_>>()
        );
    }

    // --- find_dependents: module path resolution ---

    #[test]
    fn test_find_dependents_lib_rs_via_module_path() {
        // main.rs imports "crate::error" — lib.rs is the crate root, so it's a dependent.
        let import_ref = make_ref("crate::error", None, ReferenceKind::Import, None, 0);
        let f_main = make_file_with_refs("src/main.rs", vec![import_ref], HashMap::new());
        let f_lib = make_file_with_refs("src/lib.rs", vec![], HashMap::new());
        let index = make_index(vec![("src/main.rs", f_main), ("src/lib.rs", f_lib)], false);

        let deps = index.find_dependents_for_file("src/lib.rs");
        assert_eq!(
            deps.len(),
            1,
            "crate::error starts with 'crate' module path of lib.rs"
        );
        assert_eq!(deps[0].0, "src/main.rs");
    }

    #[test]
    fn test_find_dependents_mod_rs_via_module_path() {
        // store.rs imports "crate::live_index" — mod.rs defines that module.
        let import_ref = make_ref(
            "crate::live_index::store",
            None,
            ReferenceKind::Import,
            None,
            0,
        );
        let f_store = make_file_with_refs("src/store.rs", vec![import_ref], HashMap::new());
        let f_mod = make_file_with_refs("src/live_index/mod.rs", vec![], HashMap::new());
        let index = make_index(
            vec![("src/store.rs", f_store), ("src/live_index/mod.rs", f_mod)],
            false,
        );

        let deps = index.find_dependents_for_file("src/live_index/mod.rs");
        assert_eq!(
            deps.len(),
            1,
            "'crate::live_index::store' starts with module path 'crate::live_index'"
        );
        assert_eq!(deps[0].0, "src/store.rs");
    }

    #[test]
    fn test_find_dependents_rust_returns_symbol_usage_when_module_import_matches() {
        let target = make_file_with_refs_and_content(
            "src/daemon.rs",
            LanguageId::Rust,
            "pub fn connect_or_spawn_session() {}",
            vec![],
            vec![make_symbol("connect_or_spawn_session")],
        );
        let dependent = make_file_with_refs_and_content(
            "src/main.rs",
            LanguageId::Rust,
            "use crate::{daemon, other}; fn main() { daemon::connect_or_spawn_session(); }",
            vec![
                make_ref(
                    "daemon",
                    Some("crate::daemon"),
                    ReferenceKind::Import,
                    None,
                    0,
                ),
                make_ref(
                    "connect_or_spawn_session",
                    Some("daemon::connect_or_spawn_session"),
                    ReferenceKind::Call,
                    Some(0),
                    100,
                ),
            ],
            vec![make_symbol("main")],
        );
        let index = make_index(
            vec![("src/daemon.rs", target), ("src/main.rs", dependent)],
            false,
        );

        let deps = index.find_dependents_for_file("src/daemon.rs");
        assert_eq!(
            deps.len(),
            1,
            "matched Rust module imports should surface actual symbol usage, not just import stubs"
        );
        assert_eq!(deps[0].0, "src/main.rs");
        assert_eq!(deps[0].1.kind, ReferenceKind::Call);
        assert_eq!(deps[0].1.name, "connect_or_spawn_session");
    }

    #[test]
    fn test_find_dependents_python_init_via_module_path() {
        // app.py imports "utils.helpers" — __init__.py defines the utils package.
        let import_ref = make_ref("utils.helpers", None, ReferenceKind::Import, None, 0);
        let mut f_app = make_file_with_refs("src/app.py", vec![import_ref], HashMap::new());
        f_app.language = LanguageId::Python;
        let mut f_init = make_file_with_refs("utils/__init__.py", vec![], HashMap::new());
        f_init.language = LanguageId::Python;
        let index = make_index(
            vec![("src/app.py", f_app), ("utils/__init__.py", f_init)],
            false,
        );

        let deps = index.find_dependents_for_file("utils/__init__.py");
        assert_eq!(
            deps.len(),
            1,
            "'utils.helpers' starts with module path 'utils'"
        );
    }

    #[test]
    fn test_find_dependents_rust_target_excludes_python_bare_module_import() {
        // Regression: a Python `import gguf` (referring to the Python `gguf`
        // package) must NOT be reported as a dependent of the unrelated Rust file
        // `launcher/src/gguf.rs`. Import resolution is language-scoped; matching the
        // two purely by the shared bare module name "gguf" is the bug under test.
        //
        // Meanwhile a genuine same-language Rust importer of `gguf` MUST still be
        // returned, so the language guard does not drop legitimate dependents.
        let py_import = make_ref("gguf", None, ReferenceKind::Import, None, 0);
        let mut f_py = make_file_with_refs(
            "llama-cpp/convert_hf_to_gguf.py",
            vec![py_import],
            HashMap::new(),
        );
        f_py.language = LanguageId::Python;

        let rust_import = make_ref("gguf", None, ReferenceKind::Import, None, 0);
        let f_rust = make_file_with_refs("launcher/src/main.rs", vec![rust_import], HashMap::new());

        let f_target = make_file_with_refs("launcher/src/gguf.rs", vec![], HashMap::new());

        let index = make_index(
            vec![
                ("llama-cpp/convert_hf_to_gguf.py", f_py),
                ("launcher/src/main.rs", f_rust),
                ("launcher/src/gguf.rs", f_target),
            ],
            false,
        );

        let deps = index.find_dependents_for_file("launcher/src/gguf.rs");
        let dep_paths: Vec<&str> = deps.iter().map(|(p, _)| *p).collect();

        assert!(
            !dep_paths.contains(&"llama-cpp/convert_hf_to_gguf.py"),
            "a Python `import gguf` must not be a dependent of Rust gguf.rs, got: {dep_paths:?}"
        );
        assert!(
            dep_paths.contains(&"launcher/src/main.rs"),
            "a same-language Rust importer of `gguf` must still be a dependent, got: {dep_paths:?}"
        );
        assert_eq!(
            dep_paths.len(),
            1,
            "only the same-language Rust importer should match, got: {dep_paths:?}"
        );
    }

    #[test]
    fn test_find_dependents_python_target_excludes_rust_bare_module_import() {
        // Reverse direction: a Rust `use gguf` must NOT be reported as a dependent
        // of an unrelated Python `gguf.py`, while a same-language Python importer is.
        let rust_import = make_ref("gguf", None, ReferenceKind::Import, None, 0);
        let f_rust = make_file_with_refs("launcher/src/main.rs", vec![rust_import], HashMap::new());

        let py_import = make_ref("gguf", None, ReferenceKind::Import, None, 0);
        let mut f_py = make_file_with_refs("app.py", vec![py_import], HashMap::new());
        f_py.language = LanguageId::Python;

        let mut f_target = make_file_with_refs("gguf-py/gguf/gguf.py", vec![], HashMap::new());
        f_target.language = LanguageId::Python;

        let index = make_index(
            vec![
                ("launcher/src/main.rs", f_rust),
                ("app.py", f_py),
                ("gguf-py/gguf/gguf.py", f_target),
            ],
            false,
        );

        let deps = index.find_dependents_for_file("gguf-py/gguf/gguf.py");
        let dep_paths: Vec<&str> = deps.iter().map(|(p, _)| *p).collect();

        assert!(
            !dep_paths.contains(&"launcher/src/main.rs"),
            "a Rust `use gguf` must not be a dependent of Python gguf.py, got: {dep_paths:?}"
        );
        assert!(
            dep_paths.contains(&"app.py"),
            "a same-language Python importer of `gguf` must still be a dependent, got: {dep_paths:?}"
        );
        assert_eq!(
            dep_paths.len(),
            1,
            "only the same-language Python importer should match, got: {dep_paths:?}"
        );
    }

    #[test]
    fn test_find_dependents_python_relative_import_resolves_to_own_package_only() {
        // `pkg/a.py` does `from .b import f`; the single-dot relative import names
        // the `b` module in a.py's OWN package (pkg/), i.e. `pkg/b.py`. A same-stem
        // module in an UNRELATED package (`other/b.py`) must NOT be reported: the
        // relative prefix pins resolution to the importer's package, so the naive
        // same-stem fallback must not fire for it.
        let rel_import = make_ref("b", Some(".b"), ReferenceKind::Import, None, 0);
        let mut f_importer = make_file_with_refs("pkg/a.py", vec![rel_import], HashMap::new());
        f_importer.language = LanguageId::Python;

        let mut f_target = make_file_with_refs("pkg/b.py", vec![], HashMap::new());
        f_target.language = LanguageId::Python;
        f_target.symbols = vec![make_symbol("f")];

        // Unrelated same-stem module in a different package, with NO relative import
        // of its own — must never be dragged in as a dependent of pkg/b.py.
        let mut f_other = make_file_with_refs("other/b.py", vec![], HashMap::new());
        f_other.language = LanguageId::Python;

        let index = make_index(
            vec![
                ("pkg/a.py", f_importer),
                ("pkg/b.py", f_target),
                ("other/b.py", f_other),
            ],
            false,
        );

        let deps = index.find_dependents_for_file("pkg/b.py");
        let dep_paths: Vec<&str> = deps.iter().map(|(p, _)| *p).collect();
        assert!(
            dep_paths.contains(&"pkg/a.py"),
            "`from .b import f` in pkg/a.py must make it a dependent of pkg/b.py, got: {dep_paths:?}"
        );

        // The relative import must NOT invent pkg/a.py as a dependent of other/b.py
        // (different package): the single dot pins it to pkg/.
        let other_deps = index.find_dependents_for_file("other/b.py");
        let other_paths: Vec<&str> = other_deps.iter().map(|(p, _)| *p).collect();
        assert!(
            !other_paths.contains(&"pkg/a.py"),
            "a single-dot relative import in pkg/a.py must NOT resolve to other/b.py, got: {other_paths:?}"
        );
    }

    #[test]
    fn test_find_dependents_js_ts_interop_still_matches() {
        // Guard: the JavaScript/TypeScript family genuinely imports across the
        // boundary, so a `.ts` importer of a `.js` module must still be a dependent.
        let ts_import = make_ref("widget", None, ReferenceKind::Import, None, 0);
        let mut f_ts = make_file_with_refs("src/app.ts", vec![ts_import], HashMap::new());
        f_ts.language = LanguageId::TypeScript;

        let mut f_widget = make_file_with_refs("src/widget.js", vec![], HashMap::new());
        f_widget.language = LanguageId::JavaScript;

        let index = make_index(
            vec![("src/app.ts", f_ts), ("src/widget.js", f_widget)],
            false,
        );

        let deps = index.find_dependents_for_file("src/widget.js");
        let dep_paths: Vec<&str> = deps.iter().map(|(p, _)| *p).collect();
        assert!(
            dep_paths.contains(&"src/app.ts"),
            "a .ts importer of a .js module must remain a dependent (JS/TS interop), got: {dep_paths:?}"
        );
    }

    #[test]
    fn test_find_dependents_js_index_via_module_path() {
        // app.js imports "src/utils" — index.ts defines that directory module.
        let import_ref = make_ref("src/utils/foo", None, ReferenceKind::Import, None, 0);
        let mut f_app = make_file_with_refs("src/app.js", vec![import_ref], HashMap::new());
        f_app.language = LanguageId::JavaScript;
        let mut f_index = make_file_with_refs("src/utils/index.js", vec![], HashMap::new());
        f_index.language = LanguageId::JavaScript;
        let index = make_index(
            vec![("src/app.js", f_app), ("src/utils/index.js", f_index)],
            false,
        );

        let deps = index.find_dependents_for_file("src/utils/index.js");
        assert_eq!(
            deps.len(),
            1,
            "'src/utils/foo' starts with module path 'src/utils'"
        );
    }

    #[test]
    fn test_find_dependents_csharp_type_usage_with_imported_namespace() {
        let target = make_file_with_refs_and_content(
            "Core/Services/IMinioService.cs",
            LanguageId::CSharp,
            "namespace CeRegistry.Core.Services { public interface IMinioService {} }",
            vec![],
            vec![SymbolRecord {
                name: "IMinioService".to_string(),
                kind: SymbolKind::Interface,
                depth: 0,
                sort_order: 0,
                byte_range: (0, 10),
                line_range: (0, 0),
                doc_byte_range: None,
                item_byte_range: None,
            }],
        );
        let dependent = make_file_with_refs_and_content(
            "Api/Controllers/PacketsController.cs",
            LanguageId::CSharp,
            r#"using CeRegistry.Core.Services;
namespace CeRegistry.Api.Controllers {
    public class PacketsController {
        private readonly IMinioService _minio;
        public PacketsController(IMinioService minioService) {}
    }
}"#,
            vec![
                make_ref(
                    "Services",
                    Some("CeRegistry.Core.Services"),
                    ReferenceKind::Import,
                    None,
                    0,
                ),
                make_ref(
                    "IMinioService",
                    None,
                    ReferenceKind::TypeUsage,
                    Some(0),
                    100,
                ),
                make_ref(
                    "IMinioService",
                    None,
                    ReferenceKind::TypeUsage,
                    Some(0),
                    200,
                ),
            ],
            vec![make_symbol("PacketsController")],
        );
        let index = make_index(
            vec![
                ("Core/Services/IMinioService.cs", target),
                ("Api/Controllers/PacketsController.cs", dependent),
            ],
            false,
        );

        let deps = index.find_dependents_for_file("Core/Services/IMinioService.cs");
        assert_eq!(
            deps.len(),
            2,
            "constructor and field type usage should both be treated as dependencies"
        );
        assert!(
            deps.iter()
                .all(|(path, _)| *path == "Api/Controllers/PacketsController.cs")
        );
        assert!(deps.iter().all(|(_, r)| r.kind == ReferenceKind::TypeUsage));
    }

    #[test]
    fn test_find_dependents_csharp_type_usage_in_same_namespace_without_import() {
        let target = make_file_with_refs_and_content(
            "Core/Services/IMinioService.cs",
            LanguageId::CSharp,
            "namespace CeRegistry.Core.Services { public interface IMinioService {} }",
            vec![],
            vec![SymbolRecord {
                name: "IMinioService".to_string(),
                kind: SymbolKind::Interface,
                depth: 0,
                sort_order: 0,
                byte_range: (0, 10),
                line_range: (0, 0),
                doc_byte_range: None,
                item_byte_range: None,
            }],
        );
        let dependent = make_file_with_refs_and_content(
            "Core/Services/MinioServiceConsumer.cs",
            LanguageId::CSharp,
            r#"namespace CeRegistry.Core.Services {
    public class MinioServiceConsumer {
        private readonly IMinioService _minio;
    }
}"#,
            vec![make_ref(
                "IMinioService",
                None,
                ReferenceKind::TypeUsage,
                Some(0),
                100,
            )],
            vec![make_symbol("MinioServiceConsumer")],
        );
        let index = make_index(
            vec![
                ("Core/Services/IMinioService.cs", target),
                ("Core/Services/MinioServiceConsumer.cs", dependent),
            ],
            false,
        );

        let deps = index.find_dependents_for_file("Core/Services/IMinioService.cs");
        assert_eq!(
            deps.len(),
            1,
            "same-namespace C# type usage should count even without a using directive"
        );
        assert_eq!(deps[0].0, "Core/Services/MinioServiceConsumer.cs");
        assert_eq!(deps[0].1.kind, ReferenceKind::TypeUsage);
    }

    #[test]
    fn test_find_dependents_java_type_usage_with_imported_package() {
        let target = make_file_with_refs_and_content(
            "src/main/java/com/acme/storage/MinioService.java",
            LanguageId::Java,
            "package com.acme.storage; public class MinioService {}",
            vec![],
            vec![SymbolRecord {
                name: "MinioService".to_string(),
                kind: SymbolKind::Class,
                depth: 0,
                sort_order: 0,
                byte_range: (0, 10),
                line_range: (0, 0),
                doc_byte_range: None,
                item_byte_range: None,
            }],
        );
        let dependent = make_file_with_refs_and_content(
            "src/main/java/com/acme/api/PacketsController.java",
            LanguageId::Java,
            r#"package com.acme.api;
import com.acme.storage.MinioService;
public class PacketsController {
    private final MinioService minioService;
}"#,
            vec![
                make_ref(
                    "MinioService",
                    Some("com.acme.storage.MinioService"),
                    ReferenceKind::Import,
                    None,
                    0,
                ),
                make_ref("MinioService", None, ReferenceKind::TypeUsage, Some(0), 100),
            ],
            vec![make_symbol("PacketsController")],
        );
        let index = make_index(
            vec![
                ("src/main/java/com/acme/storage/MinioService.java", target),
                (
                    "src/main/java/com/acme/api/PacketsController.java",
                    dependent,
                ),
            ],
            false,
        );

        let deps =
            index.find_dependents_for_file("src/main/java/com/acme/storage/MinioService.java");
        assert_eq!(
            deps.len(),
            1,
            "Java field type usage should resolve through the imported package"
        );
        assert_eq!(
            deps[0].0,
            "src/main/java/com/acme/api/PacketsController.java"
        );
        assert_eq!(deps[0].1.kind, ReferenceKind::TypeUsage);
    }

    #[test]
    fn test_find_dependents_typescript_prefers_type_usage_when_module_import_matches() {
        let target = make_file_with_refs_and_content(
            "src/service.ts",
            LanguageId::TypeScript,
            "export class Service {}",
            vec![],
            vec![SymbolRecord {
                name: "Service".to_string(),
                kind: SymbolKind::Class,
                depth: 0,
                sort_order: 0,
                byte_range: (0, 10),
                line_range: (0, 0),
                doc_byte_range: None,
                item_byte_range: None,
            }],
        );
        let dependent = make_file_with_refs_and_content(
            "src/app.ts",
            LanguageId::TypeScript,
            "import { Service } from \"./service\";\nexport class App { constructor(private service: Service) {} }",
            vec![
                make_ref("service", Some("./service"), ReferenceKind::Import, None, 0),
                make_ref("Service", None, ReferenceKind::TypeUsage, Some(0), 100),
            ],
            vec![SymbolRecord {
                name: "App".to_string(),
                kind: SymbolKind::Class,
                depth: 0,
                sort_order: 0,
                byte_range: (0, 10),
                line_range: (0, 0),
                doc_byte_range: None,
                item_byte_range: None,
            }],
        );
        let index = make_index(
            vec![("src/service.ts", target), ("src/app.ts", dependent)],
            false,
        );

        let deps = index.find_dependents_for_file("src/service.ts");
        assert_eq!(
            deps.len(),
            1,
            "module-backed TypeScript dependents should report type usage, not just the import"
        );
        assert_eq!(deps[0].0, "src/app.ts");
        assert_eq!(deps[0].1.kind, ReferenceKind::TypeUsage);
        assert_eq!(deps[0].1.name, "Service");
    }

    #[test]
    fn test_find_dependents_follows_pub_use_reexport_chain() {
        // src/domain/index.rs defines ReferenceKind
        // src/domain/mod.rs has `pub use index::ReferenceKind;`
        // src/tools.rs has `use crate::domain::ReferenceKind;`
        //
        // find_dependents("src/domain/index.rs") should find src/tools.rs
        // via the re-export chain: index.rs -> mod.rs -> tools.rs

        let target = make_file_with_refs_and_content(
            "src/domain/index.rs",
            LanguageId::Rust,
            "pub enum ReferenceKind { Call, Import }",
            vec![],
            vec![SymbolRecord {
                name: "ReferenceKind".to_string(),
                kind: SymbolKind::Enum,
                depth: 0,
                sort_order: 0,
                byte_range: (0, 38),
                line_range: (0, 0),
                doc_byte_range: None,
                item_byte_range: None,
            }],
        );

        // mod.rs content: "pub use index::ReferenceKind;\n"
        // The import ref starts at byte 8 ("index::ReferenceKind")
        let mod_content = "pub use index::ReferenceKind;\n";
        let reexporter = make_file_with_refs_and_content(
            "src/domain/mod.rs",
            LanguageId::Rust,
            mod_content,
            vec![make_ref(
                "ReferenceKind",
                Some("index::ReferenceKind"),
                ReferenceKind::Import,
                None,
                8, // byte offset where "index::ReferenceKind" starts
            )],
            vec![],
        );

        // tools.rs imports via crate::domain::ReferenceKind
        let consumer = make_file_with_refs_and_content(
            "src/tools.rs",
            LanguageId::Rust,
            "use crate::domain::ReferenceKind;\nfn check(r: ReferenceKind) {}",
            vec![
                make_ref(
                    "ReferenceKind",
                    Some("crate::domain::ReferenceKind"),
                    ReferenceKind::Import,
                    None,
                    0,
                ),
                make_ref(
                    "ReferenceKind",
                    None,
                    ReferenceKind::TypeUsage,
                    Some(0),
                    100,
                ),
            ],
            vec![make_symbol("check")],
        );

        let index = make_index(
            vec![
                ("src/domain/index.rs", target),
                ("src/domain/mod.rs", reexporter),
                ("src/tools.rs", consumer),
            ],
            false,
        );

        let deps = index.find_dependents_for_file("src/domain/index.rs");
        // mod.rs is a direct dependent (it imports from index.rs)
        // tools.rs is a transitive dependent (it imports from mod.rs which re-exports from index.rs)
        let dep_files: Vec<&str> = deps.iter().map(|(p, _)| *p).collect();
        assert!(
            dep_files.contains(&"src/domain/mod.rs"),
            "mod.rs should be a direct dependent, got: {dep_files:?}"
        );
        assert!(
            dep_files.contains(&"src/tools.rs"),
            "tools.rs should be found via pub use re-export chain, got: {dep_files:?}"
        );
    }

    #[test]
    fn test_find_dependents_lib_rs_reexport_finds_transitive() {
        // src/lib.rs has `pub use error::AppError;`
        // src/error.rs defines AppError
        // src/main.rs has `use crate::AppError;`
        //
        // find_dependents("src/error.rs") should find main.rs via the
        // lib.rs re-export chain.

        let target = make_file_with_refs_and_content(
            "src/error.rs",
            LanguageId::Rust,
            "pub struct AppError { msg: String }",
            vec![],
            vec![SymbolRecord {
                name: "AppError".to_string(),
                kind: SymbolKind::Struct,
                depth: 0,
                sort_order: 0,
                byte_range: (0, 35),
                line_range: (0, 0),
                doc_byte_range: None,
                item_byte_range: None,
            }],
        );

        // lib.rs re-exports from error module
        let lib_content = "pub mod error;\npub use error::AppError;\n";
        let lib_file = make_file_with_refs_and_content(
            "src/lib.rs",
            LanguageId::Rust,
            lib_content,
            vec![make_ref(
                "AppError",
                Some("error::AppError"),
                ReferenceKind::Import,
                None,
                24, // byte offset of "error::AppError" in the content
            )],
            vec![],
        );

        // main.rs imports AppError from crate root (lib.rs)
        let consumer = make_file_with_refs_and_content(
            "src/main.rs",
            LanguageId::Rust,
            "use crate::AppError;\nfn main() { let _e = AppError { msg: String::new() }; }",
            vec![
                make_ref(
                    "AppError",
                    Some("crate::AppError"),
                    ReferenceKind::Import,
                    None,
                    0,
                ),
                make_ref("AppError", None, ReferenceKind::TypeUsage, Some(0), 100),
            ],
            vec![make_symbol("main")],
        );

        let index = make_index(
            vec![
                ("src/error.rs", target),
                ("src/lib.rs", lib_file),
                ("src/main.rs", consumer),
            ],
            false,
        );

        let deps = index.find_dependents_for_file("src/error.rs");
        let dep_files: Vec<&str> = deps.iter().map(|(p, _)| *p).collect();
        assert!(
            dep_files.contains(&"src/lib.rs"),
            "lib.rs should be a direct dependent (it imports from error.rs), got: {dep_files:?}"
        );
        assert!(
            dep_files.contains(&"src/main.rs"),
            "main.rs should be found via lib.rs pub use re-export, got: {dep_files:?}"
        );
    }

    #[test]
    fn test_capture_implementations_view_repeats_across_fresh_indexes() {
        let build = || {
            let files = ["src/c_impl.rs", "src/a_impl.rs", "src/b_impl.rs"]
                .into_iter()
                .enumerate()
                .map(|(n, path)| {
                    (
                        path,
                        make_file_with_refs(
                            path,
                            vec![make_ref(
                                "Render",
                                Some("Widget"),
                                ReferenceKind::Implements,
                                None,
                                100 * (n as u32 + 1),
                            )],
                            HashMap::new(),
                        ),
                    )
                })
                .collect();
            make_index(files, false)
        };
        let expected: Vec<(String, u32)> = vec![
            ("src/a_impl.rs".to_string(), 3),
            ("src/b_impl.rs".to_string(), 4),
            ("src/c_impl.rs".to_string(), 2),
        ];

        let runs: Vec<Vec<(String, String, String, u32)>> = (0..20)
            .map(|_| {
                build()
                    .capture_implementations_view("Render", Some("trait"))
                    .entries
                    .into_iter()
                    .map(|entry| {
                        (
                            entry.trait_name,
                            entry.implementor,
                            entry.file_path,
                            entry.line,
                        )
                    })
                    .collect()
            })
            .collect();
        assert!(
            runs.iter().all(|entries| entries == &runs[0]),
            "fresh indexes over the same files disagree: {runs:?}"
        );
        let paths_and_lines: Vec<(String, u32)> = runs[0]
            .iter()
            .map(|(_, _, path, line)| (path.clone(), *line))
            .collect();
        assert_eq!(paths_and_lines, expected);
    }

    #[test]
    fn test_find_dependents_rows_repeat_across_fresh_indexes_with_two_barrels() {
        let widget_symbol = SymbolRecord {
            name: "Widget".to_string(),
            kind: SymbolKind::Struct,
            depth: 0,
            sort_order: 0,
            byte_range: (0, 22),
            line_range: (0, 0),
            doc_byte_range: None,
            item_byte_range: None,
        };
        let build = || {
            let mut files = vec![(
                "src/model.rs".to_string(),
                make_file_with_refs_and_content(
                    "src/model.rs",
                    LanguageId::Rust,
                    "pub struct Widget {}",
                    vec![],
                    vec![widget_symbol.clone()],
                ),
            )];
            for barrel in ["src/shapes.rs", "src/prelude.rs"] {
                files.push((
                    barrel.to_string(),
                    make_file_with_refs_and_content(
                        barrel,
                        LanguageId::Rust,
                        "pub use crate::model::Widget;\n",
                        vec![make_ref(
                            "Widget",
                            Some("crate::model::Widget"),
                            ReferenceKind::Import,
                            None,
                            8,
                        )],
                        vec![],
                    ),
                ));
            }
            for n in 0..5 {
                let path = format!("src/user_{n}.rs");
                files.push((
                    path.clone(),
                    make_file_with_refs_and_content(
                        &path,
                        LanguageId::Rust,
                        "use crate::shapes::Widget;\nuse crate::prelude::Widget;\n",
                        vec![
                            make_ref(
                                "Widget",
                                Some("crate::shapes::Widget"),
                                ReferenceKind::Import,
                                None,
                                0,
                            ),
                            make_ref(
                                "Widget",
                                Some("crate::prelude::Widget"),
                                ReferenceKind::Import,
                                None,
                                100,
                            ),
                        ],
                        vec![],
                    ),
                ));
            }
            make_index(
                files
                    .iter()
                    .map(|(path, file)| (path.as_str(), file.clone()))
                    .collect(),
                false,
            )
        };
        let rows_of = |index: &LiveIndex| -> Vec<(String, u32, Option<String>)> {
            index
                .find_dependents_for_file("src/model.rs")
                .into_iter()
                .map(|(path, reference)| {
                    (
                        path.to_string(),
                        reference.line_range.0,
                        reference.qualified_name.clone(),
                    )
                })
                .collect()
        };

        let mut expected = vec![
            (
                "src/prelude.rs".to_string(),
                0,
                Some("crate::model::Widget".to_string()),
            ),
            (
                "src/shapes.rs".to_string(),
                0,
                Some("crate::model::Widget".to_string()),
            ),
        ];
        for n in 0..5 {
            expected.push((
                format!("src/user_{n}.rs"),
                1,
                Some("crate::prelude::Widget".to_string()),
            ));
        }
        expected.sort();

        let runs: Vec<_> = (0..20).map(|_| rows_of(&build())).collect();
        assert!(
            runs.iter().all(|rows| rows == &runs[0]),
            "fresh indexes over the same files disagree: {runs:?}"
        );
        assert_eq!(runs[0], expected);
    }

    #[test]
    fn test_find_dependents_non_pub_use_does_not_create_reexport_chain() {
        // Ensure that a normal `use` (not `pub use`) does NOT trigger
        // re-export chain resolution.

        let target = make_file_with_refs_and_content(
            "src/domain/index.rs",
            LanguageId::Rust,
            "pub struct Record {}",
            vec![],
            vec![SymbolRecord {
                name: "Record".to_string(),
                kind: SymbolKind::Struct,
                depth: 0,
                sort_order: 0,
                byte_range: (0, 20),
                line_range: (0, 0),
                doc_byte_range: None,
                item_byte_range: None,
            }],
        );

        // mod.rs has private `use index::Record;` (not pub)
        let mod_content = "use index::Record;\nfn internal() {}";
        let private_importer = make_file_with_refs_and_content(
            "src/domain/mod.rs",
            LanguageId::Rust,
            mod_content,
            vec![make_ref(
                "Record",
                Some("index::Record"),
                ReferenceKind::Import,
                None,
                4, // byte offset of "index::Record" in "use index::Record;\n"
            )],
            vec![make_symbol("internal")],
        );

        // tools.rs imports from crate::domain but only mod.rs is the module root
        let consumer = make_file_with_refs_and_content(
            "src/tools.rs",
            LanguageId::Rust,
            "use crate::domain::Record;\n",
            vec![make_ref(
                "Record",
                Some("crate::domain::Record"),
                ReferenceKind::Import,
                None,
                0,
            )],
            vec![],
        );

        let index = make_index(
            vec![
                ("src/domain/index.rs", target),
                ("src/domain/mod.rs", private_importer),
                ("src/tools.rs", consumer),
            ],
            false,
        );

        let deps = index.find_dependents_for_file("src/domain/index.rs");
        let dep_files: Vec<&str> = deps.iter().map(|(p, _)| *p).collect();
        assert!(
            dep_files.contains(&"src/domain/mod.rs"),
            "mod.rs is a direct dependent, got: {dep_files:?}"
        );
        assert!(
            !dep_files.contains(&"src/tools.rs"),
            "tools.rs should NOT be found when mod.rs uses private `use` (not pub use), got: {dep_files:?}"
        );
    }

    #[test]
    fn test_find_dependents_qualified_call_without_import() {
        // A file that calls engine::optimize_deterministic() without
        // `use engine;` should still be a dependent of src/engine.rs.
        let target_sym =
            make_symbol_with_kind_and_line("optimize_deterministic", SymbolKind::Function, 10);
        let target_file = make_file_with_refs_and_content(
            "src/engine.rs",
            LanguageId::Rust,
            "pub fn optimize_deterministic() { todo!() }\n",
            vec![],
            vec![target_sym],
        );

        let call_ref = make_ref(
            "optimize_deterministic",
            Some("engine::optimize_deterministic"),
            ReferenceKind::Call,
            Some(0),
            100,
        );
        let caller_file =
            make_file_with_refs("src/ui/optimization.rs", vec![call_ref], HashMap::new());

        let index = make_index(
            vec![
                ("src/engine.rs", target_file),
                ("src/ui/optimization.rs", caller_file),
            ],
            false,
        );

        let deps = index.find_dependents_for_file("src/engine.rs");
        assert!(
            deps.iter()
                .any(|(path, _)| *path == "src/ui/optimization.rs"),
            "Should find qualified caller as dependent, got: {:?}",
            deps.iter().map(|(p, _)| p).collect::<Vec<_>>()
        );
    }

    #[test]
    fn test_resolve_module_path_rust_cases() {
        use super::resolve_module_path;
        assert_eq!(
            resolve_module_path("src/lib.rs", &LanguageId::Rust),
            Some("crate".to_string())
        );
        assert_eq!(
            resolve_module_path("src/main.rs", &LanguageId::Rust),
            Some("crate".to_string())
        );
        assert_eq!(
            resolve_module_path("src/error.rs", &LanguageId::Rust),
            Some("crate::error".to_string())
        );
        assert_eq!(
            resolve_module_path("src/live_index/mod.rs", &LanguageId::Rust),
            Some("crate::live_index".to_string())
        );
        assert_eq!(
            resolve_module_path("src/live_index/store.rs", &LanguageId::Rust),
            Some("crate::live_index::store".to_string())
        );
        // Files outside src/ have no module path
        assert_eq!(resolve_module_path("tests/foo.rs", &LanguageId::Rust), None);
        // Workspace crates: "crates/my-crate/src/types.rs" → "crate::types"
        assert_eq!(
            resolve_module_path("crates/aap-core/src/types.rs", &LanguageId::Rust),
            Some("crate::types".to_string())
        );
        assert_eq!(
            resolve_module_path("crates/aap-core/src/lib.rs", &LanguageId::Rust),
            Some("crate".to_string())
        );
        assert_eq!(
            resolve_module_path("crates/aap-core/src/domain/mod.rs", &LanguageId::Rust),
            Some("crate::domain".to_string())
        );
        // Boundary: no false positives on non-src paths
        assert_eq!(
            resolve_module_path("benches/foo.rs", &LanguageId::Rust),
            None,
            "benches/ should not resolve"
        );
        assert_eq!(
            resolve_module_path("my-src/lib.rs", &LanguageId::Rust),
            None,
            "my-src/ should not match /src/ component"
        );
    }

    #[test]
    fn test_resolve_module_path_python_cases() {
        use super::resolve_module_path;
        assert_eq!(
            resolve_module_path("utils/__init__.py", &LanguageId::Python),
            Some("utils".to_string())
        );
        assert_eq!(
            resolve_module_path("utils/helpers.py", &LanguageId::Python),
            Some("utils.helpers".to_string())
        );
    }

    #[test]
    fn test_resolve_module_path_js_cases() {
        use super::resolve_module_path;
        assert_eq!(
            resolve_module_path("src/utils/index.js", &LanguageId::JavaScript),
            Some("src/utils".to_string())
        );
        assert_eq!(
            resolve_module_path("src/utils/index.ts", &LanguageId::TypeScript),
            Some("src/utils".to_string())
        );
        assert_eq!(
            resolve_module_path("src/foo.js", &LanguageId::JavaScript),
            Some("src/foo".to_string())
        );
    }

    // --- callees_for_symbol ---

    #[test]
    fn test_callees_for_symbol_returns_enclosed_calls() {
        let refs = vec![
            make_ref("helper", None, ReferenceKind::Call, Some(0), 0),
            make_ref("other", None, ReferenceKind::Call, Some(1), 100), // different enclosing
            make_ref("imported", None, ReferenceKind::Import, Some(0), 200), // not a Call
        ];
        let f = make_file_with_refs("src/main.rs", refs, HashMap::new());
        let index = make_index(vec![("src/main.rs", f)], false);

        let callees = index.callees_for_symbol("src/main.rs", 0);
        assert_eq!(
            callees.len(),
            1,
            "only the Call reference with enclosing=0 should be returned"
        );
        assert_eq!(callees[0].name, "helper");
    }

    #[test]
    fn test_callees_for_symbol_includes_calls_inside_nested_methods() {
        let file = make_file_with_refs_and_content(
            "src/service.rs",
            LanguageId::CSharp,
            r#"public class MinioService {
    public async Task UploadAsync() {
        _minioClient.BucketExistsAsync();
        _logger.LogInformation(""upload"");
    }
}"#,
            vec![
                make_ref("BucketExistsAsync", None, ReferenceKind::Call, Some(1), 100),
                make_ref("LogInformation", None, ReferenceKind::Call, Some(1), 200),
            ],
            vec![
                SymbolRecord {
                    name: "MinioService".to_string(),
                    kind: SymbolKind::Class,
                    depth: 0,
                    sort_order: 0,
                    byte_range: (0, 500),
                    line_range: (0, 4),
                    doc_byte_range: None,
                    item_byte_range: None,
                },
                SymbolRecord {
                    name: "UploadAsync".to_string(),
                    kind: SymbolKind::Method,
                    depth: 1,
                    sort_order: 1,
                    byte_range: (50, 400),
                    line_range: (1, 3),
                    doc_byte_range: None,
                    item_byte_range: None,
                },
            ],
        );
        let index = make_index(vec![("src/service.rs", file)], false);

        let callees = index.callees_for_symbol("src/service.rs", 0);
        assert_eq!(
            callees.len(),
            2,
            "class bundles should surface calls made inside enclosed methods"
        );
        assert_eq!(callees[0].name, "BucketExistsAsync");
        assert_eq!(callees[1].name, "LogInformation");
    }

    #[test]
    fn test_callees_for_symbol_empty_for_nonexistent_file() {
        let index = make_index(vec![], false);
        let callees = index.callees_for_symbol("nonexistent.rs", 0);
        assert!(callees.is_empty(), "nonexistent file returns empty callees");
    }

    #[test]
    fn test_callees_for_symbol_excludes_non_call_kinds() {
        let refs = vec![
            make_ref("T", None, ReferenceKind::TypeUsage, Some(0), 0),
            make_ref("my_macro", None, ReferenceKind::MacroUse, Some(0), 50),
        ];
        let f = make_file_with_refs("src/lib.rs", refs, HashMap::new());
        let index = make_index(vec![("src/lib.rs", f)], false);

        let callees = index.callees_for_symbol("src/lib.rs", 0);
        assert!(
            callees.is_empty(),
            "TypeUsage and MacroUse should not appear in callees"
        );
    }

    // --- is_filtered_name (unit coverage) ---

    #[test]
    fn test_is_filtered_name_rust_builtins() {
        use super::is_filtered_name;
        assert!(
            is_filtered_name("i32", &LanguageId::Rust),
            "i32 is a Rust built-in"
        );
        assert!(
            is_filtered_name("bool", &LanguageId::Rust),
            "bool is a Rust built-in"
        );
        assert!(
            is_filtered_name("String", &LanguageId::Rust),
            "String is a Rust built-in"
        );
        assert!(
            !is_filtered_name("MyString", &LanguageId::Rust),
            "MyString is not a built-in"
        );
    }

    #[test]
    fn test_is_filtered_name_single_letter_generics() {
        use super::is_filtered_name;
        assert!(
            is_filtered_name("T", &LanguageId::Rust),
            "T is a single-letter generic"
        );
        assert!(
            is_filtered_name("K", &LanguageId::TypeScript),
            "K is a single-letter generic"
        );
        assert!(
            is_filtered_name("V", &LanguageId::Python),
            "V is a single-letter generic"
        );
        assert!(
            !is_filtered_name("Key", &LanguageId::Rust),
            "Key is not a single-letter generic"
        );
    }

    #[test]
    fn test_is_filtered_name_respects_language_scope() {
        use super::is_filtered_name;
        assert!(
            is_filtered_name("object", &LanguageId::Python),
            "Python built-ins should still be filtered in Python files"
        );
        assert!(
            !is_filtered_name("object", &LanguageId::Rust),
            "Python built-ins must not hide Rust identifiers"
        );
        assert!(
            is_filtered_name("Object", &LanguageId::TypeScript),
            "TypeScript built-ins should be filtered in TypeScript files"
        );
        assert!(
            !is_filtered_name("Object", &LanguageId::Rust),
            "TypeScript built-ins must not hide Rust type names"
        );
    }

    // --- is_vendor_path / is_personal_tooling_path (unit coverage) ---

    #[test]
    fn test_is_vendor_path_matches_vendor_dirs() {
        use super::is_vendor_path;
        assert!(is_vendor_path("vendor/tree-sitter-scss/src/parser.c"));
        assert!(is_vendor_path("third_party/foo/bar.rs"));
        assert!(is_vendor_path("node_modules/react/index.js"));
        assert!(!is_vendor_path("src/parsing/mod.rs"));
        assert!(!is_vendor_path("tests/vendor_smoke.rs")); // basename, not directory
    }

    #[test]
    fn test_is_personal_tooling_path_matches_claude_dirs() {
        use super::is_personal_tooling_path;
        assert!(is_personal_tooling_path(".claude/gsd-local-patches/foo.md"));
        assert!(is_personal_tooling_path(".claude/get-shit-done/bar.sh"));
        assert!(!is_personal_tooling_path(".claude/CLAUDE.md")); // root-level claude config
        assert!(!is_personal_tooling_path("src/lib.rs"));
    }

    #[test]
    fn test_is_personal_tooling_path_matches_obsidian_internals() {
        use super::is_personal_tooling_path;
        assert!(is_personal_tooling_path(".obsidian/app.json"));
        assert!(is_personal_tooling_path("wiki/.obsidian/workspace.json"));
        assert!(is_personal_tooling_path(
            ".obsidian/plugins/dataview/styles.css"
        ));
        assert!(is_personal_tooling_path(
            "wiki\\.obsidian\\plugins\\dataview\\styles.css"
        ));
    }

    #[test]
    fn test_is_personal_tooling_path_allows_normal_wiki_markdown() {
        use super::is_personal_tooling_path;
        assert!(!is_personal_tooling_path("wiki/notes.md"));
        assert!(!is_personal_tooling_path("wiki/.obsidian.md"));
    }

    #[test]
    fn test_is_vendor_path_matches_extended_components() {
        use super::is_vendor_path;
        // Option B delegates to NoisePolicy::classify_path which catches the
        // full 9-component set, not just plan's 4. Prove that here.
        assert!(is_vendor_path(".venv/lib/python3.11/site.py"));
        assert!(is_vendor_path("venv/lib/python3.11/site.py"));
        assert!(is_vendor_path("project/site-packages/foo.py"));
        assert!(is_vendor_path("ios/Pods/AFNetworking/foo.m"));
        assert!(is_vendor_path("frontend/bower_components/jquery/jquery.js"));
    }

    #[test]
    fn test_is_vendor_path_case_insensitive() {
        use super::is_vendor_path;
        assert!(is_vendor_path("Vendor/Foo.rs"));
        assert!(is_vendor_path("NODE_MODULES/react/index.js"));
    }

    #[test]
    fn test_is_vendor_path_windows_separator() {
        use super::is_vendor_path;
        assert!(is_vendor_path("vendor\\foo\\bar.rs"));
        assert!(is_vendor_path("project\\node_modules\\react\\index.js"));
    }

    #[test]
    fn test_is_personal_tooling_path_matches_gsd_variant() {
        use super::is_personal_tooling_path;
        assert!(is_personal_tooling_path(".claude/gsd-something-new/x.md"));
        assert!(is_personal_tooling_path(
            ".claude/gsd-anything/nested/file.sh"
        ));
    }

    #[test]
    fn test_is_personal_tooling_path_excludes_claude_commands() {
        use super::is_personal_tooling_path;
        assert!(!is_personal_tooling_path(".claude/commands/foo.sh"));
        assert!(!is_personal_tooling_path(".claude/skills/x/SKILL.md"));
        assert!(!is_personal_tooling_path(".claude/hooks/run.py"));
        assert!(!is_personal_tooling_path(".claude/agents/explore.md"));
    }

    #[test]
    fn test_callees_for_symbol_keeps_cross_language_builtin_name_in_rust() {
        let file = make_file_with_refs_and_content(
            "src/lib.rs",
            LanguageId::Rust,
            "fn handler() { Object(); }",
            vec![make_ref("Object", None, ReferenceKind::Call, Some(0), 0)],
            vec![SymbolRecord {
                name: "handler".to_string(),
                kind: SymbolKind::Function,
                depth: 0,
                sort_order: 0,
                byte_range: (0, 25),
                line_range: (0, 0),
                item_byte_range: Some((0, 25)),
                doc_byte_range: None,
            }],
        );
        let index = make_index(vec![("src/lib.rs", file)], false);

        let callees = index.callees_for_symbol("src/lib.rs", 0);
        assert_eq!(
            callees.len(),
            1,
            "Rust callees should not use Python/TS filters"
        );
        assert_eq!(callees[0].name, "Object");
    }

    #[test]
    fn test_resolve_type_dependencies_keeps_cross_language_builtin_name_in_rust() {
        let object_file = make_file_with_refs_and_content(
            "src/model.rs",
            LanguageId::Rust,
            "struct Object;",
            vec![],
            vec![SymbolRecord {
                name: "Object".to_string(),
                kind: SymbolKind::Struct,
                depth: 0,
                sort_order: 0,
                byte_range: (0, 14),
                line_range: (0, 0),
                item_byte_range: Some((0, 14)),
                doc_byte_range: None,
            }],
        );
        let index = make_index(vec![("src/model.rs", object_file)], false);

        let deps = index.resolve_type_dependencies(&["Object"], 0);
        assert_eq!(
            deps.len(),
            1,
            "Rust type names should survive non-Rust builtin filters"
        );
        assert_eq!(deps[0].name, "Object");
    }

    #[test]
    fn test_type_refs_for_symbol_returns_type_usages_within_symbol() {
        let refs = vec![
            make_ref("UserConfig", None, ReferenceKind::TypeUsage, Some(0), 0),
            make_ref("helper", None, ReferenceKind::Call, Some(0), 50),
            make_ref("Address", None, ReferenceKind::TypeUsage, Some(1), 100),
        ];
        let file = make_file_with_refs_and_content(
            "src/main.rs",
            LanguageId::Rust,
            "fn process(cfg: UserConfig) { helper(); }\nfn other(a: Address) {}",
            refs,
            vec![
                SymbolRecord {
                    name: "process".to_string(),
                    kind: SymbolKind::Function,
                    depth: 0,
                    sort_order: 0,
                    byte_range: (0, 40),
                    line_range: (0, 0),
                    doc_byte_range: None,
                    item_byte_range: None,
                },
                SymbolRecord {
                    name: "other".to_string(),
                    kind: SymbolKind::Function,
                    depth: 0,
                    sort_order: 1,
                    byte_range: (41, 65),
                    line_range: (1, 1),
                    doc_byte_range: None,
                    item_byte_range: None,
                },
            ],
        );
        let index = make_index(vec![("src/main.rs", file)], false);

        let type_refs = index.type_refs_for_symbol("src/main.rs", 0);
        assert_eq!(type_refs.len(), 1, "only TypeUsage within symbol 0");
        assert_eq!(type_refs[0].name, "UserConfig");
    }

    #[test]
    fn test_resolve_type_dependencies_finds_struct_definitions() {
        let config_body = "pub struct UserConfig {\n    pub name: String,\n}";
        let config_file = make_file_with_refs_and_content(
            "src/config.rs",
            LanguageId::Rust,
            config_body,
            vec![],
            vec![SymbolRecord {
                name: "UserConfig".to_string(),
                kind: SymbolKind::Struct,
                depth: 0,
                sort_order: 0,
                byte_range: (0, config_body.len() as u32),
                line_range: (0, 2),
                doc_byte_range: None,
                item_byte_range: None,
            }],
        );
        let index = make_index(vec![("src/config.rs", config_file)], false);

        let deps = index.resolve_type_dependencies(&["UserConfig", "String", "T"], 0);
        assert_eq!(deps.len(), 1, "String and T should be filtered out");
        assert_eq!(deps[0].name, "UserConfig");
        assert_eq!(deps[0].kind_label, "struct");
        assert_eq!(deps[0].file_path, "src/config.rs");
        assert!(deps[0].body.contains("pub struct UserConfig"));
    }

    #[test]
    fn test_resolve_type_dependencies_recurses_to_depth() {
        let addr_body = "pub struct Address {\n    pub city: String,\n}";
        let config_body = "pub struct UserConfig {\n    pub addr: Address,\n}";
        let config_file = make_file_with_refs_and_content(
            "src/config.rs",
            LanguageId::Rust,
            config_body,
            vec![ReferenceRecord {
                name: "Address".to_string(),
                qualified_name: None,
                kind: ReferenceKind::TypeUsage,
                byte_range: (30, 37),
                line_range: (1, 1),
                enclosing_symbol_index: Some(0),
            }],
            vec![SymbolRecord {
                name: "UserConfig".to_string(),
                kind: SymbolKind::Struct,
                depth: 0,
                sort_order: 0,
                byte_range: (0, config_body.len() as u32),
                line_range: (0, 1),
                doc_byte_range: None,
                item_byte_range: None,
            }],
        );
        let addr_file = make_file_with_refs_and_content(
            "src/address.rs",
            LanguageId::Rust,
            addr_body,
            vec![],
            vec![SymbolRecord {
                name: "Address".to_string(),
                kind: SymbolKind::Struct,
                depth: 0,
                sort_order: 0,
                byte_range: (0, addr_body.len() as u32),
                line_range: (0, 1),
                doc_byte_range: None,
                item_byte_range: None,
            }],
        );
        let index = make_index(
            vec![
                ("src/config.rs", config_file),
                ("src/address.rs", addr_file),
            ],
            false,
        );

        // Depth 0: only UserConfig, no recursion.
        let deps_d0 = index.resolve_type_dependencies(&["UserConfig"], 0);
        assert_eq!(deps_d0.len(), 1, "depth 0 should only find UserConfig");

        // Depth 1: UserConfig + Address (found transitively).
        let deps_d1 = index.resolve_type_dependencies(&["UserConfig"], 1);
        assert_eq!(
            deps_d1.len(),
            2,
            "depth 1 should find UserConfig and Address"
        );
        let names: Vec<&str> = deps_d1.iter().map(|d| d.name.as_str()).collect();
        assert!(names.contains(&"UserConfig"));
        assert!(names.contains(&"Address"));
        // Verify depth markers.
        let uc = deps_d1.iter().find(|d| d.name == "UserConfig").unwrap();
        let ad = deps_d1.iter().find(|d| d.name == "Address").unwrap();
        assert_eq!(uc.depth, 0);
        assert_eq!(ad.depth, 1);
    }

    #[test]
    fn test_resolve_type_dependencies_respects_max_cap() {
        // Create 20 distinct struct types — should be capped at 15.
        let files: Vec<(&str, IndexedFile)> = (0..20)
            .map(|i| {
                let name = format!("Type{i}");
                let body = format!("pub struct {name} {{}}");
                let leaked_path: &'static str = Box::leak(format!("src/t{i}.rs").into_boxed_str());
                let leaked_body: &'static str = Box::leak(body.into_boxed_str());
                let f = make_file_with_refs_and_content(
                    leaked_path,
                    LanguageId::Rust,
                    leaked_body,
                    vec![],
                    vec![SymbolRecord {
                        name: name.clone(),
                        kind: SymbolKind::Struct,
                        depth: 0,
                        sort_order: 0,
                        byte_range: (0, leaked_body.len() as u32),
                        line_range: (0, 0),
                        doc_byte_range: None,
                        item_byte_range: None,
                    }],
                );
                (leaked_path, f)
            })
            .collect();
        let index = make_index(files, false);

        let type_names: Vec<&str> = (0..20)
            .map(|i| {
                let s: &'static str = Box::leak(format!("Type{i}").into_boxed_str());
                s
            })
            .collect();
        let deps = index.resolve_type_dependencies(&type_names, 0);
        assert!(
            deps.len() <= 15,
            "should be capped at MAX_DEPENDENCIES=15, got {}",
            deps.len()
        );
    }

    // -----------------------------------------------------------------------
    // kind_disambiguation_tier + resolve_symbol_selector tier tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_kind_disambiguation_tier_values() {
        use super::kind_disambiguation_tier;
        assert_eq!(kind_disambiguation_tier(&SymbolKind::Class), 1);
        assert_eq!(kind_disambiguation_tier(&SymbolKind::Struct), 1);
        assert_eq!(kind_disambiguation_tier(&SymbolKind::Enum), 1);
        assert_eq!(kind_disambiguation_tier(&SymbolKind::Interface), 1);
        assert_eq!(kind_disambiguation_tier(&SymbolKind::Trait), 1);
        assert_eq!(kind_disambiguation_tier(&SymbolKind::Module), 2);
        assert_eq!(kind_disambiguation_tier(&SymbolKind::Function), 3);
        assert_eq!(kind_disambiguation_tier(&SymbolKind::Method), 3);
        assert_eq!(kind_disambiguation_tier(&SymbolKind::Impl), 3);
        assert_eq!(kind_disambiguation_tier(&SymbolKind::Constant), 4);
        assert_eq!(kind_disambiguation_tier(&SymbolKind::Variable), 4);
        assert_eq!(kind_disambiguation_tier(&SymbolKind::Type), 4);
        assert_eq!(kind_disambiguation_tier(&SymbolKind::Key), 4);
        assert_eq!(kind_disambiguation_tier(&SymbolKind::Section), 4);
        assert_eq!(kind_disambiguation_tier(&SymbolKind::Other), 4);
    }

    #[test]
    fn test_resolve_selector_class_vs_constructor_returns_class() {
        // SYMB-02: C# class "Foo" + constructor "Foo" (mapped to Function)
        use super::{SymbolSelectorMatch, resolve_symbol_selector};
        let class_sym = SymbolRecord {
            kind: SymbolKind::Class,
            line_range: (0, 20),
            ..make_symbol("Foo")
        };
        let ctor_sym = SymbolRecord {
            kind: SymbolKind::Function,
            line_range: (5, 15),
            ..make_symbol("Foo")
        };
        let file = make_indexed_file("src/Foo.cs", vec![class_sym, ctor_sym], ParseStatus::Parsed);
        match resolve_symbol_selector(&file, "Foo", None, None) {
            SymbolSelectorMatch::Selected(idx, sym) => {
                assert_eq!(idx, 0);
                assert_eq!(sym.kind, SymbolKind::Class);
            }
            other => panic!(
                "Expected Selected, got {:?}",
                match other {
                    SymbolSelectorMatch::Ambiguous(v) => format!("Ambiguous({v:?})"),
                    SymbolSelectorMatch::NotFound => "NotFound".to_string(),
                    _ => unreachable!(),
                }
            ),
        }
    }

    #[test]
    fn test_resolve_selector_module_vs_function_returns_module() {
        // Cross-tier: module (tier 2) beats function (tier 3)
        use super::{SymbolSelectorMatch, resolve_symbol_selector};
        let mod_sym = SymbolRecord {
            kind: SymbolKind::Module,
            line_range: (0, 50),
            ..make_symbol("utils")
        };
        let fn_sym = SymbolRecord {
            kind: SymbolKind::Function,
            line_range: (10, 20),
            ..make_symbol("utils")
        };
        let file = make_indexed_file("src/utils.py", vec![mod_sym, fn_sym], ParseStatus::Parsed);
        match resolve_symbol_selector(&file, "utils", None, None) {
            SymbolSelectorMatch::Selected(idx, sym) => {
                assert_eq!(idx, 0);
                assert_eq!(sym.kind, SymbolKind::Module);
            }
            other => panic!(
                "Expected Selected for Module, got {:?}",
                match other {
                    SymbolSelectorMatch::Ambiguous(v) => format!("Ambiguous({v:?})"),
                    SymbolSelectorMatch::NotFound => "NotFound".to_string(),
                    _ => unreachable!(),
                }
            ),
        }
    }

    #[test]
    fn test_resolve_selector_same_tier_returns_ambiguous() {
        // SYMB-03: Two functions with same name = same tier = Ambiguous
        use super::{SymbolSelectorMatch, resolve_symbol_selector};
        let fn1 = SymbolRecord {
            kind: SymbolKind::Function,
            line_range: (0, 5),
            ..make_symbol("connect")
        };
        let fn2 = SymbolRecord {
            kind: SymbolKind::Function,
            line_range: (10, 15),
            ..make_symbol("connect")
        };
        let file = make_indexed_file("src/db.rs", vec![fn1, fn2], ParseStatus::Parsed);
        match resolve_symbol_selector(&file, "connect", None, None) {
            SymbolSelectorMatch::Ambiguous(lines) => {
                assert_eq!(lines, vec![0, 10]);
            }
            _ => panic!("Expected Ambiguous for same-tier symbols"),
        }
    }

    #[test]
    fn test_resolve_selector_same_tier_class_struct_returns_ambiguous() {
        // SYMB-03: Class + Struct at tier 1 = Ambiguous
        use super::{SymbolSelectorMatch, resolve_symbol_selector};
        let class_sym = SymbolRecord {
            kind: SymbolKind::Class,
            line_range: (0, 10),
            ..make_symbol("Data")
        };
        let struct_sym = SymbolRecord {
            kind: SymbolKind::Struct,
            line_range: (20, 30),
            ..make_symbol("Data")
        };
        let file = make_indexed_file(
            "src/data.rs",
            vec![class_sym, struct_sym],
            ParseStatus::Parsed,
        );
        match resolve_symbol_selector(&file, "Data", None, None) {
            SymbolSelectorMatch::Ambiguous(lines) => {
                assert_eq!(lines, vec![0, 20]);
            }
            _ => panic!("Expected Ambiguous for two tier-1 symbols"),
        }
    }

    #[test]
    fn test_resolve_selector_explicit_kind_bypasses_tier_logic() {
        // When symbol_kind is specified, tier logic should NOT apply
        use super::{SymbolSelectorMatch, resolve_symbol_selector};
        let class_sym = SymbolRecord {
            kind: SymbolKind::Class,
            line_range: (0, 20),
            ..make_symbol("Foo")
        };
        let fn_sym = SymbolRecord {
            kind: SymbolKind::Function,
            line_range: (5, 15),
            ..make_symbol("Foo")
        };
        let file = make_indexed_file("src/Foo.cs", vec![class_sym, fn_sym], ParseStatus::Parsed);
        // Asking specifically for "fn" should return the function, not the class
        match resolve_symbol_selector(&file, "Foo", Some("fn"), None) {
            SymbolSelectorMatch::Selected(idx, sym) => {
                assert_eq!(idx, 1);
                assert_eq!(sym.kind, SymbolKind::Function);
            }
            _ => panic!("Expected Selected for explicit kind filter"),
        }
    }

    #[test]
    fn test_resolve_selector_three_way_picks_highest_tier() {
        // Class (tier 1) + Module (tier 2) + Function (tier 3) => Class wins
        use super::{SymbolSelectorMatch, resolve_symbol_selector};
        let fn_sym = SymbolRecord {
            kind: SymbolKind::Function,
            line_range: (30, 40),
            ..make_symbol("Foo")
        };
        let mod_sym = SymbolRecord {
            kind: SymbolKind::Module,
            line_range: (0, 50),
            ..make_symbol("Foo")
        };
        let class_sym = SymbolRecord {
            kind: SymbolKind::Class,
            line_range: (10, 25),
            ..make_symbol("Foo")
        };
        // Intentionally not in tier order to test sorting
        let file = make_indexed_file(
            "src/Foo.cs",
            vec![fn_sym, mod_sym, class_sym],
            ParseStatus::Parsed,
        );
        match resolve_symbol_selector(&file, "Foo", None, None) {
            SymbolSelectorMatch::Selected(idx, sym) => {
                assert_eq!(idx, 2); // class_sym is at index 2 in the vec
                assert_eq!(sym.kind, SymbolKind::Class);
            }
            other => panic!(
                "Expected Selected for Class in 3-way, got {:?}",
                match other {
                    SymbolSelectorMatch::Ambiguous(v) => format!("Ambiguous({v:?})"),
                    SymbolSelectorMatch::NotFound => "NotFound".to_string(),
                    _ => unreachable!(),
                }
            ),
        }
    }

    #[test]
    fn test_qualified_name_suffix_match() {
        // "engine::optimize" should match module path "crate::engine" + target "optimize"
        assert!(super::matches_exact_symbol_qualified_name(
            &LanguageId::Rust,
            "engine::optimize",
            "optimize",
            Some("crate::engine"),
        ));
    }

    #[test]
    fn test_qualified_name_exact_match() {
        assert!(super::matches_exact_symbol_qualified_name(
            &LanguageId::Rust,
            "crate::engine::optimize",
            "optimize",
            Some("crate::engine"),
        ));
    }

    #[test]
    fn test_qualified_name_no_false_positive_on_partial_segment() {
        // "ngine::optimize" should NOT match "crate::engine" — partial segment
        assert!(!super::matches_exact_symbol_qualified_name(
            &LanguageId::Rust,
            "ngine::optimize",
            "optimize",
            Some("crate::engine"),
        ));
    }

    #[test]
    fn test_qualified_name_deep_module_suffix() {
        // "engine::sub::func" matching "crate::engine::sub" + "func"
        assert!(super::matches_exact_symbol_qualified_name(
            &LanguageId::Rust,
            "engine::sub::func",
            "func",
            Some("crate::engine::sub"),
        ));
    }

    #[test]
    fn test_collect_exact_refs_finds_qualified_call_without_import() {
        // Simulates: optimization.rs calls engine::optimize_deterministic()
        // but has no `use engine;` import — only a fully-qualified call.
        let target_sym =
            make_symbol_with_kind_and_line("optimize_deterministic", SymbolKind::Function, 10);
        let target_file = make_file_with_refs_and_content(
            "src/engine.rs",
            LanguageId::Rust,
            "pub fn optimize_deterministic() { todo!() }\n",
            vec![],
            vec![target_sym],
        );

        // Caller file: has a Call ref with qualified_name but NO import ref for "engine"
        let call_ref = make_ref(
            "optimize_deterministic",
            Some("engine::optimize_deterministic"),
            ReferenceKind::Call,
            Some(0),
            100,
        );
        let caller_file =
            make_file_with_refs("src/ui/optimization.rs", vec![call_ref], HashMap::new());

        let index = make_index(
            vec![
                ("src/engine.rs", target_file),
                ("src/ui/optimization.rs", caller_file),
            ],
            false,
        );

        let target = index.get_file("src/engine.rs").unwrap();
        let refs = index.collect_exact_symbol_references(
            "src/engine.rs",
            target,
            &target.symbols[0],
            None,
        );

        // Should find the caller even without a `use engine` import
        assert!(
            refs.iter()
                .any(|(path, _)| *path == "src/ui/optimization.rs"),
            "Should find caller in optimization.rs, got refs from: {:?}",
            refs.iter().map(|(p, _)| p).collect::<Vec<_>>()
        );
    }

    fn matches_target_stem_reference(text: &str, stem: &str) -> bool {
        text == stem
            || text.ends_with(&format!("/{stem}"))
            || text.ends_with(&format!("::{stem}"))
            || text.ends_with(&format!(".{stem}"))
            || text.contains(&format!("/{stem}/"))
            || text.contains(&format!("::{stem}::"))
            || text.starts_with(&format!("{stem}::"))
            || text.starts_with(&format!("{stem}/"))
            || text.starts_with(&format!("{stem}."))
    }

    fn matches_target_module_reference(
        language: &LanguageId,
        text: &str,
        module_path: Option<&str>,
    ) -> bool {
        let Some(module_path) = module_path else {
            return false;
        };
        let module_sep = match language {
            LanguageId::Python => ".",
            LanguageId::JavaScript | LanguageId::TypeScript => "/",
            _ => "::",
        };
        if text == module_path || text.starts_with(&format!("{module_path}{module_sep}")) {
            return true;
        }
        if *language == LanguageId::Rust
            && let Some(tail) = module_path.strip_prefix("crate::")
        {
            return text == tail
                || text.ends_with(&format!("::{tail}"))
                || text.contains(&format!("::{tail}::"));
        }
        false
    }

    #[test]
    fn matches_target_matchers_agree_with_allocating_reference() {
        let atoms = [
            "",
            "a",
            "ab",
            "b",
            "db",
            "mod",
            "index",
            "live_index",
            "crate",
            "pkg",
            "sub",
            "x",
        ];
        let seps = ["", "/", "::", ".", ":"];
        let mut texts: Vec<String> = vec![
            "a/a/a/".into(),
            ":::x::".into(),
            "x::::".into(),
            "::::".into(),
            "//".into(),
            "/".into(),
            "a.a.a.".into(),
            "src/utils/index/x".into(),
            "pkg.sub.mod.Thing".into(),
            "crate::a::b::c".into(),
        ];
        for a in atoms {
            for s1 in seps {
                for b in atoms {
                    texts.push(format!("{a}{s1}{b}"));
                    for s2 in seps {
                        for c in atoms {
                            texts.push(format!("{a}{s1}{b}{s2}{c}"));
                        }
                    }
                }
            }
        }
        texts.sort();
        texts.dedup();
        let mut stems: Vec<&str> = atoms.to_vec();
        stems.extend(["a/a", "a::a", "a.a", "index.test", "::", "/"]);
        let module_paths = [
            None,
            Some(""),
            Some("a"),
            Some("db"),
            Some("crate::"),
            Some("crate::a"),
            Some("crate::a::b"),
            Some("crate::live_index"),
            Some("pkg.sub.mod"),
            Some("src/utils/index"),
            Some("live_index"),
        ];
        let languages = [
            LanguageId::Rust,
            LanguageId::Python,
            LanguageId::TypeScript,
            LanguageId::JavaScript,
            LanguageId::Go,
        ];
        for text in &texts {
            for stem in &stems {
                assert_eq!(
                    super::matches_target_stem(text, stem),
                    matches_target_stem_reference(text, stem),
                    "stem text={text:?} stem={stem:?}"
                );
            }
            for module_path in module_paths {
                for language in &languages {
                    assert_eq!(
                        super::matches_target_module(language, text, module_path),
                        matches_target_module_reference(language, text, module_path),
                        "module text={text:?} module_path={module_path:?} language={language:?}"
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod batch_dependents_tests {
    use super::{take_dependent_files_scanned, take_dependent_index_builds};
    use crate::live_index::store::{LiveIndex, with_serial_oracle};
    use std::fs;
    use std::path::Path;
    use tempfile::TempDir;

    const FIXTURE: &[(&str, &str)] = &[
        (
            "Cargo.toml",
            "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\n",
        ),
        (
            "src/lib.rs",
            "pub mod api;\npub mod db;\npub mod facade;\npub mod user;\npub use db::Pool;\n",
        ),
        (
            "src/db.rs",
            "pub struct Pool;\n\npub fn connect() -> Pool {\n    Pool\n}\n",
        ),
        (
            "src/api/mod.rs",
            "pub mod handlers;\nuse crate::db::connect;\n\npub fn serve() {\n    connect();\n}\n",
        ),
        (
            "src/api/handlers.rs",
            "use super::serve;\nuse crate::Pool;\n\npub fn handle(pool: &Pool) {\n    serve();\n    crate::db::connect();\n    self::helper();\n}\n\nfn helper() {}\n",
        ),
        ("src/facade.rs", "pub use crate::api::handlers::handle;\n"),
        (
            "src/user.rs",
            "use crate::facade::handle;\nuse crate::db::Pool;\n\npub struct User;\n\npub fn run(pool: &Pool) {\n    handle(pool);\n}\n",
        ),
        ("launcher/src/gguf.rs", "pub struct Gguf;\n"),
        ("py/gguf.py", "class Gguf:\n    pass\n"),
        ("py/pkg/__init__.py", "from .core import Engine\n"),
        (
            "py/pkg/core.py",
            "class Engine:\n    def run(self):\n        pass\n",
        ),
        ("py/pkg/sub/__init__.py", ""),
        (
            "py/pkg/sub/consumer.py",
            "from ..core import Engine\nfrom ....outside import nothing\nimport pkg.core\nimport gguf\n\nengine = Engine()\npkg.core.Engine().run()\n",
        ),
        (
            "web/src/user.service.ts",
            "export class UserService {\n  find(): string {\n    return '';\n  }\n}\n\nexport interface UserRecord {\n  id: string;\n}\n",
        ),
        ("web/src/index.ts", "export * from './user.service';\n"),
        (
            "web/src/app.ts",
            "import { UserService, UserRecord } from './user.service';\nimport * as all from '.';\n\nconst service = new UserService();\nconst record: UserRecord = { id: service.find() };\nexport const keep = [all, record];\n",
        ),
        (
            "web/src/legacy.js",
            "const { UserService } = require('./user.service');\nmodule.exports = new UserService();\n",
        ),
        (
            "web/src/deep.ts",
            "import { UserService } from '../../a/b/c/d/e/f/g/h/i/j/k/l/m/n/o/p/q/r/s/t/u/v/w/x/y/z/aa/bb/cc/dd/ee/ff/gg/user.service';\nexport const deep = new UserService();\n",
        ),
        (
            "cs/Core/IStore.cs",
            "namespace Acme.Core\n{\n    public interface IStore\n    {\n        void Put();\n    }\n}\n",
        ),
        (
            "cs/Core/Store.cs",
            "namespace Acme.Core\n{\n    public class Store : IStore\n    {\n        public void Put() {}\n    }\n}\n",
        ),
        (
            "cs/App/Program.cs",
            "using Acme.Core;\n\nnamespace Acme.App\n{\n    class Program\n    {\n        IStore store;\n        void Main() { store.Put(); }\n    }\n}\n",
        ),
        (
            "java/com/acme/storage/MinioService.java",
            "package com.acme.storage;\n\npublic class MinioService {\n    public void put() {}\n}\n",
        ),
        (
            "java/com/acme/storage/Peer.java",
            "package com.acme.storage;\n\nclass Peer {\n    MinioService service;\n}\n",
        ),
        (
            "java/com/acme/app/App.java",
            "package com.acme.app;\n\nimport com.acme.storage.MinioService;\n\npublic class App {\n    MinioService service;\n}\n",
        ),
        (
            "java/com/acme/app/Star.java",
            "package com.acme.app;\n\nimport com.acme.storage.*;\n\nclass Star {\n    MinioService service;\n}\n",
        ),
        (
            "go/store/store.go",
            "package store\n\ntype Store struct{}\n\nfunc Open() *Store {\n    return &Store{}\n}\n",
        ),
        (
            "go/app/main.go",
            "package main\n\nimport \"example.com/fixture/go/store\"\n\nfunc main() {\n    s := store.Open()\n    _ = s\n}\n",
        ),
        (
            "php/Models/User.php",
            "<?php\nnamespace App\\Models;\n\nclass User\n{\n}\n",
        ),
        (
            "php/Http/Controller.php",
            "<?php\nnamespace App\\Http;\n\nuse App\\Models\\User;\n\nclass Controller\n{\n    public function show(): User\n    {\n        return new User();\n    }\n}\n",
        ),
        ("docs/notes.md", "# Notes\n"),
    ];

    fn write_fixture(root: &Path, files: &[(&str, &str)]) {
        for (relative, content) in files {
            let path = root.join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
    }

    fn assert_batch_matches_per_file(index: &LiveIndex) -> usize {
        let mut paths: Vec<&str> = index.files.keys().map(String::as_str).collect();
        paths.sort_unstable();
        let batch = index.find_dependents_for_files(&paths);
        assert_eq!(batch.len(), paths.len());
        let mut targets_with_dependents = 0;
        for (path, batched) in paths.iter().zip(&batch) {
            let per_file = index.find_dependents_for_file(path);
            assert_eq!(batched, &per_file, "dependents of {path}");
            if !per_file.is_empty() {
                targets_with_dependents += 1;
            }
        }
        targets_with_dependents
    }

    #[test]
    fn batch_dependents_equal_per_file_dependents_on_mixed_fixture() {
        let root = TempDir::new().unwrap();
        write_fixture(root.path(), FIXTURE);
        let shared = LiveIndex::load(root.path()).unwrap();
        let index = shared.read();

        let parallel = assert_batch_matches_per_file(&index);
        let serial = with_serial_oracle(|| assert_batch_matches_per_file(&index));

        assert_eq!(parallel, serial);
        assert!(parallel >= 8, "fixture exercised only {parallel} targets");
        for (target, importer) in [
            ("src/db.rs", "src/user.rs"),
            ("src/api/handlers.rs", "src/user.rs"),
            ("py/pkg/core.py", "py/pkg/sub/consumer.py"),
            ("web/src/user.service.ts", "web/src/app.ts"),
            ("cs/Core/IStore.cs", "cs/App/Program.cs"),
            (
                "java/com/acme/storage/MinioService.java",
                "java/com/acme/app/App.java",
            ),
            ("go/store/store.go", "go/app/main.go"),
        ] {
            let dependents = index.find_dependents_for_file(target);
            assert!(
                dependents.iter().any(|(path, _)| *path == importer),
                "{importer} should depend on {target}: {dependents:?}"
            );
        }
    }

    #[test]
    fn batch_dependents_scan_fewer_files_than_per_file_dependents() {
        let root = TempDir::new().unwrap();
        write_fixture(root.path(), FIXTURE);
        let shared = LiveIndex::load(root.path()).unwrap();
        let index = shared.read();
        let mut paths: Vec<&str> = index.files.keys().map(String::as_str).collect();
        paths.sort_unstable();

        take_dependent_files_scanned();
        let batch = with_serial_oracle(|| index.find_dependents_for_files(&paths));
        let batch_scanned = take_dependent_files_scanned();
        let per_file: Vec<_> = paths
            .iter()
            .map(|path| index.find_dependents_for_file(path))
            .collect();
        let per_file_scanned = take_dependent_files_scanned();

        assert_eq!(batch, per_file);
        assert_eq!(per_file_scanned, paths.len() * index.files.len());
        assert!(
            batch_scanned * 4 < per_file_scanned,
            "batch scanned {batch_scanned} of {per_file_scanned}"
        );
    }

    #[test]
    fn batch_dependents_build_no_index_for_fewer_than_two_targets() {
        let root = TempDir::new().unwrap();
        write_fixture(root.path(), FIXTURE);
        let shared = LiveIndex::load(root.path()).unwrap();
        let index = shared.read();
        take_dependent_index_builds();
        take_dependent_files_scanned();

        let none = with_serial_oracle(|| index.find_dependents_for_files(&[]));
        assert!(none.is_empty());
        assert_eq!(take_dependent_index_builds(), 0);
        assert_eq!(take_dependent_files_scanned(), 0);

        let one = with_serial_oracle(|| index.find_dependents_for_files(&["src/db.rs"]));
        assert_eq!(one, vec![index.find_dependents_for_file("src/db.rs")]);
        assert!(!one[0].is_empty());
        assert_eq!(take_dependent_index_builds(), 0);

        let two = with_serial_oracle(|| {
            index.find_dependents_for_files(&["src/db.rs", "web/src/user.service.ts"])
        });
        assert_eq!(two.len(), 2);
        assert_eq!(take_dependent_index_builds(), 1);
    }

    #[test]
    fn batch_dependents_scan_nothing_when_no_file_refers_to_another() {
        let root = TempDir::new().unwrap();
        let files: Vec<(String, String)> = (0..20)
            .map(|index| {
                (
                    format!("src/module_{index}.rs"),
                    format!("pub struct Item{index};\n"),
                )
            })
            .collect();
        let borrowed: Vec<(&str, &str)> = files
            .iter()
            .map(|(path, content)| (path.as_str(), content.as_str()))
            .collect();
        write_fixture(root.path(), &borrowed);
        let shared = LiveIndex::load(root.path()).unwrap();
        let index = shared.read();
        let paths: Vec<&str> = index.files.keys().map(String::as_str).collect();

        take_dependent_files_scanned();
        let batch = with_serial_oracle(|| index.find_dependents_for_files(&paths));

        assert_eq!(take_dependent_files_scanned(), 0);
        assert!(batch.iter().all(Vec::is_empty));
    }

    #[test]
    #[ignore]
    fn batch_dependents_equal_per_file_dependents_on_this_repository_and_env_repos() {
        let mut roots = vec![std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))];
        if let Ok(raw) = std::env::var("SYMFORGE_DEPENDENTS_PARITY_REPOS") {
            roots.extend(
                raw.split(';')
                    .map(str::trim)
                    .filter(|entry| !entry.is_empty())
                    .map(std::path::PathBuf::from),
            );
        }
        for root in roots {
            let shared = LiveIndex::load(&root).unwrap();
            let index = shared.read();
            for file in index.files.values() {
                let names: std::collections::HashSet<&str> = file
                    .symbols
                    .iter()
                    .map(|symbol| symbol.name.as_str())
                    .collect();
                let per_name: std::collections::HashSet<String> = names
                    .iter()
                    .filter(|name| LiveIndex::has_pub_symbol(file, name))
                    .map(|name| name.to_string())
                    .collect();
                if matches!(
                    file.language,
                    crate::domain::LanguageId::JavaScript | crate::domain::LanguageId::TypeScript
                ) {
                    assert_eq!(
                        LiveIndex::exported_symbol_names(file, &names),
                        per_name,
                        "{}",
                        file.relative_path
                    );
                }
            }
            let started = std::time::Instant::now();
            let with_dependents = assert_batch_matches_per_file(&index);
            eprintln!(
                "{}: {} files, {with_dependents} with dependents, parity checked in {:?}",
                root.display(),
                index.files.len(),
                started.elapsed()
            );
            assert!(with_dependents > 0, "{}", root.display());
        }
    }
}

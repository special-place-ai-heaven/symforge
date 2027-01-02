//! Whether a rename hit leads to the renamed symbol: the file's import bindings
//! are resolved to full paths and compared with the target's own path. A path
//! that cannot be resolved does not lead there.

use crate::domain::index::{LanguageId, SymbolKind, SymbolRecord};
use crate::live_index::LiveIndex;
use crate::live_index::store::IndexedFile;

type Segments = Vec<String>;

/// One name an import statement brings in. `local: None` is a wildcard.
struct Binding {
    local: Option<String>,
    source: String,
    path: Option<Segments>,
    /// Written from this project's own root or directory.
    relative: bool,
}

pub(super) struct Import {
    span: (usize, usize),
    reexports: bool,
    bindings: Vec<Binding>,
}

struct Reexport {
    module: Segments,
    local: Option<String>,
    to: Segments,
}

pub(super) struct Target {
    name: String,
    /// Module, package or namespace, then every enclosing type.
    scope: Segments,
    /// The type the target is a member of.
    container: Option<String>,
    container_is_unique: bool,
    crates: Vec<String>,
    reexports: Vec<Reexport>,
    /// The quoted import path of a Go target's package, from its `go.mod`.
    go_import: Option<String>,
    sole_definition: bool,
}

impl Target {
    pub(super) fn new(
        live: &LiveIndex,
        file: &IndexedFile,
        sym: &SymbolRecord,
        path: &str,
    ) -> Self {
        let crates: Vec<String> = live
            .files
            .iter()
            .filter(|(path, _)| path.ends_with("Cargo.toml"))
            .flat_map(|(_, manifest)| {
                String::from_utf8_lossy(&manifest.content)
                    .lines()
                    .filter_map(|line| line.trim().strip_prefix("name"))
                    .filter_map(|rest| rest.trim_start().strip_prefix('='))
                    .map(|name| name.trim().trim_matches('"').replace('-', "_"))
                    .collect::<Vec<_>>()
            })
            .collect();

        let mut scope = module_path(file, path);
        scope.extend(enclosing_names(file, sym.byte_range.0 as usize, Some(sym)));
        let mut container = enclosing_type(file, sym.byte_range.0 as usize, Some(sym));
        if file.language == LanguageId::Go && sym.kind == SymbolKind::Method {
            container = crate::live_index::enclosing_container_type(file, sym).map(|(ty, _)| ty);
            scope.extend(container.clone());
        }
        let container_is_unique = container.as_ref().is_some_and(|ty| {
            live.files
                .values()
                .flat_map(|file| file.symbols.iter())
                .filter(|sym| is_type(sym.kind) && &sym.name == ty)
                .count()
                == 1
        });

        let mut reexports = Vec::new();
        for (path, other) in live.files.iter() {
            let package_init = path.ends_with("__init__.py");
            let module = module_path(other, path);
            for import in imports(other, path) {
                if !(import.reexports || package_init) {
                    continue;
                }
                for binding in import.bindings {
                    if let Some(to) = binding.path {
                        let mut to = anchor(other.language, &module, &crates, to);
                        // A Rust path without `crate` starts at the current module.
                        if other.language == LanguageId::Rust
                            && to.first().is_some_and(|head| head != "crate")
                        {
                            to = module.iter().cloned().chain(to).collect();
                        }
                        reexports.push(Reexport {
                            module: module.clone(),
                            local: binding.local,
                            to,
                        });
                    }
                }
            }
        }

        let go_import = (file.language == LanguageId::Go)
            .then(|| go_import_path(live, path))
            .flatten();

        let sole_definition = live
            .files
            .values()
            .flat_map(|file| file.symbols.iter())
            .filter(|other| other.name == sym.name)
            .count()
            == 1;

        Self {
            sole_definition,
            go_import,
            name: sym.name.clone(),
            scope,
            container,
            container_is_unique,
            crates,
            reexports,
        }
    }

    /// Whether the occurrence of the name at `start` is the target.
    pub(super) fn is_reached(
        &self,
        file: &IndexedFile,
        imports: &[Import],
        path: &str,
        start: usize,
    ) -> bool {
        let mut module = module_path(file, path);
        module.extend(
            enclosing_names(file, start, None)
                .into_iter()
                .filter(|_| file.language == LanguageId::Rust),
        );
        let globs: Vec<&Segments> = imports
            .iter()
            .flat_map(|import| import.bindings.iter())
            .filter(|binding| binding.local.is_none())
            .filter_map(|binding| binding.path.as_ref())
            .collect();
        let named = |binding: &Binding, rest: &[String]| -> bool {
            if self.sole_definition && binding.relative {
                return true;
            }
            let Some(base) = &binding.path else {
                return false;
            };
            let mut full = base.clone();
            full.extend_from_slice(rest);
            self.leads(file.language, &module, &globs, full, true)
        };

        // The name inside an import statement carries that binding's verdict.
        if let Some(import) = imports
            .iter()
            .find(|import| import.span.0 <= start && start < import.span.1)
        {
            let mine: Vec<&Binding> = import
                .bindings
                .iter()
                .filter(|binding| binding.source == self.name)
                .collect();
            if !mine.is_empty() {
                return mine.iter().all(|binding| named(binding, &[]));
            }
        }

        let Some((chain, by_path)) = super::rename::qualifier_chain(file, start) else {
            // Another Go package's bare name can only come from a dot import.
            if file.language == LanguageId::Go
                && !globs.is_empty()
                && module.first() != self.scope.first()
            {
                let full = vec![self.name.clone()];
                return self.leads(file.language, &module, &globs, full, false);
            }
            return bound(imports, &self.name)
                .iter()
                .all(|binding| named(binding, &[]));
        };
        let head = chain[0].as_str();
        let mut rest = chain[1..].to_vec();
        rest.push(self.name.clone());

        if chain.len() == 1
            && matches!(head, "self" | "this" | "cls" | "$this" | "static" | "Self")
            && self.container.is_some()
            && enclosing_type(file, start, None) == self.container
        {
            return true;
        }
        if self.sole_definition
            && by_path
            && file.language == LanguageId::Rust
            && matches!(head, "crate" | "self" | "super")
        {
            return true;
        }
        // In these languages `.` and `->` follow a value, never a module.
        let module_like = by_path
            || !matches!(
                file.language,
                LanguageId::Rust | LanguageId::C | LanguageId::Cpp | LanguageId::Php
            );
        let bindings = bound(imports, head);
        if module_like && !bindings.is_empty() {
            return bindings.iter().all(|binding| named(binding, &rest));
        }
        let mut full = chain.clone();
        full.push(self.name.clone());
        // Python, JavaScript and Go reach another module only through an import.
        let absolute = !matches!(
            file.language,
            LanguageId::Python | LanguageId::JavaScript | LanguageId::TypeScript | LanguageId::Go
        );
        if module_like && self.leads(file.language, &module, &globs, full, absolute) {
            return true;
        }
        // A receiver or a type that no import binds.
        let Some(container) = &self.container else {
            return false;
        };
        chain.len() == 1
            && ((by_path && head == container && self.container_is_unique)
                || declared_as(file, start, head, container))
    }

    fn leads(
        &self,
        language: LanguageId,
        module: &[String],
        globs: &[&Segments],
        full: Segments,
        absolute: bool,
    ) -> bool {
        let mut candidates = Vec::new();
        if absolute {
            candidates.push(anchor(language, module, &self.crates, full.clone()));
        }
        let mut bases: Vec<Segments> = vec![module.to_vec()];
        if matches!(
            language,
            LanguageId::CSharp | LanguageId::Cpp | LanguageId::Php
        ) {
            bases.extend((0..module.len()).map(|len| module[..len].to_vec()));
        }
        bases.extend(globs.iter().map(|glob| (*glob).clone()));
        candidates.extend(bases.into_iter().map(|mut base| {
            base.extend_from_slice(&full);
            base
        }));
        candidates
            .into_iter()
            .any(|candidate| self.matches(&candidate, 0))
    }

    fn matches(&self, path: &[String], depth: usize) -> bool {
        if path.split_last().is_some_and(|(name, scope)| {
            name == &self.name
                && (scope == self.scope.as_slice()
                    || (self.go_import.is_some()
                        && scope.first() == self.go_import.as_ref()
                        && scope.get(1..) == self.scope.get(1..)))
        }) {
            return true;
        }
        depth < 4
            && self.reexports.iter().any(|reexport| {
                let Some(rest) = path.strip_prefix(reexport.module.as_slice()) else {
                    return false;
                };
                let tail = match (&reexport.local, rest.split_first()) {
                    (Some(local), Some((first, tail))) if local == first => tail,
                    (None, Some(_)) => rest,
                    _ => return false,
                };
                let mut next = reexport.to.clone();
                next.extend_from_slice(tail);
                self.matches(&next, depth + 1)
            })
    }
}

/// Where `file`'s imports name `name` itself. Grouped imports are not indexed
/// per name, and missing one would leave the file half renamed.
pub(super) fn import_sites(file: &IndexedFile, path: &str, name: &str) -> Vec<(u32, u32)> {
    let mut sites = Vec::new();
    for import in imports(file, path) {
        if !import.bindings.iter().any(|binding| binding.source == name) {
            continue;
        }
        let Some(text) = file
            .content
            .get(import.span.0..import.span.1)
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
        else {
            continue;
        };
        let word = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
        for (at, _) in text.match_indices(name) {
            let before = &text[..at];
            let after = &text[at + name.len()..];
            // Not part of a longer word, an alias, or a module on the way.
            if !before.ends_with(word)
                && !after.starts_with(word)
                && !before.ends_with("as ")
                && !before.ends_with("from ")
                && !after.starts_with(['.', ':', '/'])
            {
                let start = (import.span.0 + at) as u32;
                sites.push((start, start + name.len() as u32));
            }
        }
    }
    sites
}

/// The imports that bind `local`.
fn bound<'a>(imports: &'a [Import], local: &str) -> Vec<&'a Binding> {
    imports
        .iter()
        .flat_map(|import| import.bindings.iter())
        .filter(|binding| binding.local.as_deref() == Some(local))
        .collect()
}

/// The nearest `go.mod` at or above the file's directory decides the package's
/// import path. One that cannot be read proves nothing.
fn go_import_path(live: &LiveIndex, path: &str) -> Option<String> {
    let root = dunce::canonicalize(live.indexed_root.as_deref()?).ok()?;
    let dir = path.rsplit_once('/').map_or("", |(dir, _)| dir);
    let mut module_dir = dir;
    let full = loop {
        let manifest = if module_dir.is_empty() {
            "go.mod".to_string()
        } else {
            format!("{module_dir}/go.mod")
        };
        let full = root.join(&manifest);
        if full.exists() {
            break full;
        }
        if module_dir.is_empty() {
            return None;
        }
        module_dir = module_dir.rsplit_once('/').map_or("", |(up, _)| up);
    };
    let full = dunce::canonicalize(full).ok()?;
    let size = std::fs::metadata(&full).ok()?.len();
    if !full.starts_with(&root) || crate::knowledge::exceeds_scan_limit(size as usize) {
        return None;
    }
    let bytes = std::fs::read(&full).ok()?;
    let module = std::str::from_utf8(&bytes)
        .ok()?
        .lines()
        .find_map(|line| line.trim().strip_prefix("module "))?
        .split_whitespace()
        .next()?
        .trim_matches('"');
    let below = dir.strip_prefix(module_dir)?.trim_start_matches('/');
    Some(if below.is_empty() {
        format!("\"{module}\"")
    } else {
        format!("\"{module}/{below}\"")
    })
}

/// Resolve Rust's `crate`/`self`/`super` and a workspace crate's own name.
fn anchor(
    language: LanguageId,
    module: &[String],
    crates: &[String],
    mut path: Segments,
) -> Segments {
    if language != LanguageId::Rust {
        return path;
    }
    let Some(head) = path.first().cloned() else {
        return path;
    };
    if crates.contains(&head) {
        path[0] = "crate".to_string();
    } else if head == "self" || head == "super" {
        let mut base = module.to_vec();
        let mut rest = path.as_slice();
        while let Some((first, tail)) = rest.split_first() {
            match first.as_str() {
                "self" => {}
                "super" => {
                    base.pop();
                }
                _ => break,
            }
            rest = tail;
        }
        base.extend_from_slice(rest);
        return base;
    }
    path
}

fn split(text: &str) -> Segments {
    text.split([':', '.', '\\', '/'])
        .map(str::trim)
        .filter(|segment| !segment.is_empty())
        .map(str::to_string)
        .collect()
}

/// The path other files use for `file`'s top level.
fn module_path(file: &IndexedFile, path: &str) -> Segments {
    let declared = |keyword: &str| -> Segments {
        String::from_utf8_lossy(&file.content)
            .lines()
            .find_map(|line| line.trim().strip_prefix(keyword))
            .map(|rest| split(rest.trim_end_matches([';', '{', ' '])))
            .unwrap_or_default()
    };
    let mut segments: Segments = path.split('/').map(str::to_string).collect();
    if let Some(last) = segments.last_mut()
        && let Some((stem, _)) = last.rsplit_once('.')
    {
        *last = stem.to_string();
    }
    match file.language {
        LanguageId::Rust => crate::live_index::resolve_module_path(path, &file.language)
            .map(|module| split(&module))
            .unwrap_or_else(|| segments.split_off(segments.len().saturating_sub(1))),
        LanguageId::Python => {
            segments.retain(|segment| segment != "__init__");
            if segments.first().is_some_and(|first| first == "src") {
                segments.remove(0);
            }
            segments
        }
        LanguageId::JavaScript | LanguageId::TypeScript => {
            if segments.last().is_some_and(|last| last == "index") {
                segments.pop();
            }
            segments
        }
        LanguageId::Go => {
            segments.pop();
            vec![segments.join("/")]
        }
        LanguageId::Java | LanguageId::Kotlin => declared("package "),
        LanguageId::CSharp | LanguageId::Php => declared("namespace "),
        LanguageId::C | LanguageId::Cpp => Vec::new(),
        _ => segments,
    }
}

fn is_type(kind: SymbolKind) -> bool {
    matches!(
        kind,
        SymbolKind::Class
            | SymbolKind::Struct
            | SymbolKind::Enum
            | SymbolKind::Interface
            | SymbolKind::Trait
    )
}

fn enclosing<'a>(
    file: &'a IndexedFile,
    offset: usize,
    of: Option<&SymbolRecord>,
) -> Vec<&'a SymbolRecord> {
    let mut outer: Vec<&SymbolRecord> = file
        .symbols
        .iter()
        .filter(|symbol| {
            (symbol.byte_range.0 as usize) <= offset
                && offset < symbol.byte_range.1 as usize
                && of.is_none_or(|of| symbol.byte_range != of.byte_range)
        })
        .collect();
    outer.sort_by_key(|symbol| symbol.byte_range.0);
    outer
}

/// `impl Trait for Type<T>` names `Type`.
fn type_name(symbol: &SymbolRecord) -> String {
    let name = symbol.name.split('<').next().unwrap_or_default();
    name.split_whitespace()
        .next_back()
        .unwrap_or_default()
        .to_string()
}

fn enclosing_names(file: &IndexedFile, offset: usize, of: Option<&SymbolRecord>) -> Segments {
    // Java, C# and PHP take their namespace from its declaration instead.
    let declared = matches!(
        file.language,
        LanguageId::Java | LanguageId::CSharp | LanguageId::Php
    );
    enclosing(file, offset, of)
        .into_iter()
        .filter(|symbol| {
            is_type(symbol.kind)
                || symbol.kind == SymbolKind::Impl
                || (symbol.kind == SymbolKind::Module && !declared)
        })
        .map(type_name)
        .collect()
}

fn enclosing_type(file: &IndexedFile, offset: usize, of: Option<&SymbolRecord>) -> Option<String> {
    enclosing(file, offset, of)
        .into_iter()
        .rev()
        .find(|symbol| is_type(symbol.kind) || symbol.kind == SymbolKind::Impl)
        .map(type_name)
}

/// Whether the function around `offset` declares `variable` with type `ty`.
fn declared_as(file: &IndexedFile, offset: usize, variable: &str, ty: &str) -> bool {
    let Some(symbol) = enclosing(file, offset, None).pop() else {
        return false;
    };
    let range = symbol.byte_range.0 as usize..symbol.byte_range.1 as usize;
    let Some(text) = file
        .content
        .get(range)
        .and_then(|bytes| std::str::from_utf8(bytes).ok())
    else {
        return false;
    };
    let word = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
    !variable.is_empty()
        && text.match_indices(variable).any(|(at, _)| {
            let before = &text[..at];
            let after = &text[at + variable.len()..];
            if before.ends_with(word) || after.starts_with(word) {
                return false;
            }
            // `x: &Ty`, `x *Ty`, `x = new Ty(`, `x := &Ty{`, then `Ty x`.
            let mut value = after.trim_start_matches([' ', ':', '=', '&', '*']);
            for keyword in ["mut ", "new "] {
                value = value.strip_prefix(keyword).unwrap_or(value);
            }
            let follows = value
                .strip_prefix(ty)
                .is_some_and(|rest| !rest.starts_with(word) && !rest.starts_with(['.', ':']));
            let precedes = before
                .trim_end_matches([' ', '*', '&'])
                .strip_suffix(ty)
                .is_some_and(|rest| !rest.ends_with(word) && !rest.ends_with('.'));
            follows || precedes
        })
}

/// Every import statement of `file`, possibly spread over several lines.
pub(super) fn imports(file: &IndexedFile, path: &str) -> Vec<Import> {
    let language = file.language;
    let Ok(content) = std::str::from_utf8(&file.content) else {
        return Vec::new();
    };
    let terminated = matches!(
        language,
        LanguageId::Rust | LanguageId::Java | LanguageId::CSharp | LanguageId::Php
    );
    let mut imports = Vec::new();
    let mut offset = 0;
    let mut open: Option<(usize, String)> = None;
    for line in content.split_inclusive('\n') {
        let start = offset;
        offset += line.len();
        let mut code = line.split(" //").next().unwrap_or_default().trim();
        if language == LanguageId::Python {
            code = code.split('#').next().unwrap_or_default().trim();
        }
        if open.is_none() && !starts_import(language, code) {
            continue;
        }
        let (from, mut statement) = open.take().unwrap_or((start, String::new()));
        statement.push_str(code);
        // Go lists one package per line, so the line break separates them.
        statement.push(if language == LanguageId::Go {
            '\n'
        } else {
            ' '
        });
        let count = |set: [char; 3]| statement.chars().filter(|c| set.contains(c)).count();
        let unbalanced = count(['{', '(', '[']) > count(['}', ')', ']']);
        let unfinished = unbalanced || (terminated && !code.ends_with(';'));
        if unfinished && statement.len() < 4096 {
            open = Some((from, statement));
            continue;
        }
        let bindings = parse_import(language, path, statement.trim().trim_end_matches(';'));
        imports.push(Import {
            span: (from, offset),
            reexports: statement.starts_with("pub use ")
                || (statement.starts_with("export ") && statement.contains(" from ")),
            bindings,
        });
    }
    imports
}

fn starts_import(language: LanguageId, line: &str) -> bool {
    let starts = |prefixes: &[&str]| prefixes.iter().any(|prefix| line.starts_with(prefix));
    match language {
        LanguageId::Rust => starts(&["use ", "pub use ", "pub(crate) use ", "pub(super) use "]),
        LanguageId::Python => starts(&["import ", "from "]),
        LanguageId::JavaScript | LanguageId::TypeScript => {
            starts(&["import ", "export {", "export *", "export type {"])
                || (starts(&["const ", "let ", "var "]) && line.contains("require("))
        }
        LanguageId::Java | LanguageId::Kotlin => starts(&["import "]),
        LanguageId::Go => starts(&["import ", "import("]),
        LanguageId::CSharp => {
            starts(&["using ", "global using "]) && !line.contains('(') && line.ends_with(';')
        }
        LanguageId::Php => starts(&["use "]),
        _ => false,
    }
}

fn binding(local: Option<&str>, path: Segments) -> Binding {
    let source = path.last().cloned().unwrap_or_default();
    Binding {
        relative: path
            .first()
            .is_some_and(|head| matches!(head.as_str(), "crate" | "self" | "super")),
        local: local.map(str::to_string),
        source,
        path: Some(path),
    }
}

/// `a::{b, c as d}`, `a.b.*`, `Alias = A.B`.
fn tree(prefix: &[String], text: &str, out: &mut Vec<Binding>) {
    let text = text.trim();
    if let Some((head, group)) = text.split_once('{') {
        let mut base = prefix.to_vec();
        base.extend(split(head));
        let group = group.rsplit_once('}').map_or(group, |(inner, _)| inner);
        let (mut depth, mut from) = (0usize, 0);
        for (at, c) in group.char_indices() {
            match c {
                '{' => depth += 1,
                '}' => depth = depth.saturating_sub(1),
                ',' if depth == 0 => {
                    tree(&base, &group[from..at], out);
                    from = at + 1;
                }
                _ => {}
            }
        }
        tree(&base, &group[from..], out);
        return;
    }
    if text.is_empty() {
        return;
    }
    let (target, alias) = match text.split_once(" as ") {
        Some((target, alias)) => (target, Some(alias.trim())),
        None => match text.split_once('=') {
            Some((alias, target)) => (target, Some(alias.trim())),
            None => (text, None),
        },
    };
    let mut path = prefix.to_vec();
    path.extend(split(target));
    match path.last().map(String::as_str) {
        Some("*") => {
            path.pop();
            out.push(binding(None, path));
        }
        Some("self") if path.len() > 1 => {
            path.pop();
            let local = alias
                .or(path.last().map(String::as_str))
                .map(str::to_string);
            out.push(binding(local.as_deref(), path));
        }
        Some(last) => {
            let local = alias.unwrap_or(last).to_string();
            out.push(binding(Some(&local), path));
        }
        None => {}
    }
}

fn parse_import(language: LanguageId, path: &str, statement: &str) -> Vec<Binding> {
    let mut out = Vec::new();
    match language {
        LanguageId::Rust | LanguageId::Php => {
            if let Some((_, rest)) = statement.split_once("use ") {
                tree(&[], rest, &mut out);
            }
        }
        LanguageId::Java | LanguageId::Kotlin => {
            let rest = statement.trim_start_matches("import ").trim();
            tree(&[], rest.trim_start_matches("static "), &mut out);
        }
        LanguageId::CSharp => {
            if let Some((_, rest)) = statement.split_once("using ") {
                let rest = rest.trim_start_matches("static ");
                tree(&[], rest, &mut out);
                // A plain `using A.B;` opens the namespace.
                if !rest.contains('=') {
                    out.extend(
                        out.first()
                            .and_then(|b| b.path.clone())
                            .map(|path| Binding {
                                local: None,
                                source: String::new(),
                                relative: false,
                                path: Some(path),
                            }),
                    );
                    out.retain(|binding| binding.local.is_none());
                }
            }
        }
        LanguageId::Python => parse_python(path, statement, &mut out),
        LanguageId::JavaScript | LanguageId::TypeScript => {
            parse_script(path, statement, &mut out);
        }
        LanguageId::Go => {
            let body = statement
                .trim_start_matches("import")
                .replace(['(', ')'], "\n");
            for line in body.split(['\n', ';']) {
                let mut parts = line.split_whitespace();
                let (first, second) = (parts.next(), parts.next());
                let Some(spec) = second.or(first) else {
                    continue;
                };
                let spec = spec.trim_matches('"');
                // `m/v2` is package `m`, `gopkg.in/yaml.v3` is `yaml`.
                let last = spec
                    .rsplit('/')
                    .find(|part| {
                        !part
                            .strip_prefix('v')
                            .is_some_and(|n| n.parse::<u32>().is_ok())
                    })
                    .unwrap_or_default();
                let package = last.split('.').next().unwrap_or_default().to_string();
                let local = second.and(first).unwrap_or(&package);
                out.push(Binding {
                    local: (local != ".").then(|| local.to_string()),
                    source: package.clone(),
                    relative: false,
                    path: Some(vec![format!("\"{spec}\"")]),
                });
            }
        }
        _ => {}
    }
    out
}

fn parse_python(path: &str, statement: &str, out: &mut Vec<Binding>) {
    let items = |list: &str| -> Vec<(String, Option<String>)> {
        list.replace(['(', ')', '\\'], " ")
            .split(',')
            .filter_map(|item| {
                let mut words = item.split_whitespace();
                let name = words.next()?.to_string();
                Some((name, words.nth(1).map(str::to_string)))
            })
            .collect()
    };
    if let Some(list) = statement.strip_prefix("import ") {
        for (module, alias) in items(list) {
            let segments = split(&module);
            match alias {
                Some(alias) => out.push(binding(Some(&alias), segments)),
                // `import a.b` binds `a`.
                None => {
                    if let Some(first) = segments.first() {
                        out.push(binding(Some(first), vec![first.clone()]));
                    }
                }
            }
        }
        return;
    }
    let Some((module, list)) = statement
        .strip_prefix("from ")
        .and_then(|rest| rest.split_once(" import "))
    else {
        return;
    };
    let module = module.trim();
    let dots = module.len() - module.trim_start_matches('.').len();
    let mut base: Segments = Vec::new();
    if dots > 0 {
        base = path.split('/').map(str::to_string).collect();
        base.truncate(base.len().saturating_sub(dots));
        if base.first().is_some_and(|first| first == "src") {
            base.remove(0);
        }
    }
    base.extend(split(module));
    for (name, alias) in items(list) {
        let mut full = base.clone();
        if name == "*" {
            out.push(binding(None, full));
        } else {
            full.push(name.clone());
            let mut item = binding(Some(alias.as_deref().unwrap_or(&name)), full);
            item.relative = dots > 0;
            out.push(item);
        }
    }
}

fn parse_script(path: &str, statement: &str, out: &mut Vec<Binding>) {
    let Some(spec) = statement.split(['"', '\'']).nth(1) else {
        return;
    };
    // Only a relative specifier names a file of this project for certain.
    let module = spec.starts_with('.').then(|| {
        let mut base: Segments = path.split('/').map(str::to_string).collect();
        base.pop();
        for part in spec.split('/') {
            match part {
                "." | "" => {}
                ".." => {
                    base.pop();
                }
                _ => base.push(part.to_string()),
            }
        }
        if let Some(last) = base.last_mut() {
            for extension in [".js", ".jsx", ".ts", ".tsx", ".mjs", ".cjs"] {
                if let Some(stem) = last.strip_suffix(extension) {
                    *last = stem.to_string();
                    break;
                }
            }
        }
        if base.last().is_some_and(|last| last == "index") {
            base.pop();
        }
        base
    });
    let clause = statement
        .split(['"', '\''])
        .next()
        .unwrap_or_default()
        .trim_end()
        .trim_end_matches("require(")
        .trim_end()
        .trim_end_matches(['=', ' '])
        .trim_end_matches(" from");
    let mut add = |local: Option<&str>, source: &str, member: bool| {
        let mut full = module.clone();
        if member && let Some(full) = full.as_mut() {
            full.push(source.to_string());
        }
        out.push(Binding {
            local: local.map(str::to_string),
            source: source.to_string(),
            relative: full.is_some(),
            path: full,
        });
    };
    let (outside, braces) = match clause.split_once('{') {
        Some((outside, rest)) => (outside, rest.split('}').next().unwrap_or_default()),
        None => (clause, ""),
    };
    for item in braces.split(',') {
        let mut words = item.split([' ', ':']).filter(|word| !word.is_empty());
        let Some(name) = words.find(|word| *word != "type") else {
            continue;
        };
        let alias = words.rfind(|word| *word != "as");
        add(Some(alias.unwrap_or(name)), name, true);
    }
    let words: Vec<&str> = outside
        .split([' ', ','])
        .filter(|word| {
            !matches!(
                *word,
                "" | "import" | "export" | "type" | "const" | "let" | "var"
            )
        })
        .collect();
    match words.as_slice() {
        ["*"] => add(None, "", false),
        ["*", "as", alias] => add(Some(*alias), alias, false),
        [default, ..] => add(Some(*default), default, statement.starts_with("import ")),
        [] => {}
    }
}

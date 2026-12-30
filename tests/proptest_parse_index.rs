//! Property tests for SymForge's parsers and in-memory index.
//!
//! Each property guards a contract a consumer relies on:
//! - parsing arbitrary bytes never panics and is deterministic;
//! - symbol spans address the text the parser saw;
//! - add/remove/re-add of a file restores the same observable index state;
//! - symbol and reference lookups do not depend on file insertion order.

use std::panic::{AssertUnwindSafe, catch_unwind};

use proptest::prelude::*;
use symforge::domain::{LanguageId, SymbolRecord};
use symforge::live_index::{IndexedFile, LiveIndex, SharedIndex};
use symforge::parsing::process_file;

const LANGUAGES: &[(&str, LanguageId)] = &[
    ("a.rs", LanguageId::Rust),
    ("a.py", LanguageId::Python),
    ("a.js", LanguageId::JavaScript),
    ("a.ts", LanguageId::TypeScript),
    ("a.tsx", LanguageId::TypeScript),
    ("a.go", LanguageId::Go),
    ("a.java", LanguageId::Java),
    ("a.c", LanguageId::C),
    ("a.cpp", LanguageId::Cpp),
    ("a.cs", LanguageId::CSharp),
    ("a.rb", LanguageId::Ruby),
    ("a.php", LanguageId::Php),
    ("a.swift", LanguageId::Swift),
    ("a.kt", LanguageId::Kotlin),
    ("a.dart", LanguageId::Dart),
    ("a.pl", LanguageId::Perl),
    ("a.ex", LanguageId::Elixir),
    ("a.json", LanguageId::Json),
    ("a.toml", LanguageId::Toml),
    ("a.yaml", LanguageId::Yaml),
    ("a.md", LanguageId::Markdown),
    ("a.txt", LanguageId::Text),
    ("a.env", LanguageId::Env),
    ("a.html", LanguageId::Html),
    ("a.css", LanguageId::Css),
    ("a.scss", LanguageId::Scss),
];

/// Tokens that steer generation toward real syntax instead of pure noise.
const TOKENS: &[&str] = &[
    "fn ",
    "pub ",
    "def ",
    "class ",
    "struct ",
    "function ",
    "let ",
    "const ",
    "import ",
    "use ",
    "{",
    "}",
    "(",
    ")",
    "[",
    "]",
    "\"",
    "'",
    "\n",
    "    ",
    "# ",
    "// ",
    "/*",
    "*/",
    "=>",
    ":",
    ";",
    "é",
    "\u{0}",
    "\r\n",
    "---\n",
    "- ",
];

fn arb_source() -> impl Strategy<Value = Vec<u8>> {
    let token = prop::sample::select(TOKENS).prop_map(|t| t.as_bytes().to_vec());
    let noise = prop::collection::vec(any::<u8>(), 0..8);
    prop::collection::vec(prop_oneof![3 => token, 1 => noise], 0..40)
        .prop_map(|parts| parts.concat())
}

fn config() -> ProptestConfig {
    ProptestConfig {
        cases: 48,
        failure_persistence: None,
        ..ProptestConfig::default()
    }
}

fn parse(path: &str, bytes: &[u8], language: LanguageId) -> symforge::domain::FileProcessingResult {
    catch_unwind(AssertUnwindSafe(|| process_file(path, bytes, language)))
        .unwrap_or_else(|_| panic!("process_file panicked for {path} on {} bytes", bytes.len()))
}

fn span_ok(text: &str, (start, end): (u32, u32)) -> bool {
    let (start, end) = (start as usize, end as usize);
    start <= end && end <= text.len() && text.is_char_boundary(start) && text.is_char_boundary(end)
}

fn assert_spans(path: &str, bytes: &[u8], result: &symforge::domain::FileProcessingResult) {
    let text = String::from_utf8_lossy(bytes);
    for symbol in &result.symbols {
        assert!(
            span_ok(&text, symbol.byte_range),
            "{path} bad byte_range {:?} for {:?}",
            symbol.byte_range,
            symbol.name
        );
        if let Some(range) = symbol.item_byte_range {
            assert!(
                span_ok(&text, range),
                "{path} bad item_byte_range {:?} for {:?}",
                range,
                symbol.name
            );
        }
    }
    for reference in &result.references {
        assert!(
            span_ok(&text, reference.byte_range),
            "{path} bad reference byte_range {:?} for {:?}",
            reference.byte_range,
            reference.name
        );
    }
}

/// Locked list of every `LANGUAGES` path. The 48-case property samples one
/// index per case, so omitting an entry still passes. This list does not.
const LISTED_PATHS: &[&str] = &[
    "a.rs", "a.py", "a.js", "a.ts", "a.tsx", "a.go", "a.java", "a.c", "a.cpp", "a.cs", "a.rb",
    "a.php", "a.swift", "a.kt", "a.dart", "a.pl", "a.ex", "a.json", "a.toml", "a.yaml", "a.md",
    "a.txt", "a.env", "a.html", "a.css", "a.scss",
];

/// One byte string for every listed language. Not valid syntax for most of them.
const FIXED_BYTES: &[u8] = b"fn fixed_baseline() {}\n";

/// Every listed language is parsed once. A language with no symbol on
/// `FIXED_BYTES` records zero symbols; that is a pass.
#[test]
fn every_listed_language_parses_once() {
    let mut parsed = Vec::new();
    for &(path, language) in LANGUAGES {
        let result = parse(path, FIXED_BYTES, language);
        assert_spans(path, FIXED_BYTES, &result);
        // Zero symbols is a recorded result. Do not invent a parse.
        parsed.push((path, result.symbols.len()));
    }
    assert_eq!(
        parsed.iter().map(|(path, _)| *path).collect::<Vec<_>>(),
        LISTED_PATHS,
        "a listed language was skipped: {parsed:?}"
    );

    let symbol_src = include_str!("fixtures/compression_ratio/rust/service.rs");
    let symbol_path = "tests/fixtures/compression_ratio/rust/service.rs";
    let symbol = parse(symbol_path, symbol_src.as_bytes(), LanguageId::Rust);
    assert!(
        !symbol.symbols.is_empty(),
        "{symbol_path} produced no symbols"
    );
    assert_spans(symbol_path, symbol_src.as_bytes(), &symbol);

    let reference_src = include_str!("fixtures/ruby/caller.rb");
    let reference_path = "tests/fixtures/ruby/caller.rb";
    let reference = parse(reference_path, reference_src.as_bytes(), LanguageId::Ruby);
    assert!(
        !reference.references.is_empty(),
        "{reference_path} produced no references"
    );
    assert_spans(reference_path, reference_src.as_bytes(), &reference);
}

proptest! {
    #![proptest_config(config())]

    /// Parsing never panics on arbitrary bytes, gives the same result twice,
    /// and every symbol span slices the parsed text on char boundaries.
    #[test]
    fn parse_never_panics_is_deterministic_and_spans_are_valid(
        lang in 0..LANGUAGES.len(),
        bytes in arb_source(),
    ) {
        let (path, language) = LANGUAGES[lang];
        let first = parse(path, &bytes, language);
        let second = parse(path, &bytes, language);
        prop_assert_eq!(&first.symbols, &second.symbols, "symbols differ between runs");
        prop_assert_eq!(&first.references, &second.references, "references differ between runs");
        prop_assert_eq!(&first.outcome, &second.outcome, "outcome differs between runs");

        // The parser works on the lossy UTF-8 view of the bytes.
        let text = String::from_utf8_lossy(&bytes);
        for symbol in &first.symbols {
            prop_assert!(span_ok(&text, symbol.byte_range), "bad byte_range {:?} for {:?}", symbol.byte_range, symbol.name);
            if let Some(range) = symbol.item_byte_range {
                prop_assert!(span_ok(&text, range), "bad item_byte_range {:?} for {:?}", range, symbol.name);
            }
        }
        for reference in &first.references {
            prop_assert!(span_ok(&text, reference.byte_range), "bad reference byte_range {:?} for {:?}", reference.byte_range, reference.name);
        }
    }
}

// ── Index properties ──

fn arb_ident() -> impl Strategy<Value = String> {
    "[a-z]{3,6}".prop_map(|s| format!("sym_{s}"))
}

/// One generated Rust file: a few definitions plus calls to shared names.
fn arb_rust_file() -> impl Strategy<Value = String> {
    (
        prop::collection::vec(arb_ident(), 1..4),
        prop::collection::vec(prop::sample::select(&["alpha", "beta", "gamma"][..]), 0..4),
    )
        .prop_map(|(defs, calls)| {
            let mut out = String::new();
            for def in &defs {
                out.push_str(&format!("pub fn {def}() {{}}\n"));
            }
            out.push_str("pub fn caller() {\n");
            for call in calls {
                out.push_str(&format!("    {call}();\n"));
            }
            for def in &defs {
                out.push_str(&format!("    {def}();\n"));
            }
            out.push_str("}\n");
            out
        })
}

fn indexed(path: &str, source: &str) -> IndexedFile {
    let result = process_file(path, source.as_bytes(), LanguageId::Rust);
    IndexedFile::from_parse_result(result, source.as_bytes().to_vec())
}

fn build(files: &[(String, String)]) -> (tempfile::TempDir, SharedIndex) {
    let root = tempfile::tempdir().expect("tempdir");
    let index = LiveIndex::from_indexed_files(
        root.path(),
        files
            .iter()
            .map(|(path, source)| (path.clone(), indexed(path, source)))
            .collect(),
    )
    .expect("from_indexed_files");
    (root, index)
}

fn symbol_key(path: &str, s: &SymbolRecord) -> String {
    format!(
        "{path}|{}|{:?}|{:?}|{:?}",
        s.name, s.kind, s.byte_range, s.line_range
    )
}

/// Everything a consumer can observe about symbols, references and paths.
fn observe(index: &SharedIndex, names: &[String]) -> Vec<String> {
    let live = index.read();
    let mut out = Vec::new();
    let mut paths: Vec<String> = live.all_files().map(|(p, _)| p.clone()).collect();
    paths.sort();
    for path in &paths {
        out.push(format!("file:{path}"));
        for s in live.symbols_for_file(path) {
            out.push(format!("sym:{}", symbol_key(path, s)));
        }
        out.push(format!(
            "basename:{path}:{:?}",
            live.find_files_by_basename(path.rsplit('/').next().unwrap_or(path))
        ));
    }
    for name in names {
        let hits = symforge::live_index::search::search_symbols(&live, name, None, 100);
        let mut hits: Vec<String> = hits
            .hits
            .iter()
            .map(|h| format!("{}|{}|{}|{}", h.path, h.name, h.kind, h.line))
            .collect();
        hits.sort();
        out.push(format!("search:{name}:{hits:?}"));
        let mut refs: Vec<String> = live
            .find_references_for_name(name, None, true)
            .iter()
            .map(|(p, r)| format!("{p}|{:?}|{:?}", r.byte_range, r.kind))
            .collect();
        refs.sort();
        out.push(format!("refs:{name}:{refs:?}"));
    }
    out
}

fn sorted_search_hits(index: &SharedIndex, name: &str) -> Vec<String> {
    let live = index.read();
    let mut hits: Vec<String> =
        symforge::live_index::search::search_symbols(&live, name, None, 100)
            .hits
            .iter()
            .map(|hit| format!("{}|{}|{}|{}", hit.path, hit.name, hit.kind, hit.line))
            .collect();
    hits.sort();
    hits
}

/// Symbols whose names contain `name`, in the same key shape as a search hit.
/// Rank order is not part of the key. Multiplicity is the vec length after sort.
fn sorted_defined_hits(index: &SharedIndex, name: &str) -> Vec<String> {
    let live = index.read();
    let needle = name.to_lowercase();
    let mut paths: Vec<String> = live.all_files().map(|(path, _)| path.clone()).collect();
    paths.sort();
    let mut hits = Vec::new();
    for path in paths {
        for symbol in live.symbols_for_file(&path) {
            if symbol.name.to_lowercase().contains(&needle) {
                hits.push(format!(
                    "{path}|{}|{}|{}",
                    symbol.name,
                    symbol.kind,
                    symbol.line_range.0 + 1
                ));
            }
        }
    }
    hits.sort();
    hits
}

fn arb_files() -> impl Strategy<Value = Vec<(String, String)>> {
    prop::collection::vec(arb_rust_file(), 2..6).prop_map(|sources| {
        sources
            .into_iter()
            .enumerate()
            .map(|(i, source)| (format!("src/f{i}.rs"), source))
            .collect()
    })
}

fn query_names(files: &[(String, String)]) -> Vec<String> {
    let mut names: Vec<String> = vec![
        "alpha".into(),
        "beta".into(),
        "gamma".into(),
        "caller".into(),
    ];
    for (path, source) in files {
        let parsed = process_file(path, source.as_bytes(), LanguageId::Rust);
        names.extend(parsed.symbols.into_iter().map(|s| s.name));
    }
    names.sort();
    names.dedup();
    names
}

proptest! {
    #![proptest_config(config())]

    /// Removing a file and adding the same content back restores the same
    /// observable symbols, lookups, references and path index.
    #[test]
    fn remove_then_readd_restores_index_state(
        files in arb_files(),
        victim in any::<prop::sample::Index>(),
    ) {
        let (_root, index) = build(&files);
        let names = query_names(&files);
        let before = observe(&index, &names);
        let (path, source) = &files[victim.index(files.len())];

        index.remove_file(path);
        {
            let live = index.read();
            prop_assert!(live.get_file(path).is_none(), "removed file {path} still readable");
            let hits = symforge::live_index::search::search_symbols(&live, "caller", None, 100);
            prop_assert!(hits.hits.iter().all(|h| &h.path != path), "removed file {path} still found by search");
        }

        index.add_file(path.clone(), indexed(path, source));
        let after = observe(&index, &names);
        prop_assert_eq!(before, after, "index state differs after remove + re-add of {}", path);
    }

    /// Symbol search, reference lookup and per-file symbols keep the same
    /// members whichever order the files were indexed in.
    ///
    /// The property is membership and multiplicity under insertion reorder,
    /// not rank order. `observe` sorts the hit list and the reference list.
    #[test]
    fn lookups_are_stable_under_file_reordering(
        files in arb_files(),
        order in prop::collection::vec(any::<u8>(), 6),
    ) {
        let names = query_names(&files);
        let (_root_a, forward) = build(&files);

        let mut shuffled = files.clone();
        // Deterministic shuffle driven by generated bytes.
        for (i, key) in order.iter().enumerate() {
            let n = shuffled.len();
            shuffled.swap(i % n, *key as usize % n);
        }
        let (_root_b, backward) = build(&shuffled);

        prop_assert_eq!(observe(&forward, &names), observe(&backward, &names));
        for name in &names {
            prop_assert_eq!(
                sorted_search_hits(&forward, name),
                sorted_defined_hits(&forward, name),
                "hit membership differs for {}",
                name
            );
        }
    }
}

use super::*;
use crate::domain::{LanguageId, SymbolKind, SymbolRecord};
use crate::live_index::store::{CircuitBreakerState, IndexedFile, LiveIndex, ParseStatus};
use crate::live_index::{SearchFilesResolveView, SearchFilesTier, SearchFilesView};
use std::collections::HashMap;
use std::time::{Duration, Instant};

// --- Test helpers ---

fn make_symbol(
    name: &str,
    kind: SymbolKind,
    depth: u32,
    line_start: u32,
    line_end: u32,
) -> SymbolRecord {
    let byte_range = (0, 10);
    SymbolRecord {
        name: name.to_string(),
        kind,
        depth,
        sort_order: 0,
        byte_range,
        item_byte_range: Some(byte_range),
        line_range: (line_start, line_end),
        doc_byte_range: None,
    }
}

fn make_symbol_with_bytes(
    name: &str,
    kind: SymbolKind,
    depth: u32,
    line_start: u32,
    line_end: u32,
    byte_start: u32,
    byte_end: u32,
) -> SymbolRecord {
    let byte_range = (byte_start, byte_end);
    SymbolRecord {
        name: name.to_string(),
        kind,
        depth,
        sort_order: 0,
        byte_range,
        item_byte_range: Some(byte_range),
        line_range: (line_start, line_end),
        doc_byte_range: None,
    }
}

fn make_file(path: &str, content: &[u8], symbols: Vec<SymbolRecord>) -> (String, IndexedFile) {
    (
        path.to_string(),
        IndexedFile {
            relative_path: path.to_string(),
            language: LanguageId::Rust,
            classification: crate::domain::FileClassification::for_code_path(path),
            content: content.to_vec(),
            symbols,
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: content.len() as u64,
            content_hash: "test".to_string(),
            references: vec![],
            alias_map: std::collections::HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        },
    )
}

fn make_index(files: Vec<(String, IndexedFile)>) -> LiveIndex {
    use crate::live_index::trigram::TrigramIndex;
    let cb = CircuitBreakerState::new(0.20);
    let files_map = files
        .into_iter()
        .map(|(path, file)| (path, std::sync::Arc::new(file)))
        .collect::<HashMap<_, _>>();
    let trigram_index = TrigramIndex::build_from_files(&files_map);
    let mut index = LiveIndex {
        files: files_map,
        loaded_at: Instant::now(),
        loaded_at_system: std::time::SystemTime::now(),
        load_duration: Duration::from_millis(42),
        cb_state: cb,
        is_empty: false,
        load_source: crate::live_index::store::IndexLoadSource::FreshLoad,
        snapshot_verify_state: crate::live_index::store::SnapshotVerifyState::NotNeeded,
        reverse_index: HashMap::new(),
        callable_values: Default::default(),
        files_by_basename: HashMap::new(),
        files_by_dir_component: HashMap::new(),
        trigram_index,
        gitignore: None,
        manifest_entries: Vec::new(),
        coupling_store: None,
        local_empty_reason: std::sync::Arc::new(parking_lot::RwLock::new(None)),
        indexed_root: None,
        restore_unproven_paths: Vec::new(),
    };
    index.rebuild_path_indices();
    index
}

fn empty_index() -> LiveIndex {
    make_index(vec![])
}

// --- file_outline tests ---

#[test]
fn test_file_outline_header_shows_path_and_count() {
    let (key, file) = make_file(
        "src/main.rs",
        b"fn main() {}",
        vec![make_symbol("main", SymbolKind::Function, 0, 1, 1)],
    );
    let index = make_index(vec![(key, file)]);
    let result = file_outline(&index, "src/main.rs");
    assert!(
        result.starts_with("src/main.rs  (1 symbols)"),
        "header should show path and count, got: {result}"
    );
}

#[test]
fn test_file_outline_symbol_line_with_kind_and_range() {
    let (key, file) = make_file(
        "src/main.rs",
        b"fn main() {}",
        vec![make_symbol("main", SymbolKind::Function, 0, 0, 4)],
    );
    let index = make_index(vec![(key, file)]);
    let result = file_outline(&index, "src/main.rs");
    assert!(result.contains("fn"), "should contain fn kind");
    assert!(result.contains("main"), "should contain symbol name");
    assert!(result.contains("1-5"), "should contain 1-based line range");
}

#[test]
fn test_file_outline_depth_indentation() {
    let symbols = vec![
        make_symbol("MyStruct", SymbolKind::Struct, 0, 1, 10),
        make_symbol("my_method", SymbolKind::Method, 1, 2, 5),
    ];
    let (key, file) = make_file(
        "src/lib.rs",
        b"struct MyStruct { fn my_method() {} }",
        symbols,
    );
    let index = make_index(vec![(key, file)]);
    let result = file_outline(&index, "src/lib.rs");
    let lines: Vec<&str> = result.lines().collect();
    // Method at depth 1 should be indented by 2 spaces
    let method_line = lines.iter().find(|l| l.contains("my_method")).unwrap();
    assert!(
        method_line.starts_with("  "),
        "depth-1 symbol should be indented by 2 spaces"
    );
}

#[test]
fn test_file_outline_not_found() {
    let index = empty_index();
    let result = file_outline(&index, "nonexistent.rs");
    assert_eq!(result, "File not found: nonexistent.rs");
}

#[test]
fn test_file_outline_empty_symbols() {
    let (key, file) = make_file("src/main.rs", b"", vec![]);
    let index = make_index(vec![(key, file)]);
    let result = file_outline(&index, "src/main.rs");
    assert!(result.contains("(0 symbols)"), "should show 0 symbols");
}

#[test]
fn test_file_outline_view_matches_live_index_output() {
    let (key, file) = make_file(
        "src/main.rs",
        b"fn main() {}",
        vec![make_symbol("main", SymbolKind::Function, 0, 1, 5)],
    );
    let index = make_index(vec![(key, file)]);

    let live_result = file_outline(&index, "src/main.rs");
    let captured_result =
        file_outline_view(&index.capture_file_outline_view("src/main.rs").unwrap());

    assert_eq!(captured_result, live_result);
}

// --- symbol_detail tests ---

#[test]
fn test_symbol_detail_returns_body_and_footer() {
    let content = b"fn hello() { println!(\"hi\"); }";
    let sym = make_symbol_with_bytes("hello", SymbolKind::Function, 0, 0, 0, 0, 30);
    let (key, file) = make_file("src/lib.rs", content, vec![sym]);
    let index = make_index(vec![(key, file)]);
    let result = symbol_detail(&index, "src/lib.rs", "hello", None);
    assert!(result.contains("fn hello"), "should contain body");
    assert!(
        result.contains("[fn, lines 1-1, 30 bytes]"),
        "should contain footer (0-based line_range 0-0 displayed as 1-based 1-1)"
    );
}

#[test]
fn test_symbol_detail_not_found_lists_available_symbols() {
    let sym = make_symbol("real_fn", SymbolKind::Function, 0, 1, 5);
    let (key, file) = make_file("src/lib.rs", b"fn real_fn() {}", vec![sym]);
    let index = make_index(vec![(key, file)]);
    let result = symbol_detail(&index, "src/lib.rs", "missing_fn", None);
    assert!(result.contains("No symbol missing_fn in src/lib.rs"));
    assert!(result.contains("real_fn"), "should list available symbols");
}

#[test]
fn test_symbol_detail_file_not_found() {
    let index = empty_index();
    let result = symbol_detail(&index, "nonexistent.rs", "foo", None);
    assert_eq!(result, "File not found: nonexistent.rs");
}

#[test]
fn test_symbol_detail_kind_filter_matches() {
    let symbols = vec![
        make_symbol("foo", SymbolKind::Function, 0, 0, 0),
        make_symbol("foo", SymbolKind::Struct, 0, 4, 9),
    ];
    let content = b"fn foo() {} struct foo {}";
    let (key, file) = make_file("src/lib.rs", content, symbols);
    let index = make_index(vec![(key, file)]);
    // Kind selects the struct; the displayed bytes are on line one.
    let result = symbol_detail(&index, "src/lib.rs", "foo", Some("struct"));
    assert!(
        result.contains("[struct, lines 1-1,"),
        "footer should show struct kind"
    );
}

#[test]
fn test_symbol_detail_view_matches_live_index_output() {
    let content = b"fn hello() { println!(\"hi\"); }";
    let sym = make_symbol_with_bytes("hello", SymbolKind::Function, 0, 1, 1, 0, 30);
    let (key, file) = make_file("src/lib.rs", content, vec![sym]);
    let index = make_index(vec![(key, file)]);

    let live_result = symbol_detail(&index, "src/lib.rs", "hello", None);
    let captured_result = symbol_detail_view(
        &index.capture_symbol_detail_view("src/lib.rs").unwrap(),
        "hello",
        None,
    );

    assert_eq!(captured_result, live_result);
}

#[test]
fn test_code_slice_view_formats_path_and_slice_text() {
    let result = code_slice_view("src/lib.rs", b"fn foo()");
    assert_eq!(result, "src/lib.rs\nfn foo()");
}

#[test]
fn test_code_slice_from_indexed_file_clamps_and_formats() {
    let (key, file) = make_file("src/lib.rs", b"fn foo() { bar(); }", vec![]);
    let index = make_index(vec![(key, file)]);

    let result = code_slice_from_indexed_file(
        index.capture_shared_file("src/lib.rs").unwrap().as_ref(),
        0,
        Some(200),
    );

    assert_eq!(result, "src/lib.rs\nfn foo() { bar(); }");
}

// --- search_symbols_result tests ---

#[test]
fn test_search_symbols_summary_header() {
    let symbols = vec![
        make_symbol("get_user", SymbolKind::Function, 0, 1, 5),
        make_symbol("get_role", SymbolKind::Function, 0, 6, 10),
    ];
    let (key, file) = make_file("src/lib.rs", b"fn get_user() {} fn get_role() {}", symbols);
    let index = make_index(vec![(key, file)]);
    let result = search_symbols_result(&index, "get");
    assert!(
        result.starts_with("2 matches in 1 files"),
        "should start with summary"
    );
}

#[test]
fn test_search_symbols_case_insensitive() {
    let sym = make_symbol("GetUser", SymbolKind::Function, 0, 1, 5);
    let (key, file) = make_file("src/lib.rs", b"fn GetUser() {}", vec![sym]);
    let index = make_index(vec![(key, file)]);
    let result = search_symbols_result(&index, "getuser");
    assert!(
        !result.starts_with("No symbols"),
        "should find case-insensitive match"
    );
}

#[test]
fn test_search_symbols_no_match() {
    let sym = make_symbol("unrelated", SymbolKind::Function, 0, 1, 5);
    let (key, file) = make_file("src/lib.rs", b"fn unrelated() {}", vec![sym]);
    let index = make_index(vec![(key, file)]);
    let result = search_symbols_result(&index, "xyz_no_match");
    assert_eq!(
        result,
        "No symbols matching 'xyz_no_match'. Try: search_text(query=\"xyz_no_match\") for text matches."
    );
}

#[test]
fn test_search_symbols_result_view_matches_live_index_output() {
    let symbols = vec![
        make_symbol("get_user", SymbolKind::Function, 0, 1, 5),
        make_symbol("get_role", SymbolKind::Function, 0, 6, 10),
    ];
    let (key, file) = make_file("src/lib.rs", b"fn get_user() {} fn get_role() {}", symbols);
    let index = make_index(vec![(key, file)]);

    let live_result = search_symbols_result(&index, "get");
    let captured_result =
        search_symbols_result_view(&search::search_symbols(&index, "get", None, 50), "get");

    assert_eq!(captured_result, live_result);
}

#[test]
fn test_search_symbols_grouped_by_file() {
    let sym1 = make_symbol("foo", SymbolKind::Function, 0, 1, 5);
    let sym2 = make_symbol("foo_bar", SymbolKind::Function, 0, 1, 5);
    let (key1, file1) = make_file("a.rs", b"fn foo() {}", vec![sym1]);
    let (key2, file2) = make_file("b.rs", b"fn foo_bar() {}", vec![sym2]);
    let index = make_index(vec![(key1, file1), (key2, file2)]);
    let result = search_symbols_result(&index, "foo");
    assert!(
        result.contains("2 matches in 2 files"),
        "should show 2 files"
    );
    assert!(result.contains("a.rs"), "should contain file a.rs");
    assert!(result.contains("b.rs"), "should contain file b.rs");
}

#[test]
fn test_search_symbols_kind_filter_limits_results() {
    let function = make_symbol("JobRunner", SymbolKind::Function, 0, 1, 5);
    let class = make_symbol("Job", SymbolKind::Class, 0, 6, 10);
    let (key, file) = make_file(
        "src/lib.rs",
        b"fn JobRunner() {} struct Job {}",
        vec![function, class],
    );
    let index = make_index(vec![(key, file)]);
    let result = search_symbols_result_with_kind(&index, "job", Some("class"));
    assert!(
        result.contains("class Job"),
        "class result should remain visible: {result}"
    );
    assert!(
        !result.contains("fn JobRunner"),
        "function result should be filtered out: {result}"
    );
}

// --- search_text_result tests ---

#[test]
fn test_search_text_summary_header() {
    let (key, file) = make_file("src/lib.rs", b"let x = 1;\nlet y = 2;", vec![]);
    let index = make_index(vec![(key, file)]);
    let result = search_text_result(&index, "let");
    assert!(result.starts_with("2 matches in 1 files"), "got: {result}");
}

#[test]
fn test_search_text_shows_line_numbers() {
    let content = b"line one\nline two\nline three";
    let (key, file) = make_file("src/lib.rs", content, vec![]);
    let index = make_index(vec![(key, file)]);
    let result = search_text_result(&index, "line two");
    assert!(
        result.contains("  2:"),
        "should show 1-indexed line number 2"
    );
}

#[test]
fn test_search_text_case_insensitive() {
    let (key, file) = make_file("src/lib.rs", b"Hello World", vec![]);
    let index = make_index(vec![(key, file)]);
    let result = search_text_result(&index, "hello world");
    assert!(
        !result.starts_with("No matches"),
        "should find case-insensitive"
    );
}

#[test]
fn test_search_text_no_match() {
    let (key, file) = make_file("src/lib.rs", b"fn main() {}", vec![]);
    let index = make_index(vec![(key, file)]);
    let result = search_text_result(&index, "xyz_totally_absent");
    assert_eq!(
        result,
        "No matches for 'xyz_totally_absent'. Suggestions: try search_symbols(query=...) for symbol names, use regex=true for pattern matching, broaden with include_tests=true / include_generated=true."
    );
}

#[test]
fn test_search_text_result_view_matches_live_index_output() {
    let (key, file) = make_file("src/lib.rs", b"let x = 1;\nlet y = 2;", vec![]);
    let index = make_index(vec![(key, file)]);

    let live_result = search_text_result(&index, "let");
    let captured_result = search_text_result_view(
        search::search_text(&index, Some("let"), None, false),
        None,
        None,
        None,
        SearchSuggestionContext::default(),
    );

    assert_eq!(captured_result, live_result);
}

#[test]
fn test_search_text_crlf_handling() {
    let content = b"fn foo() {\r\n    let x = 1;\r\n}";
    let (key, file) = make_file("src/lib.rs", content, vec![]);
    let index = make_index(vec![(key, file)]);
    let result = search_text_result(&index, "let x");
    assert!(
        result.contains("let x = 1"),
        "should find content without \\r"
    );
}

#[test]
fn test_search_text_terms_or_matches_multiple_needles() {
    let (key, file) = make_file(
        "src/lib.rs",
        b"// TODO: first\n// FIXME: second\n// NOTE: ignored",
        vec![],
    );
    let index = make_index(vec![(key, file)]);
    let terms = vec!["TODO".to_string(), "FIXME".to_string()];
    let result = search_text_result_with_options(&index, None, Some(&terms), false);
    assert!(
        result.contains("TODO: first"),
        "TODO line should match: {result}"
    );
    assert!(
        result.contains("FIXME: second"),
        "FIXME line should match: {result}"
    );
    assert!(
        !result.contains("NOTE: ignored"),
        "non-matching line should be absent: {result}"
    );
}

#[test]
fn test_search_text_regex_mode_matches_pattern() {
    let (key, file) = make_file(
        "src/lib.rs",
        b"// TODO: first\n// FIXME: second\n// NOTE: ignored",
        vec![],
    );
    let index = make_index(vec![(key, file)]);
    let result = search_text_result_with_options(&index, Some("TODO|FIXME"), None, true);
    assert!(
        result.contains("TODO: first"),
        "TODO line should match regex: {result}"
    );
    assert!(
        result.contains("FIXME: second"),
        "FIXME line should match regex: {result}"
    );
    assert!(
        !result.contains("NOTE: ignored"),
        "non-matching line should be absent: {result}"
    );
}

#[test]
fn test_search_text_result_view_renders_context_windows_with_separators() {
    let (key, file) = make_file(
        "src/lib.rs",
        b"line 1\nline 2\nneedle 3\nline 4\nneedle 5\nline 6\nline 7\nline 8\nneedle 9\nline 10\n",
        vec![],
    );
    let index = make_index(vec![(key, file)]);
    let result = search::search_text_with_options(
        &index,
        Some("needle"),
        None,
        false,
        &search::TextSearchOptions {
            context: Some(1),
            ..search::TextSearchOptions::for_current_code_search()
        },
    );

    let rendered =
        search_text_result_view(result, None, None, None, SearchSuggestionContext::default());

    assert!(
        rendered.contains("src/lib.rs"),
        "file header missing: {rendered}"
    );
    assert!(
        rendered.contains("  2: line 2"),
        "context line missing: {rendered}"
    );
    assert!(
        rendered.contains("> 3: needle 3"),
        "match marker missing: {rendered}"
    );
    assert!(
        rendered.contains("  ..."),
        "window separator missing: {rendered}"
    );
    assert!(
        rendered.contains("> 9: needle 9"),
        "later match missing: {rendered}"
    );
}

#[test]
fn test_search_text_result_view_group_by_symbol_keeps_duplicate_names_separate() {
    let rendered = search_text_result_view(
        Ok(search::TextSearchResult {
            label: "'needle'".to_string(),
            total_matches: 2,
            files: vec![search::TextFileMatches {
                path: "src/lib.rs".to_string(),
                matches: vec![
                    search::TextLineMatch {
                        line_number: 2,
                        matched_mask_key: false,
                        line: "needle alpha".to_string(),
                        enclosing_symbol: Some(search::EnclosingMatchSymbol {
                            name: "connect".to_string(),
                            kind: "fn".to_string(),
                            line_range: (0, 1),
                            body: None,
                        }),
                    },
                    search::TextLineMatch {
                        line_number: 5,
                        matched_mask_key: false,
                        line: "needle beta".to_string(),
                        enclosing_symbol: Some(search::EnclosingMatchSymbol {
                            name: "connect".to_string(),
                            kind: "fn".to_string(),
                            line_range: (3, 4),
                            body: None,
                        }),
                    },
                ],
                rendered_lines: None,
                callers: None,
            }],
            suppressed_by_noise: 0,
            suppressed_files: Vec::new(),
            overflow_count: 0,
            excluded_knowledge_files: 0,
            withheld_policy_files: 0,
            withheld_policy_paths: Vec::new(),
            withheld_size_files: 0,
            unparsed_files: 0,
        }),
        Some("symbol"),
        None,
        None,
        SearchSuggestionContext::default(),
    );

    assert!(
        rendered.contains("fn connect (lines 1-2): 1 match"),
        "missing first symbol bucket: {rendered}"
    );
    assert!(
        rendered.contains("fn connect (lines 4-5): 1 match"),
        "missing second symbol bucket: {rendered}"
    );
}

// --- Item 5: context-aware zero-hit suggestions ---

fn empty_text_search_result(
    label: &str,
) -> Result<search::TextSearchResult, search::TextSearchError> {
    Ok(search::TextSearchResult {
        label: label.to_string(),
        total_matches: 0,
        files: vec![],
        suppressed_by_noise: 0,
        suppressed_files: Vec::new(),
        overflow_count: 0,
        excluded_knowledge_files: 0,
        withheld_policy_files: 0,
        withheld_policy_paths: Vec::new(),
        withheld_size_files: 0,
        unparsed_files: 0,
    })
}

#[test]
fn structural_zero_hit_names_files_skipped_by_a_cancelled_parse() {
    let mut result = empty_text_search_result("structural 'fn $NAME() {}'").unwrap();
    result.unparsed_files = 1;
    let rendered = search_text_result_view(
        Ok(result),
        None,
        None,
        None,
        SearchSuggestionContext::default(),
    );
    assert!(
        rendered.ends_with("This search skipped 1 file (grammar, parse or work budget)."),
        "missing skipped-file note: {rendered}"
    );
}

#[test]
fn test_search_text_zero_hit_drops_regex_suggestion_when_regex_already_set() {
    let rendered = search_text_result_view(
        empty_text_search_result("regex '.*foo'"),
        None,
        None,
        None,
        SearchSuggestionContext {
            regex: true,
            include_tests: false,
            multi_word_literal: false,
        },
    );
    assert!(
        !rendered.contains("use regex=true"),
        "must not suggest regex=true when regex is already on; got: {rendered}"
    );
    assert!(
        rendered.contains("simplify the regex or use literal terms"),
        "should suggest relaxing the regex instead; got: {rendered}"
    );
    // include_tests was off, so suggesting it is still valid.
    assert!(
        rendered.contains("include_tests=true"),
        "should still suggest include_tests=true when tests are excluded; got: {rendered}"
    );
}

#[test]
fn test_search_text_zero_hit_keeps_regex_suggestion_when_not_regex() {
    let rendered = search_text_result_view(
        empty_text_search_result("'foo'"),
        None,
        None,
        None,
        SearchSuggestionContext {
            regex: false,
            include_tests: false,
            multi_word_literal: false,
        },
    );
    assert!(
        rendered.contains("use regex=true"),
        "should suggest regex=true for a literal search; got: {rendered}"
    );
}

#[test]
fn test_search_text_zero_hit_multi_word_literal_suggests_bare_identifier() {
    // Dogfood #5a (2026-07-06): `pub type ProjectId` finds nothing when the
    // declaration is macro-generated; the zero-hit suggestions must steer
    // toward the bare identifier instead of dead-ending.
    let rendered = search_text_result_view(
        empty_text_search_result("'pub type ProjectId'"),
        None,
        None,
        None,
        SearchSuggestionContext {
            regex: false,
            include_tests: false,
            multi_word_literal: true,
        },
    );
    assert!(
        rendered.contains("bare identifier"),
        "multi-word zero-hit must suggest the bare identifier; got: {rendered}"
    );
}

#[test]
fn test_search_text_zero_hit_drops_include_tests_when_already_included() {
    let rendered = search_text_result_view(
        empty_text_search_result("'foo'"),
        None,
        None,
        None,
        SearchSuggestionContext {
            regex: false,
            include_tests: true,
            multi_word_literal: false,
        },
    );
    assert!(
        !rendered.contains("include_tests=true"),
        "must not suggest include_tests=true when tests already included; got: {rendered}"
    );
}

fn make_knowledge_file(path: &str, content: &[u8]) -> (String, IndexedFile) {
    let targets = crate::domain::IndexTargets::Knowledge;
    (
        path.to_string(),
        IndexedFile {
            relative_path: path.to_string(),
            language: LanguageId::Markdown,
            classification: crate::domain::FileClassification::for_indexed_path(path, targets),
            content: content.to_vec(),
            symbols: vec![],
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: content.len() as u64,
            content_hash: "test".to_string(),
            references: vec![],
            alias_map: HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        },
    )
}

fn catalog_indexed(
    path: &str,
    targets: crate::domain::IndexTargets,
    language: LanguageId,
) -> crate::domain::CatalogEntry {
    crate::domain::CatalogEntry {
        path: crate::domain::CatalogPath {
            public_id: path.to_string(),
            normalized_utf8: Some(path.to_string()),
        },
        size: 10,
        language: Some(language),
        classification: crate::domain::FileClassification::for_indexed_path(path, targets),
        disposition: crate::domain::FileDisposition::Indexed {
            targets,
            parse_status: crate::domain::index::ParseStatus::Parsed,
        },
        content_hash: Some("test".to_string()),
    }
}

/// Code under `src/code/`, one knowledge file under `src/`, two more outside
/// `src/` so a path-scoped zero-hit must report 1, not 3.
fn knowledge_scope_fixture() -> LiveIndex {
    let mut index = make_index(vec![
        make_file("src/code/lib.rs", b"fn main() {}\n", vec![]),
        make_knowledge_file("src/notes.md", b"# Notes\n\nknowledge-needle-xyz\n"),
        make_knowledge_file("docs/guide.md", b"# Guide\n\nknowledge-needle-xyz\n"),
        make_knowledge_file("README.md", b"# Readme\n\nknowledge-needle-xyz\n"),
    ]);
    index.manifest_entries = vec![
        catalog_indexed(
            "src/code/lib.rs",
            crate::domain::IndexTargets::Code,
            LanguageId::Rust,
        ),
        catalog_indexed(
            "src/notes.md",
            crate::domain::IndexTargets::Knowledge,
            LanguageId::Markdown,
        ),
        catalog_indexed(
            "docs/guide.md",
            crate::domain::IndexTargets::Knowledge,
            LanguageId::Markdown,
        ),
        catalog_indexed(
            "README.md",
            crate::domain::IndexTargets::Knowledge,
            LanguageId::Markdown,
        ),
    ];
    index
}

fn render_code_search_zero_hit(index: &LiveIndex, path_prefix: &str, query: &str) -> String {
    let mut options = search::TextSearchOptions::for_current_code_search();
    options.path_scope = search::PathScope::prefix(path_prefix);
    search_text_result_view(
        search::search_text_with_options(index, Some(query), None, false, &options),
        None,
        None,
        None,
        SearchSuggestionContext::default(),
    )
}

#[test]
fn search_text_zero_hit_reports_exact_excluded_knowledge_count() {
    let index = knowledge_scope_fixture();
    let rendered = render_code_search_zero_hit(&index, "src", "knowledge-needle-xyz");
    assert!(
        rendered.starts_with("No matches for 'knowledge-needle-xyz'"),
        "code-scoped search must not scan knowledge files; got: {rendered}"
    );
    assert!(
        rendered.contains("1 in-scope knowledge-only file"),
        "must report the in-scope knowledge file only; got: {rendered}"
    );
    assert!(
        !rendered.contains("3 in-scope knowledge-only"),
        "must not count knowledge files outside the path scope; got: {rendered}"
    );
    assert!(
        rendered.contains("search_knowledge"),
        "zero-hit must point at search_knowledge; got: {rendered}"
    );
}

fn catalog_metadata_only(
    path: &str,
    reason: crate::domain::MetadataOnlyReason,
) -> crate::domain::CatalogEntry {
    crate::domain::CatalogEntry {
        path: crate::domain::CatalogPath {
            public_id: path.to_string(),
            normalized_utf8: Some(path.to_string()),
        },
        size: 10,
        language: Some(LanguageId::Text),
        classification: crate::domain::FileClassification::for_indexed_path(
            path,
            crate::domain::IndexTargets::Knowledge,
        ),
        disposition: crate::domain::FileDisposition::MetadataOnly { reason },
        content_hash: None,
    }
}

fn withheld_partial_fixture(policy_reason: crate::domain::MetadataOnlyReason) -> LiveIndex {
    let mut index = make_index(vec![make_file(
        "src/code/lib.rs",
        b"fn needle() {}\n",
        vec![make_symbol("needle", SymbolKind::Function, 0, 0, 1)],
    )]);
    index.manifest_entries = vec![
        catalog_indexed(
            "src/code/lib.rs",
            crate::domain::IndexTargets::Code,
            LanguageId::Rust,
        ),
        catalog_metadata_only("src/.env", policy_reason),
        catalog_metadata_only(
            "src/big.csv",
            crate::domain::MetadataOnlyReason::OversizedData,
        ),
    ];
    index
}

fn render_code_search_partial(index: &LiveIndex, path_prefix: &str, query: &str) -> String {
    let mut options = search::TextSearchOptions::for_current_code_search();
    options.path_scope = search::PathScope::prefix(path_prefix);
    search_text_result_view(
        search::search_text_with_options(index, Some(query), None, false, &options),
        None,
        None,
        None,
        SearchSuggestionContext::default(),
    )
}

#[test]
fn search_text_partial_result_reports_policy_withheld_files_and_reasons() {
    let index = withheld_partial_fixture(crate::domain::MetadataOnlyReason::SensitivePath {
        rule_id: "path-rule".to_string(),
    });
    let rendered = render_code_search_partial(&index, "src", "needle");
    assert!(
        rendered.contains("1 match") || rendered.contains("needle"),
        "partial result must still show the code hit; got: {rendered}"
    );
    assert!(
        rendered.contains("1 in-scope file withheld by admission policy"),
        "must name the policy class with the neutral wording; got: {rendered}"
    );
    assert!(
        rendered.contains("1 in-scope file over the size threshold"),
        "must name the size class separately; got: {rendered}"
    );
    assert!(
        !rendered.contains("path-rule") && !rendered.contains("SensitivePath"),
        "must not disclose the detector; got: {rendered}"
    );
}

#[test]
fn withheld_note_counts_only_files_inside_the_search_scope() {
    let mut index = make_index(vec![make_file(
        "src/code/lib.rs",
        b"fn needle() {}\n",
        vec![make_symbol("needle", SymbolKind::Function, 0, 0, 1)],
    )]);
    index.manifest_entries = vec![
        catalog_indexed(
            "src/code/lib.rs",
            crate::domain::IndexTargets::Code,
            LanguageId::Rust,
        ),
        catalog_metadata_only(
            "tests/fixtures/leaky.env",
            crate::domain::MetadataOnlyReason::SensitivePath {
                rule_id: "path-rule".to_string(),
            },
        ),
    ];
    let render = |options: &search::TextSearchOptions| {
        search_text_result_view(
            search::search_text_with_options(&index, Some("needle"), None, false, options),
            None,
            None,
            None,
            SearchSuggestionContext::default(),
        )
    };
    let mut options = search::TextSearchOptions::for_current_code_search();
    assert!(!options.noise_policy.include_tests);
    let default = render(&options);
    assert!(default.contains("needle"), "{default}");
    assert!(
        !default.contains("withheld by admission policy"),
        "a withheld test fixture is outside a tests-excluded search: {default}"
    );

    options.noise_policy.include_tests = true;
    let with_tests = render(&options);
    assert!(
        with_tests.contains("1 in-scope file withheld by admission policy"),
        "{with_tests}"
    );

    options.glob = Some("src/**".to_string());
    let globbed = render(&options);
    assert!(
        !globbed.contains("withheld by admission policy"),
        "the glob excludes the withheld file: {globbed}"
    );
}

#[test]
fn withheld_report_wording_is_identical_for_path_rule_and_content_rule() {
    let path_rule = render_code_search_partial(
        &withheld_partial_fixture(crate::domain::MetadataOnlyReason::SensitivePath {
            rule_id: "path-rule".to_string(),
        }),
        "src",
        "needle",
    );
    let content_rule = render_code_search_partial(
        &withheld_partial_fixture(crate::domain::MetadataOnlyReason::SensitiveContent {
            rule_ids: vec!["content-rule".to_string()],
            finding_count: 1,
        }),
        "src",
        "needle",
    );
    let note = |rendered: &str| {
        rendered
            .lines()
            .filter(|line| {
                line.contains("withheld by admission policy") || line.contains("size threshold")
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    assert_eq!(
        note(&path_rule),
        note(&content_rule),
        "path vs content withholding must render identically\npath:\n{path_rule}\ncontent:\n{content_rule}"
    );
}

#[test]
fn withheld_note_lists_the_withheld_paths_with_a_cap() {
    let mut index = make_index(vec![make_file(
        "src/lib.rs",
        b"fn needle() {}\n",
        vec![make_symbol("needle", SymbolKind::Function, 0, 0, 1)],
    )]);
    let mut entries = vec![catalog_indexed(
        "src/lib.rs",
        crate::domain::IndexTargets::Code,
        LanguageId::Rust,
    )];
    for n in 0..12 {
        entries.push(catalog_metadata_only(
            &format!("src/secret{n:02}.rs"),
            crate::domain::MetadataOnlyReason::SensitiveContent {
                rule_ids: vec!["content-rule".to_string()],
                finding_count: 1,
            },
        ));
    }
    index.manifest_entries = entries;
    let rendered = search_text_result_view(
        search::search_text_with_options(
            &index,
            Some("needle"),
            None,
            false,
            &search::TextSearchOptions::for_current_code_search(),
        ),
        None,
        None,
        None,
        SearchSuggestionContext::default(),
    );
    assert!(
        rendered.contains("12 in-scope files withheld by admission policy"),
        "{rendered}"
    );
    assert!(rendered.contains("src/secret00.rs"), "{rendered}");
    assert!(rendered.contains("src/secret09.rs"), "{rendered}");
    assert!(!rendered.contains("src/secret10.rs"), "{rendered}");
    assert!(rendered.contains("and 2 more"), "{rendered}");
    assert!(!rendered.contains("content-rule"), "{rendered}");
}

#[test]
fn search_text_zero_hit_without_excluded_knowledge_adds_no_note() {
    let index = knowledge_scope_fixture();
    let rendered = render_code_search_zero_hit(&index, "src/code", "knowledge-needle-xyz");
    assert!(
        rendered.starts_with("No matches for 'knowledge-needle-xyz'"),
        "zero-hit should still render the no-match line; got: {rendered}"
    );
    assert!(
        !rendered.contains("knowledge-only"),
        "scope with no knowledge-only files must not add a note; got: {rendered}"
    );
    assert!(
        !rendered.contains("search_knowledge"),
        "scope with no knowledge-only files must not point at search_knowledge; got: {rendered}"
    );
}

// --- repo_outline tests ---

#[test]
fn test_repo_outline_header_totals() {
    let sym = make_symbol("main", SymbolKind::Function, 0, 1, 5);
    let (key, file) = make_file("src/main.rs", b"fn main() {}", vec![sym]);
    let index = make_index(vec![(key, file)]);
    let result = repo_outline(&index, "myproject");
    assert!(
        result.starts_with("myproject  (1 files, 1 symbols)"),
        "got: {result}"
    );
}

#[test]
fn test_repo_outline_shows_filename_language_count() {
    let sym = make_symbol("foo", SymbolKind::Function, 0, 1, 3);
    let (key, file) = make_file("src/lib.rs", b"fn foo() {}", vec![sym]);
    let index = make_index(vec![(key, file)]);
    let result = repo_outline(&index, "proj");
    assert!(result.contains("lib.rs"), "should show filename");
    assert!(result.contains("Rust"), "should show language");
    assert!(result.contains("1 symbols"), "should show symbol count");
}

#[test]
fn test_repo_outline_repeated_basenames_use_shortest_unique_suffixes() {
    let sym = make_symbol("foo", SymbolKind::Function, 0, 1, 3);
    let index = make_index(vec![
        make_file("src/live_index/mod.rs", b"fn foo() {}", vec![sym.clone()]),
        make_file("src/protocol/mod.rs", b"fn foo() {}", vec![sym.clone()]),
        make_file("src/parsing/languages/mod.rs", b"fn foo() {}", vec![sym]),
    ]);

    let result = repo_outline(&index, "proj");

    assert!(result.contains("live_index/mod.rs"), "got: {result}");
    assert!(result.contains("protocol/mod.rs"), "got: {result}");
    assert!(result.contains("languages/mod.rs"), "got: {result}");
    assert!(!result.contains("\n  mod.rs"), "got: {result}");
}

#[test]
fn test_repo_outline_deeper_collisions_expand_beyond_one_parent() {
    let sym = make_symbol("foo", SymbolKind::Function, 0, 1, 3);
    let index = make_index(vec![
        make_file("src/alpha/shared/mod.rs", b"fn foo() {}", vec![sym.clone()]),
        make_file("tests/beta/shared/mod.rs", b"fn foo() {}", vec![sym]),
    ]);

    let result = repo_outline(&index, "proj");

    assert!(result.contains("alpha/shared/mod.rs"), "got: {result}");
    assert!(result.contains("beta/shared/mod.rs"), "got: {result}");
}

#[test]
fn test_repo_outline_view_matches_live_index_output() {
    let alpha = make_symbol("alpha", SymbolKind::Function, 0, 1, 3);
    let beta = make_symbol("beta", SymbolKind::Function, 0, 5, 7);
    let (k1, f1) = make_file("src/zeta.rs", b"fn beta() {}", vec![beta]);
    let (k2, f2) = make_file("src/alpha.rs", b"fn alpha() {}", vec![alpha]);
    let index = make_index(vec![(k1, f1), (k2, f2)]);

    let live_result = repo_outline(&index, "proj");
    let captured_result = repo_outline_view(&index.capture_repo_outline_view(), "proj");

    assert_eq!(captured_result, live_result);
}

// --- health_report tests ---

#[test]
fn test_health_report_ready_state() {
    let sym = make_symbol("foo", SymbolKind::Function, 0, 1, 3);
    let (key, file) = make_file("src/lib.rs", b"fn foo() {}", vec![sym]);
    let index = make_index(vec![(key, file)]);
    let result = health_report(&index);
    assert!(result.contains("Status: Ready"), "got: {result}");
    assert!(result.contains("Files:"), "should have Files line");
    assert!(result.contains("Symbols:"), "should have Symbols line");
    assert!(result.contains("Loaded in:"), "should have Loaded in line");
    assert!(
        result.contains("Watcher: off"),
        "should have Watcher: off line (no watcher active)"
    );
}

#[test]
fn test_health_report_empty_state() {
    let index = LiveIndex {
        files: HashMap::new(),
        loaded_at: Instant::now(),
        loaded_at_system: std::time::SystemTime::now(),
        load_duration: Duration::from_millis(0),
        cb_state: CircuitBreakerState::new(0.20),
        is_empty: true,
        load_source: crate::live_index::store::IndexLoadSource::EmptyBootstrap,
        snapshot_verify_state: crate::live_index::store::SnapshotVerifyState::NotNeeded,
        reverse_index: HashMap::new(),
        callable_values: Default::default(),
        files_by_basename: HashMap::new(),
        files_by_dir_component: HashMap::new(),
        trigram_index: crate::live_index::trigram::TrigramIndex::new(),
        gitignore: None,
        manifest_entries: Vec::new(),
        coupling_store: None,
        local_empty_reason: std::sync::Arc::new(parking_lot::RwLock::new(None)),
        indexed_root: None,
        restore_unproven_paths: Vec::new(),
    };
    let result = health_report(&index);
    assert!(result.contains("Status: Empty"), "got: {result}");
}

#[test]
fn test_health_report_shows_watcher_off() {
    // health_report with no watcher active should show "Watcher: off"
    let index = make_index(vec![]);
    let result = health_report(&index);
    assert!(result.contains("Watcher: off"), "got: {result}");
    assert!(
        !result.contains("events"),
        "off watcher should not mention events"
    );
}

#[test]
fn test_health_report_shows_watcher_active() {
    use crate::watcher::{WatcherInfo, WatcherState};
    let index = make_index(vec![]);
    let watcher = WatcherInfo {
        state: WatcherState::Active,
        events_processed: 0,
        last_event_at: None,
        debounce_window_ms: 200,
        ..WatcherInfo::default()
    };
    let result = health_report_with_watcher(&index, &watcher);
    assert!(
        result.contains("Watcher: active (idle; event-driven, waiting for filesystem changes"),
        "got: {result}"
    );
}

#[test]
fn test_health_report_shows_watcher_starting() {
    // A watcher mid-startup (recursive watch not yet registered) must render a
    // distinct "starting" line, never "off", so an agent does not conclude the
    // index will go stale while the watch is still registering.
    use crate::watcher::{WatcherInfo, WatcherState};
    let index = make_index(vec![]);
    let watcher = WatcherInfo {
        state: WatcherState::Starting,
        ..WatcherInfo::default()
    };
    let result = health_report_with_watcher(&index, &watcher);
    assert!(
        result.contains("Watcher: starting (registering filesystem watch"),
        "got: {result}"
    );
    assert!(
        !result.contains("Watcher: off"),
        "starting watcher must not render as off: {result}"
    );
}

#[test]
fn test_health_report_active_watcher_shows_last_change_when_events_exist() {
    use crate::watcher::{WatcherInfo, WatcherState};

    let index = make_index(vec![]);
    let watcher = WatcherInfo {
        state: WatcherState::Active,
        events_processed: 7,
        last_event_at: Some(std::time::SystemTime::now()),
        debounce_window_ms: 200,
        ..WatcherInfo::default()
    };
    let result = health_report_with_watcher(&index, &watcher);
    assert!(
        result.contains("Watcher: active (event-driven; 7 events, last change:"),
        "got: {result}"
    );
}

#[test]
fn test_health_report_from_stats_matches_live_index_output() {
    use crate::watcher::{WatcherInfo, WatcherState};

    let sym = make_symbol("foo", SymbolKind::Function, 0, 1, 3);
    let (key, file) = make_file("src/lib.rs", b"fn foo() {}", vec![sym]);
    let index = make_index(vec![(key, file)]);
    let watcher = WatcherInfo {
        state: WatcherState::Active,
        events_processed: 7,
        last_event_at: None,
        debounce_window_ms: 200,
        ..WatcherInfo::default()
    };

    let live_result = health_report_with_watcher(&index, &watcher);
    let captured_result =
        health_report_from_stats("Ready", &index.health_stats_with_watcher(&watcher), 0);

    assert_eq!(captured_result, live_result);
}

#[test]
fn test_health_report_from_published_state_matches_live_index_output() {
    use crate::watcher::{WatcherInfo, WatcherState};

    let sym = make_symbol("foo", SymbolKind::Function, 0, 1, 3);
    let (key, file) = make_file("src/lib.rs", b"fn foo() {}", vec![sym]);
    let index = make_index(vec![(key, file)]);
    let watcher = WatcherInfo {
        state: WatcherState::Active,
        events_processed: 7,
        last_event_at: None,
        debounce_window_ms: 200,
        ..WatcherInfo::default()
    };

    let live_result = health_report_with_watcher(&index, &watcher);
    let shared = crate::live_index::SharedIndexHandle::shared(index);
    let captured_result =
        health_report_from_published_state(&shared.published_state(), &watcher, 0);

    assert_eq!(captured_result, live_result);
}

#[test]
fn test_health_report_from_published_state_shows_failed_file_details() {
    use crate::live_index::store::{
        IndexLoadSource, PublishedIndexState, PublishedIndexStatus, SnapshotVerifyState,
    };
    use crate::watcher::{WatcherInfo, WatcherState};
    use std::time::{Duration, SystemTime};

    let published = PublishedIndexState {
        generation: 7,
        status: PublishedIndexStatus::Ready,
        degraded_summary: None,
        file_count: 4,
        parsed_count: 2,
        partial_parse_count: 0,
        unexpected_partial_parse_count: 0,
        expected_vendor_partial_parse_count: 0,
        expected_generated_partial_parse_count: 0,
        expected_test_fixture_partial_parse_count: 0,
        expected_template_dsl_partial_parse_count: 0,
        expected_framework_partial_parse_count: 0,
        expected_language_partial_parse_count: 0,
        failed_count: 2,
        symbol_count: 12,
        loaded_at_system: SystemTime::now(),
        load_duration: Duration::from_millis(12),
        load_source: IndexLoadSource::FreshLoad,
        snapshot_verify_state: SnapshotVerifyState::NotNeeded,
        is_empty: false,
        partial_parse_files: vec![],
        unexpected_partial_parse_files: vec![],
        expected_vendor_partial_parse_files: vec![],
        expected_generated_partial_parse_files: vec![],
        expected_test_fixture_partial_parse_files: vec![],
        expected_template_dsl_partial_parse_files: vec![],
        expected_framework_partial_parse_files: vec![],
        expected_language_partial_parse_files: vec![],
        failed_files: vec![
            ("src/bad.rs".to_string(), "syntax error".to_string()),
            ("src/worse.rs".to_string(), "lexer panic".to_string()),
        ],
        tier_counts: (4, 0, 0),
        local_empty_reason: None,
        untracked_indexed: 0,
        indexed_root: None,
    };
    let watcher = WatcherInfo {
        state: WatcherState::Off,
        ..WatcherInfo::default()
    };

    let report = health_report_from_published_state(&published, &watcher, 0);
    // Both failed files fit in the quarantine registry, so the per-category
    // "Failed files" section is deduped; the registry carries the detail.
    assert!(
        !report.contains("Failed files (not shown above)"),
        "per-category failed section should be deduped when registry shows all: {report}"
    );
    assert!(
        report.contains("src/bad.rs [failed] - syntax error"),
        "registry should list failed file path with reason: {report}"
    );
    assert!(
        report.contains("src/worse.rs"),
        "registry should list all failed file paths: {report}"
    );
}

#[test]
fn test_health_report_from_published_state_shows_partial_parse_files() {
    use crate::live_index::store::{
        IndexLoadSource, PublishedIndexState, PublishedIndexStatus, SnapshotVerifyState,
    };
    use crate::watcher::{WatcherInfo, WatcherState};
    use std::time::{Duration, SystemTime};

    let published = PublishedIndexState {
        generation: 8,
        status: PublishedIndexStatus::Ready,
        degraded_summary: None,
        file_count: 3,
        parsed_count: 1,
        partial_parse_count: 2,
        unexpected_partial_parse_count: 2,
        expected_vendor_partial_parse_count: 0,
        expected_generated_partial_parse_count: 0,
        expected_test_fixture_partial_parse_count: 0,
        expected_template_dsl_partial_parse_count: 0,
        expected_framework_partial_parse_count: 0,
        expected_language_partial_parse_count: 0,
        failed_count: 0,
        symbol_count: 9,
        loaded_at_system: SystemTime::now(),
        load_duration: Duration::from_millis(9),
        load_source: IndexLoadSource::FreshLoad,
        snapshot_verify_state: SnapshotVerifyState::NotNeeded,
        is_empty: false,
        partial_parse_files: vec![
            "src/partial_a.rs".to_string(),
            "src/partial_b.rs".to_string(),
        ],
        unexpected_partial_parse_files: vec![
            "src/partial_a.rs".to_string(),
            "src/partial_b.rs".to_string(),
        ],
        expected_vendor_partial_parse_files: vec![],
        expected_generated_partial_parse_files: vec![],
        expected_test_fixture_partial_parse_files: vec![],
        expected_template_dsl_partial_parse_files: vec![],
        expected_framework_partial_parse_files: vec![],
        expected_language_partial_parse_files: vec![],
        failed_files: vec![],
        tier_counts: (3, 0, 0),
        local_empty_reason: None,
        untracked_indexed: 0,
        indexed_root: None,
    };
    let watcher = WatcherInfo {
        state: WatcherState::Off,
        ..WatcherInfo::default()
    };

    let report = health_report_from_published_state(&published, &watcher, 0);
    // Both partials fit in the quarantine registry, so the per-category section
    // is deduped away and the registry carries the detail.
    assert!(
        report.contains("Parse/span quarantine registry:"),
        "published-state health should render the quarantine registry: {report}"
    );
    assert!(
        !report.contains("Unexpected repo-owned partial parse files"),
        "the per-category section must be deduped when the registry shows all paths: {report}"
    );
    assert!(
        report.contains("src/partial_a.rs"),
        "published-state health should list partial file paths: {report}"
    );
    assert!(
        report.contains("src/partial_b.rs"),
        "published-state health should list all bounded partial file paths: {report}"
    );
}

#[test]
fn test_health_report_lists_partial_parse_files() {
    use crate::watcher::WatcherState;
    use std::time::Duration;

    let stats = HealthStats {
        file_count: 3,
        symbol_count: 0,
        parsed_count: 0,
        partial_parse_count: 3,
        unexpected_partial_parse_count: 3,
        expected_vendor_partial_parse_count: 0,
        expected_generated_partial_parse_count: 0,
        expected_test_fixture_partial_parse_count: 0,
        expected_template_dsl_partial_parse_count: 0,
        expected_framework_partial_parse_count: 0,
        expected_language_partial_parse_count: 0,
        failed_count: 0,
        load_duration: Duration::from_millis(0),
        watcher_state: WatcherState::Off,
        events_processed: 0,
        last_event_at: None,
        debounce_window_ms: 200,
        overflow_count: 0,
        last_overflow_at: None,
        stale_files_found: 0,
        last_reconcile_at: None,
        partial_parse_files: vec![
            "src/a.rs".to_string(),
            "src/b.rs".to_string(),
            "src/c.rs".to_string(),
        ],
        unexpected_partial_parse_files: vec![
            "src/a.rs".to_string(),
            "src/b.rs".to_string(),
            "src/c.rs".to_string(),
        ],
        expected_vendor_partial_parse_files: vec![],
        expected_generated_partial_parse_files: vec![],
        expected_test_fixture_partial_parse_files: vec![],
        expected_template_dsl_partial_parse_files: vec![],
        expected_framework_partial_parse_files: vec![],
        expected_language_partial_parse_files: vec![],
        failed_files: vec![],
        tier_counts: (3, 0, 0),
        local_empty_reason: None,
        untracked_indexed: 0,
    };
    let report = health_report_from_stats("Ready", &stats, 0);
    // All three partials fit in the registry; the per-category section is
    // deduped away and the registry lists them.
    assert!(
        !report.contains("Unexpected repo-owned partial parse files"),
        "per-category section should be deduped when registry shows all: {report}"
    );
    assert!(report.contains("1. src/a.rs"), "should list first file");
    assert!(report.contains("2. src/b.rs"), "should list second file");
    assert!(report.contains("3. src/c.rs"), "should list third file");
    assert!(
        !report.contains("... and"),
        "should not show overflow hint for 3 files"
    );
    assert!(
        report.contains("Parse resilience: partial files kept best-effort symbols"),
        "should explain partial parses as resilient degradation"
    );
}

#[test]
fn test_health_report_labels_expected_vendor_partial_parse_noise() {
    use crate::watcher::WatcherState;
    use std::time::Duration;

    let stats = HealthStats {
        file_count: 2,
        symbol_count: 0,
        parsed_count: 0,
        partial_parse_count: 2,
        unexpected_partial_parse_count: 0,
        expected_vendor_partial_parse_count: 2,
        expected_generated_partial_parse_count: 0,
        expected_test_fixture_partial_parse_count: 0,
        expected_template_dsl_partial_parse_count: 0,
        expected_framework_partial_parse_count: 0,
        expected_language_partial_parse_count: 0,
        failed_count: 0,
        load_duration: Duration::from_millis(0),
        watcher_state: WatcherState::Off,
        events_processed: 0,
        last_event_at: None,
        debounce_window_ms: 200,
        overflow_count: 0,
        last_overflow_at: None,
        stale_files_found: 0,
        last_reconcile_at: None,
        partial_parse_files: vec![
            "vendor/tree-sitter-scss/src/parser.c".to_string(),
            "vendor/tree-sitter-scss/src/tree_sitter/parser.h".to_string(),
        ],
        unexpected_partial_parse_files: vec![],
        expected_vendor_partial_parse_files: vec![
            "vendor/tree-sitter-scss/src/parser.c".to_string(),
            "vendor/tree-sitter-scss/src/tree_sitter/parser.h".to_string(),
        ],
        expected_generated_partial_parse_files: vec![],
        expected_test_fixture_partial_parse_files: vec![],
        expected_template_dsl_partial_parse_files: vec![],
        expected_framework_partial_parse_files: vec![],
        expected_language_partial_parse_files: vec![],
        failed_files: vec![],
        tier_counts: (2, 0, 0),
        local_empty_reason: None,
        untracked_indexed: 0,
    };
    let report = health_report_from_stats("Ready", &stats, 0);

    assert!(
        report.contains("Partial parse summary: 0 unexpected, 2 expected vendor"),
        "health should separate expected vendor noise from unexpected partials: {report}"
    );
    // Both vendor partials fit in the registry, so the per-category vendor
    // section is deduped away; the registry carries the vendor paths + reason.
    assert!(
        !report.contains("Expected vendor partial parse noise"),
        "per-category vendor section should be deduped when registry shows all: {report}"
    );
    assert!(
        report.contains(
            "vendor/tree-sitter-scss/src/parser.c [expected_vendor_partial] - expected vendor (heuristic path-based): vendored/third-party dependency source"
        ),
        "registry should carry vendor parser.c with its heuristic expected/vendor reason: {report}"
    );
    assert!(
        !report.contains("Unexpected repo-owned partial parse files"),
        "zero unexpected partials should not render an unexpected section: {report}"
    );
}

#[test]
fn test_health_report_keeps_project_owned_partials_unexpected() {
    use crate::watcher::WatcherState;
    use std::time::Duration;

    let stats = HealthStats {
        file_count: 2,
        symbol_count: 0,
        parsed_count: 0,
        partial_parse_count: 2,
        unexpected_partial_parse_count: 1,
        expected_vendor_partial_parse_count: 1,
        expected_generated_partial_parse_count: 0,
        expected_test_fixture_partial_parse_count: 0,
        expected_template_dsl_partial_parse_count: 0,
        expected_framework_partial_parse_count: 0,
        expected_language_partial_parse_count: 0,
        failed_count: 0,
        load_duration: Duration::from_millis(0),
        watcher_state: WatcherState::Off,
        events_processed: 0,
        last_event_at: None,
        debounce_window_ms: 200,
        overflow_count: 0,
        last_overflow_at: None,
        stale_files_found: 0,
        last_reconcile_at: None,
        partial_parse_files: vec![
            "src/broken.rs".to_string(),
            "vendor/tree-sitter-scss/src/tree_sitter/array.h".to_string(),
        ],
        unexpected_partial_parse_files: vec!["src/broken.rs".to_string()],
        expected_vendor_partial_parse_files: vec![
            "vendor/tree-sitter-scss/src/tree_sitter/array.h".to_string(),
        ],
        expected_generated_partial_parse_files: vec![],
        expected_test_fixture_partial_parse_files: vec![],
        expected_template_dsl_partial_parse_files: vec![],
        expected_framework_partial_parse_files: vec![],
        expected_language_partial_parse_files: vec![],
        failed_files: vec![],
        tier_counts: (2, 0, 0),
        local_empty_reason: None,
        untracked_indexed: 0,
    };
    let report = health_report_from_stats("Ready", &stats, 0);

    assert!(
        report.contains("Partial parse summary: 1 unexpected, 1 expected vendor"),
        "health should summarize mixed partial categories: {report}"
    );
    // Both partials fit in the registry, so the per-category sections are
    // deduped; the registry carries each path with its category label.
    assert!(
        !report.contains("Unexpected repo-owned partial parse files"),
        "per-category unexpected section should be deduped when registry shows all: {report}"
    );
    assert!(
        !report.contains("Expected vendor partial parse noise"),
        "per-category vendor section should be deduped when registry shows all: {report}"
    );
    assert!(
        report.contains("src/broken.rs [unexpected_partial]"),
        "registry should list the project-owned partial as unexpected: {report}"
    );
    assert!(
        report
            .contains("vendor/tree-sitter-scss/src/tree_sitter/array.h [expected_vendor_partial]"),
        "registry should list the expected vendor partial with its category: {report}"
    );
}

#[test]
fn test_health_report_caps_partial_list_at_10() {
    use crate::watcher::WatcherState;
    use std::time::Duration;

    let partial_parse_files: Vec<String> =
        (1..=50).map(|i| format!("src/file{:02}.rs", i)).collect();
    let stats = HealthStats {
        file_count: 50,
        symbol_count: 0,
        parsed_count: 0,
        partial_parse_count: 50,
        unexpected_partial_parse_count: 50,
        expected_vendor_partial_parse_count: 0,
        expected_generated_partial_parse_count: 0,
        expected_test_fixture_partial_parse_count: 0,
        expected_template_dsl_partial_parse_count: 0,
        expected_framework_partial_parse_count: 0,
        expected_language_partial_parse_count: 0,
        failed_count: 0,
        load_duration: Duration::from_millis(0),
        watcher_state: WatcherState::Off,
        events_processed: 0,
        last_event_at: None,
        debounce_window_ms: 200,
        overflow_count: 0,
        last_overflow_at: None,
        stale_files_found: 0,
        last_reconcile_at: None,
        partial_parse_files: partial_parse_files.clone(),
        unexpected_partial_parse_files: partial_parse_files,
        expected_vendor_partial_parse_files: vec![],
        expected_generated_partial_parse_files: vec![],
        expected_test_fixture_partial_parse_files: vec![],
        expected_template_dsl_partial_parse_files: vec![],
        expected_framework_partial_parse_files: vec![],
        expected_language_partial_parse_files: vec![],
        failed_files: vec![],
        tier_counts: (50, 0, 0),
        local_empty_reason: None,
        untracked_indexed: 0,
    };
    let report = health_report_from_stats("Ready", &stats, 0);
    // The registry shows the first 10 quarantined paths; the per-category
    // overflow section lists only the 40 the registry omitted (deduped).
    assert!(
        report.contains("Parse/span quarantine registry:"),
        "should render the registry: {report}"
    );
    assert!(
        report.contains("Unexpected repo-owned partial parse files (not shown above) (40):"),
        "overflow section should report the 40 paths not in the registry: {report}"
    );
    // The first 10 files appear in the registry but must NOT be repeated in the
    // overflow section.
    assert!(
        report.contains("src/file11.rs"),
        "overflow section should include the 11th file: {report}"
    );
    assert!(
        report.contains("... and 30 more unexpected partial files"),
        "overflow section shows its own first 10, then 30 more: {report}"
    );
}

#[test]
fn test_health_report_does_not_duplicate_quarantined_paths() {
    // Item 6a: a path that fits in the quarantine registry must appear exactly
    // once across the whole report (registry only), never re-listed by a
    // per-category section.
    use crate::watcher::WatcherState;
    use std::time::Duration;

    let stats = HealthStats {
        file_count: 3,
        symbol_count: 0,
        parsed_count: 0,
        partial_parse_count: 2,
        unexpected_partial_parse_count: 1,
        expected_vendor_partial_parse_count: 1,
        expected_generated_partial_parse_count: 0,
        expected_test_fixture_partial_parse_count: 0,
        expected_template_dsl_partial_parse_count: 0,
        expected_framework_partial_parse_count: 0,
        expected_language_partial_parse_count: 0,
        failed_count: 1,
        load_duration: Duration::from_millis(0),
        watcher_state: WatcherState::Off,
        events_processed: 0,
        last_event_at: None,
        debounce_window_ms: 200,
        overflow_count: 0,
        last_overflow_at: None,
        stale_files_found: 0,
        last_reconcile_at: None,
        partial_parse_files: vec![
            "src/broken.rs".to_string(),
            "vendor/scss/array.h".to_string(),
        ],
        unexpected_partial_parse_files: vec!["src/broken.rs".to_string()],
        expected_vendor_partial_parse_files: vec!["vendor/scss/array.h".to_string()],
        expected_generated_partial_parse_files: vec![],
        expected_test_fixture_partial_parse_files: vec![],
        expected_template_dsl_partial_parse_files: vec![],
        expected_framework_partial_parse_files: vec![],
        expected_language_partial_parse_files: vec![],
        failed_files: vec![("src/bad.rs".to_string(), "syntax error".to_string())],
        tier_counts: (3, 0, 0),
        local_empty_reason: None,
        untracked_indexed: 0,
    };
    let report = health_report_from_stats("Ready", &stats, 0);

    // Each quarantined path appears exactly once (registry only).
    assert_eq!(
        report.matches("src/broken.rs").count(),
        1,
        "unexpected partial path must not be duplicated: {report}"
    );
    assert_eq!(
        report.matches("vendor/scss/array.h").count(),
        1,
        "vendor partial path must not be duplicated: {report}"
    );
    assert_eq!(
        report.matches("src/bad.rs").count(),
        1,
        "failed file path must not be duplicated: {report}"
    );
    // No per-category sections at all (registry holds everything).
    assert!(
        !report.contains("Unexpected repo-owned partial parse files")
            && !report.contains("Expected vendor partial parse noise")
            && !report.contains("Failed files (not shown above)"),
        "per-category sections must be suppressed when registry shows all: {report}"
    );
}

#[test]
fn test_health_report_shows_tier_breakdown() {
    use crate::watcher::WatcherState;
    use std::time::Duration;

    let stats = HealthStats {
        file_count: 8200,
        symbol_count: 10000,
        parsed_count: 8180,
        partial_parse_count: 15,
        unexpected_partial_parse_count: 15,
        expected_vendor_partial_parse_count: 0,
        expected_generated_partial_parse_count: 0,
        expected_test_fixture_partial_parse_count: 0,
        expected_template_dsl_partial_parse_count: 0,
        expected_framework_partial_parse_count: 0,
        expected_language_partial_parse_count: 0,
        failed_count: 5,
        load_duration: Duration::from_millis(120),
        watcher_state: WatcherState::Off,
        events_processed: 0,
        last_event_at: None,
        debounce_window_ms: 200,
        overflow_count: 0,
        last_overflow_at: None,
        stale_files_found: 0,
        last_reconcile_at: None,
        partial_parse_files: vec![],
        unexpected_partial_parse_files: vec![],
        expected_vendor_partial_parse_files: vec![],
        expected_generated_partial_parse_files: vec![],
        expected_test_fixture_partial_parse_files: vec![],
        expected_template_dsl_partial_parse_files: vec![],
        expected_framework_partial_parse_files: vec![],
        expected_language_partial_parse_files: vec![],
        failed_files: vec![],
        tier_counts: (8200, 1280, 20),
        local_empty_reason: None,
        untracked_indexed: 0,
    };
    let report = health_report_from_stats("Ready", &stats, 0);
    assert!(
        report.contains("Admission: 9500 files discovered (after gitignore/global excludes)"),
        "should show total discovered count clarified as post-gitignore; got:\n{report}"
    );
    assert!(
        report.contains("Tier 1 (indexed): 8200"),
        "should show Tier 1 count; got:\n{report}"
    );
    assert!(
        report.contains("Tier 2 (metadata only): 1280"),
        "should show Tier 2 count; got:\n{report}"
    );
    assert!(
        report.contains("Tier 3 (hard-skipped): 20"),
        "should show Tier 3 count; got:\n{report}"
    );
}

#[test]
fn test_health_report_shows_reconciliation_and_overflow_stats() {
    use crate::watcher::WatcherState;
    use std::time::{Duration, SystemTime};

    let stats = HealthStats {
        file_count: 1,
        symbol_count: 0,
        parsed_count: 1,
        partial_parse_count: 0,
        unexpected_partial_parse_count: 0,
        expected_vendor_partial_parse_count: 0,
        expected_generated_partial_parse_count: 0,
        expected_test_fixture_partial_parse_count: 0,
        expected_template_dsl_partial_parse_count: 0,
        expected_framework_partial_parse_count: 0,
        expected_language_partial_parse_count: 0,
        failed_count: 0,
        load_duration: Duration::from_millis(10),
        watcher_state: WatcherState::Active,
        events_processed: 7,
        last_event_at: Some(SystemTime::now()),
        debounce_window_ms: 200,
        overflow_count: 2,
        last_overflow_at: Some(SystemTime::now()),
        stale_files_found: 5,
        last_reconcile_at: Some(SystemTime::now()),
        partial_parse_files: vec![],
        unexpected_partial_parse_files: vec![],
        expected_vendor_partial_parse_files: vec![],
        expected_generated_partial_parse_files: vec![],
        expected_test_fixture_partial_parse_files: vec![],
        expected_template_dsl_partial_parse_files: vec![],
        expected_framework_partial_parse_files: vec![],
        expected_language_partial_parse_files: vec![],
        failed_files: vec![],
        tier_counts: (1, 0, 0),
        local_empty_reason: None,
        untracked_indexed: 0,
    };

    let report = health_report_from_stats("Ready", &stats, 0);
    assert!(report.contains("overflows: 2"), "got: {report}");
    assert!(report.contains("reconcile repairs: 5"), "got: {report}");
    assert!(report.contains("last overflow:"), "got: {report}");
    assert!(report.contains("last reconcile:"), "got: {report}");
}

#[test]
fn test_health_report_shows_empty_index_banner_with_reason() {
    let stats = HealthStats {
        file_count: 0,
        symbol_count: 0,
        parsed_count: 0,
        partial_parse_count: 0,
        unexpected_partial_parse_count: 0,
        expected_vendor_partial_parse_count: 0,
        expected_generated_partial_parse_count: 0,
        expected_test_fixture_partial_parse_count: 0,
        expected_template_dsl_partial_parse_count: 0,
        expected_framework_partial_parse_count: 0,
        expected_language_partial_parse_count: 0,
        failed_count: 0,
        load_duration: std::time::Duration::ZERO,
        watcher_state: crate::watcher::WatcherState::Off,
        events_processed: 0,
        last_event_at: None,
        debounce_window_ms: 200,
        overflow_count: 0,
        stale_files_found: 0,
        last_overflow_at: None,
        last_reconcile_at: None,
        partial_parse_files: vec![],
        unexpected_partial_parse_files: vec![],
        expected_vendor_partial_parse_files: vec![],
        expected_generated_partial_parse_files: vec![],
        expected_test_fixture_partial_parse_files: vec![],
        expected_template_dsl_partial_parse_files: vec![],
        expected_framework_partial_parse_files: vec![],
        expected_language_partial_parse_files: vec![],
        failed_files: vec![],
        tier_counts: (0, 0, 0),
        local_empty_reason: Some(
            "no safe project root found — starting with empty index".to_string(),
        ),
        untracked_indexed: 0,
    };
    let report = health_report_from_stats("Ready", &stats, 0);
    assert!(
        report.contains("Empty index"),
        "report should announce empty-index state; got:\n{report}"
    );
    assert!(
        report.contains("no safe project root"),
        "report must surface the reason verbatim; got:\n{report}"
    );
    assert!(
        report.contains("index_folder") || report.contains("--root"),
        "report should suggest a recovery; got:\n{report}"
    );
}

#[test]
fn test_health_report_omits_empty_banner_when_index_populated() {
    let sym = make_symbol("foo", SymbolKind::Function, 0, 1, 3);
    let file = make_file("src/lib.rs", b"fn foo() {}\n", vec![sym]);
    let index = make_index(vec![file]);
    let stats = index.health_stats();
    let report = health_report_from_stats("Ready", &stats, 0);
    assert!(
        !report.contains("Empty index"),
        "report must not show empty-index banner when files exist; got:\n{report}"
    );
}

#[test]
fn test_health_report_idle_watcher_shows_reconcile_repairs() {
    let stats = HealthStats {
        file_count: 100,
        symbol_count: 1000,
        parsed_count: 100,
        partial_parse_count: 0,
        unexpected_partial_parse_count: 0,
        expected_vendor_partial_parse_count: 0,
        expected_generated_partial_parse_count: 0,
        expected_test_fixture_partial_parse_count: 0,
        expected_template_dsl_partial_parse_count: 0,
        expected_framework_partial_parse_count: 0,
        expected_language_partial_parse_count: 0,
        failed_count: 0,
        load_duration: std::time::Duration::from_millis(500),
        watcher_state: crate::watcher::WatcherState::Active,
        events_processed: 0,
        last_event_at: None,
        debounce_window_ms: 200,
        overflow_count: 0,
        stale_files_found: 7,
        last_overflow_at: None,
        last_reconcile_at: Some(std::time::SystemTime::now()),
        partial_parse_files: vec![],
        unexpected_partial_parse_files: vec![],
        expected_vendor_partial_parse_files: vec![],
        expected_generated_partial_parse_files: vec![],
        expected_test_fixture_partial_parse_files: vec![],
        expected_template_dsl_partial_parse_files: vec![],
        expected_framework_partial_parse_files: vec![],
        expected_language_partial_parse_files: vec![],
        failed_files: vec![],
        tier_counts: (100, 0, 0),
        local_empty_reason: None,
        untracked_indexed: 0,
    };
    let report = health_report_from_stats("Ready", &stats, 0);
    assert!(
        report.contains("active (idle; debounce: 200ms"),
        "idle-but-reconciled arm did not fire; rendered: {report}"
    );
    assert!(
        report.contains("reconcile repairs: 7"),
        "reconcile counter not rendered; rendered: {report}"
    );
    assert!(
        !report.contains("(event-driven;"),
        "verbose arm fired instead of idle-but-reconciled; rendered: {report}"
    );
}

#[test]
fn test_health_compact_idle_watcher_shows_reconcile_repairs() {
    use crate::live_index::store::{
        IndexLoadSource, PublishedIndexState, PublishedIndexStatus, SnapshotVerifyState,
    };
    use crate::watcher::{WatcherInfo, WatcherState};
    use std::time::{Duration, SystemTime};

    let published = PublishedIndexState {
        generation: 1,
        status: PublishedIndexStatus::Ready,
        degraded_summary: None,
        file_count: 100,
        parsed_count: 100,
        partial_parse_count: 0,
        unexpected_partial_parse_count: 0,
        expected_vendor_partial_parse_count: 0,
        expected_generated_partial_parse_count: 0,
        expected_test_fixture_partial_parse_count: 0,
        expected_template_dsl_partial_parse_count: 0,
        expected_framework_partial_parse_count: 0,
        expected_language_partial_parse_count: 0,
        failed_count: 0,
        symbol_count: 1000,
        loaded_at_system: SystemTime::now(),
        load_duration: Duration::from_millis(500),
        load_source: IndexLoadSource::FreshLoad,
        snapshot_verify_state: SnapshotVerifyState::NotNeeded,
        is_empty: false,
        partial_parse_files: vec![],
        unexpected_partial_parse_files: vec![],
        expected_vendor_partial_parse_files: vec![],
        expected_generated_partial_parse_files: vec![],
        expected_test_fixture_partial_parse_files: vec![],
        expected_template_dsl_partial_parse_files: vec![],
        expected_framework_partial_parse_files: vec![],
        expected_language_partial_parse_files: vec![],
        failed_files: vec![],
        tier_counts: (100, 0, 0),
        local_empty_reason: None,
        untracked_indexed: 0,
        indexed_root: None,
    };
    let watcher = WatcherInfo {
        state: WatcherState::Active,
        events_processed: 0,
        last_event_at: None,
        debounce_window_ms: 200,
        overflow_count: 0,
        last_overflow_at: None,
        stale_files_found: 7,
        last_reconcile_at: Some(SystemTime::now()),
        last_degraded_publication: None,
    };
    let report = health_report_compact_from_published_state(&published, &watcher, 0);
    assert!(
        report.contains("repairs: 7"),
        "compact idle watcher line must surface reconcile repairs even when no events fired; got:\n{report}"
    );
}

#[test]
fn test_health_compact_watcher_starting() {
    // The compact health line must also distinguish a starting watcher from an
    // off one, mirroring the full health report.
    use crate::live_index::store::{
        IndexLoadSource, PublishedIndexState, PublishedIndexStatus, SnapshotVerifyState,
    };
    use crate::watcher::{WatcherInfo, WatcherState};
    use std::time::{Duration, SystemTime};

    let published = PublishedIndexState {
        generation: 1,
        status: PublishedIndexStatus::Ready,
        degraded_summary: None,
        file_count: 100,
        parsed_count: 100,
        partial_parse_count: 0,
        unexpected_partial_parse_count: 0,
        expected_vendor_partial_parse_count: 0,
        expected_generated_partial_parse_count: 0,
        expected_test_fixture_partial_parse_count: 0,
        expected_template_dsl_partial_parse_count: 0,
        expected_framework_partial_parse_count: 0,
        expected_language_partial_parse_count: 0,
        failed_count: 0,
        symbol_count: 1000,
        loaded_at_system: SystemTime::now(),
        load_duration: Duration::from_millis(500),
        load_source: IndexLoadSource::FreshLoad,
        snapshot_verify_state: SnapshotVerifyState::NotNeeded,
        is_empty: false,
        partial_parse_files: vec![],
        unexpected_partial_parse_files: vec![],
        expected_vendor_partial_parse_files: vec![],
        expected_generated_partial_parse_files: vec![],
        expected_test_fixture_partial_parse_files: vec![],
        expected_template_dsl_partial_parse_files: vec![],
        expected_framework_partial_parse_files: vec![],
        expected_language_partial_parse_files: vec![],
        failed_files: vec![],
        tier_counts: (100, 0, 0),
        local_empty_reason: None,
        untracked_indexed: 0,
        indexed_root: None,
    };
    let watcher = WatcherInfo {
        state: WatcherState::Starting,
        ..WatcherInfo::default()
    };
    let report = health_report_compact_from_published_state(&published, &watcher, 0);
    assert!(
        report.contains("Watcher: starting (registering filesystem watch)"),
        "compact health must render starting watcher distinctly; got:\n{report}"
    );
    assert!(
        !report.contains("Watcher: off"),
        "compact starting watcher must not render as off; got:\n{report}"
    );
}

mod health_report_consistency {
    use super::*;
    use crate::live_index::HealthStats;
    use crate::live_index::store::{
        IndexLoadSource, PublishedIndexState, PublishedIndexStatus, SnapshotVerifyState,
    };
    use crate::watcher::{WatcherInfo, WatcherState};
    use std::time::{Duration, SystemTime};

    fn published(load_duration: Duration) -> PublishedIndexState {
        PublishedIndexState {
            generation: 1,
            status: PublishedIndexStatus::Ready,
            degraded_summary: None,
            file_count: 100,
            parsed_count: 100,
            partial_parse_count: 0,
            unexpected_partial_parse_count: 0,
            expected_vendor_partial_parse_count: 0,
            expected_generated_partial_parse_count: 0,
            expected_test_fixture_partial_parse_count: 0,
            expected_template_dsl_partial_parse_count: 0,
            expected_framework_partial_parse_count: 0,
            expected_language_partial_parse_count: 0,
            failed_count: 0,
            partial_parse_files: vec![],
            unexpected_partial_parse_files: vec![],
            expected_vendor_partial_parse_files: vec![],
            expected_generated_partial_parse_files: vec![],
            expected_test_fixture_partial_parse_files: vec![],
            expected_template_dsl_partial_parse_files: vec![],
            expected_framework_partial_parse_files: vec![],
            expected_language_partial_parse_files: vec![],
            failed_files: vec![],
            symbol_count: 1000,
            loaded_at_system: SystemTime::now(),
            load_duration,
            load_source: IndexLoadSource::FreshLoad,
            snapshot_verify_state: SnapshotVerifyState::NotNeeded,
            is_empty: false,
            tier_counts: (100, 0, 0),
            local_empty_reason: None,
            untracked_indexed: 0,
            indexed_root: None,
        }
    }

    fn stats_from(published: &PublishedIndexState, watcher: &WatcherInfo) -> HealthStats {
        HealthStats {
            file_count: published.file_count,
            symbol_count: published.symbol_count,
            parsed_count: published.parsed_count,
            partial_parse_count: published.partial_parse_count,
            unexpected_partial_parse_count: published.unexpected_partial_parse_count,
            expected_vendor_partial_parse_count: published.expected_vendor_partial_parse_count,
            expected_generated_partial_parse_count: published
                .expected_generated_partial_parse_count,
            expected_test_fixture_partial_parse_count: published
                .expected_test_fixture_partial_parse_count,
            expected_template_dsl_partial_parse_count: published
                .expected_template_dsl_partial_parse_count,
            expected_framework_partial_parse_count: published
                .expected_framework_partial_parse_count,
            expected_language_partial_parse_count: published.expected_language_partial_parse_count,
            failed_count: published.failed_count,
            load_duration: published.load_duration,
            watcher_state: watcher.state.clone(),
            events_processed: watcher.events_processed,
            last_event_at: watcher.last_event_at,
            debounce_window_ms: watcher.debounce_window_ms,
            overflow_count: watcher.overflow_count,
            last_overflow_at: watcher.last_overflow_at,
            stale_files_found: watcher.stale_files_found,
            last_reconcile_at: watcher.last_reconcile_at,
            partial_parse_files: published.partial_parse_files.clone(),
            unexpected_partial_parse_files: published.unexpected_partial_parse_files.clone(),
            expected_vendor_partial_parse_files: published
                .expected_vendor_partial_parse_files
                .clone(),
            expected_generated_partial_parse_files: published
                .expected_generated_partial_parse_files
                .clone(),
            expected_test_fixture_partial_parse_files: published
                .expected_test_fixture_partial_parse_files
                .clone(),
            expected_template_dsl_partial_parse_files: published
                .expected_template_dsl_partial_parse_files
                .clone(),
            expected_framework_partial_parse_files: published
                .expected_framework_partial_parse_files
                .clone(),
            expected_language_partial_parse_files: published
                .expected_language_partial_parse_files
                .clone(),
            failed_files: published.failed_files.clone(),
            tier_counts: published.tier_counts,
            local_empty_reason: published.local_empty_reason.clone(),
            untracked_indexed: published.untracked_indexed,
        }
    }

    fn watcher_line(report: &str) -> &str {
        report
            .lines()
            .find(|line| line.starts_with("Watcher:"))
            .expect("health report should include a Watcher line")
    }

    fn watcher_classification(report: &str) -> &'static str {
        let line = watcher_line(report);
        if line.contains("local-fallback") {
            "local-fallback"
        } else if line.contains("starting") {
            "starting"
        } else if line.contains("degraded") {
            "degraded"
        } else if line.contains("active/idle") || line.contains("active (idle; event-driven") {
            "active-idle"
        } else if line.contains("active (idle;")
            || (line.contains("active (events: 0")
                && line.contains("repairs:")
                && !line.contains("repairs: 0"))
        {
            "active-idle-reconciled"
        } else if line.contains("active (event-driven") || line.contains("active (events:") {
            "active-event-driven"
        } else if line.contains("off") {
            "off"
        } else {
            panic!("unclassified watcher line: {line}");
        }
    }

    fn load_duration_ms(report: &str) -> &str {
        let loaded = report
            .lines()
            .find(|line| line.contains("Loaded"))
            .expect("health report should include load duration");
        let marker = if let Some(rest) = loaded.split_once("Loaded in: ") {
            rest.1
        } else {
            loaded
                .split_once("Loaded: ")
                .expect("health report should include a recognized load label")
                .1
        };
        marker
            .split("ms")
            .next()
            .expect("load duration should end in ms")
    }

    #[test]
    fn both_paths_agree_on_watcher_state_and_load_time() {
        let now = SystemTime::now();
        let cases = [
            (
                "active idle",
                WatcherInfo {
                    state: WatcherState::Active,
                    events_processed: 0,
                    last_event_at: None,
                    debounce_window_ms: 200,
                    ..WatcherInfo::default()
                },
                "active-idle",
            ),
            (
                "active idle with repairs",
                WatcherInfo {
                    state: WatcherState::Active,
                    events_processed: 0,
                    last_event_at: None,
                    debounce_window_ms: 200,
                    stale_files_found: 7,
                    last_reconcile_at: Some(now),
                    ..WatcherInfo::default()
                },
                "active-idle-reconciled",
            ),
            (
                "active with events",
                WatcherInfo {
                    state: WatcherState::Active,
                    events_processed: 3,
                    last_event_at: Some(now),
                    debounce_window_ms: 200,
                    ..WatcherInfo::default()
                },
                "active-event-driven",
            ),
            (
                "degraded",
                WatcherInfo {
                    state: WatcherState::Degraded,
                    events_processed: 2,
                    overflow_count: 1,
                    last_overflow_at: Some(now),
                    debounce_window_ms: 200,
                    ..WatcherInfo::default()
                },
                "degraded",
            ),
            (
                "starting",
                WatcherInfo {
                    state: WatcherState::Starting,
                    debounce_window_ms: 200,
                    ..WatcherInfo::default()
                },
                "starting",
            ),
            (
                "off",
                WatcherInfo {
                    state: WatcherState::Off,
                    debounce_window_ms: 200,
                    ..WatcherInfo::default()
                },
                "off",
            ),
            (
                "local fallback",
                WatcherInfo {
                    state: WatcherState::Off,
                    debounce_window_ms: 0,
                    ..WatcherInfo::default()
                },
                "local-fallback",
            ),
        ];

        for (name, watcher, expected_classification) in cases {
            let published = published(Duration::from_millis(457));
            let stats = stats_from(&published, &watcher);
            let full = health_report_from_stats(published.status_label(), &stats, 0);
            let compact = health_report_compact_from_published_state(&published, &watcher, 0);

            assert_eq!(
                watcher_classification(&full),
                expected_classification,
                "full health watcher classification mismatch for {name}; report:\n{full}"
            );
            assert_eq!(
                watcher_classification(&compact),
                expected_classification,
                "compact health watcher classification mismatch for {name}; report:\n{compact}"
            );
            assert_eq!(
                load_duration_ms(&full),
                load_duration_ms(&compact),
                "load duration drift for {name}; full:\n{full}\ncompact:\n{compact}"
            );
        }
    }
}

#[test]
fn health_renders_rejected_stale_mutations_counter() {
    use crate::live_index::store::{
        IndexLoadSource, PublishedIndexState, PublishedIndexStatus, SnapshotVerifyState,
    };
    use crate::watcher::{WatcherInfo, WatcherState};
    use std::time::{Duration, SystemTime};

    let published = PublishedIndexState {
        generation: 1,
        status: PublishedIndexStatus::Ready,
        degraded_summary: None,
        file_count: 3,
        parsed_count: 3,
        partial_parse_count: 0,
        unexpected_partial_parse_count: 0,
        expected_vendor_partial_parse_count: 0,
        expected_generated_partial_parse_count: 0,
        expected_test_fixture_partial_parse_count: 0,
        expected_template_dsl_partial_parse_count: 0,
        expected_framework_partial_parse_count: 0,
        expected_language_partial_parse_count: 0,
        failed_count: 0,
        partial_parse_files: vec![],
        unexpected_partial_parse_files: vec![],
        expected_vendor_partial_parse_files: vec![],
        expected_generated_partial_parse_files: vec![],
        expected_test_fixture_partial_parse_files: vec![],
        expected_template_dsl_partial_parse_files: vec![],
        expected_framework_partial_parse_files: vec![],
        expected_language_partial_parse_files: vec![],
        failed_files: vec![],
        symbol_count: 9,
        loaded_at_system: SystemTime::now(),
        load_duration: Duration::from_millis(25),
        load_source: IndexLoadSource::FreshLoad,
        snapshot_verify_state: SnapshotVerifyState::NotNeeded,
        is_empty: false,
        tier_counts: (3, 0, 0),
        local_empty_reason: None,
        untracked_indexed: 0,
        indexed_root: None,
    };
    let watcher = WatcherInfo {
        state: WatcherState::Off,
        ..WatcherInfo::default()
    };

    let full = health_report_from_published_state(&published, &watcher, 7);
    let compact = health_report_compact_from_published_state(&published, &watcher, 7);

    assert!(
        full.contains("Stale-mutation rejections: 7"),
        "full health must render rejected stale mutation telemetry; got:\n{full}"
    );
    assert!(
        compact.contains("Stale-mutation rejections: 7"),
        "compact health must render rejected stale mutation telemetry; got:\n{compact}"
    );
}

#[test]
fn test_around_match_occurrence_selects_requested_match() {
    let content = b"line one\nTODO first\nline three\nTODO second\nline five";
    let (key, file) = make_file("src/main.rs", content, vec![]);
    let index = make_index(vec![(key, file)]);

    let result = file_content_from_indexed_file_with_context(
        index.capture_shared_file("src/main.rs").unwrap().as_ref(),
        search::ContentContext::around_match_occurrence("todo", Some(2), Some(1), false, false),
    );

    assert_eq!(result, "3: line three\n4: TODO second\n5: line five");
}

#[test]
fn test_around_match_occurrence_reports_available_lines() {
    let content = b"line one\nTODO first\nline three";
    let (key, file) = make_file("src/main.rs", content, vec![]);
    let index = make_index(vec![(key, file)]);

    let result = file_content_from_indexed_file_with_context(
        index.capture_shared_file("src/main.rs").unwrap().as_ref(),
        search::ContentContext::around_match_occurrence("todo", Some(2), Some(1), false, false),
    );

    assert_eq!(
        result,
        "Match occurrence 2 for 'todo' not found in src/main.rs; 1 match(es) available at lines 2"
    );
}

// --- what_changed_result tests ---

#[test]
fn test_what_changed_since_far_past_lists_all_files() {
    let sym = make_symbol("foo", SymbolKind::Function, 0, 1, 3);
    let (key, file) = make_file("src/lib.rs", b"fn foo() {}", vec![sym]);
    let index = make_index(vec![(key, file)]);
    // since_ts=0 (epoch) is before index was loaded
    let result = what_changed_result(&index, 0);
    assert!(
        result.contains("src/lib.rs"),
        "should list all files: {result}"
    );
}

#[test]
fn test_what_changed_since_far_future_returns_no_changes() {
    let (key, file) = make_file("src/lib.rs", b"fn foo() {}", vec![]);
    let index = make_index(vec![(key, file)]);
    // since_ts=far future — no changes
    let result = what_changed_result(&index, i64::MAX);
    assert_eq!(result, "No changes detected since last index load.");
}

#[test]
fn test_what_changed_timestamp_view_matches_live_index_output() {
    let (k1, f1) = make_file("src/z.rs", b"fn z() {}", vec![]);
    let (k2, f2) = make_file("src/a.rs", b"fn a() {}", vec![]);
    let index = make_index(vec![(k1, f1), (k2, f2)]);

    let live_result = what_changed_result(&index, 0);
    let captured_result =
        what_changed_timestamp_view(&index.capture_what_changed_timestamp_view(), 0);

    assert_eq!(captured_result, live_result);
}

#[test]
fn test_what_changed_paths_result_sorts_and_deduplicates() {
    let result = what_changed_paths_result(
        &[
            "src\\b.rs".to_string(),
            "src/a.rs".to_string(),
            "src/a.rs".to_string(),
        ],
        "No git changes detected.",
    );
    assert_eq!(result, "src/a.rs\nsrc/b.rs");
}

#[test]
fn test_what_changed_paths_result_caps_large_listing() {
    // Fix 3: a large changed-path listing (100 KB on a real repo) must be bounded
    // with the house truncation marker + an omitted count, not dumped whole.
    let paths: Vec<String> = (0..250).map(|i| format!("src/f{i:04}.rs")).collect();
    let result = what_changed_paths_result(&paths, "No git changes detected.");

    let lines: Vec<&str> = result.lines().collect();
    // 200 path lines + 1 truncation notice line.
    assert_eq!(
        lines.len(),
        201,
        "must cap to 200 paths + one notice: {result}"
    );
    assert!(
        lines.last().unwrap().contains("[truncated]"),
        "must disclose truncation with the house marker: {result}"
    );
    assert!(
        result.contains("200 of 250 paths shown; 50 more omitted"),
        "must disclose the omitted count: {result}"
    );
}

#[test]
fn test_search_files_resolve_result_view_returns_exact_path() {
    let view = SearchFilesResolveView::Resolved {
        path: "src/protocol/tools.rs".to_string(),
    };

    assert_eq!(
        search_files_resolve_result_view(&view),
        "src/protocol/tools.rs"
    );
}

#[test]
fn test_search_files_resolve_result_view_formats_ambiguous_output() {
    let view = SearchFilesResolveView::Ambiguous {
        hint: "lib.rs".to_string(),
        matches: vec!["src/lib.rs".to_string(), "tests/lib.rs".to_string()],
        overflow_count: 1,
    };

    let result = search_files_resolve_result_view(&view);

    assert!(result.contains("Ambiguous path hint 'lib.rs' (3 matches)"));
    assert!(result.contains("  src/lib.rs"));
    assert!(result.contains("  tests/lib.rs"));
    assert!(result.contains("  ... and 1 more"));
}

#[test]
fn test_search_files_resolve_result_view_not_found() {
    let view = SearchFilesResolveView::NotFound {
        hint: "README.md".to_string(),
    };

    assert_eq!(
        search_files_resolve_result_view(&view),
        "No indexed source path matched 'README.md'. Try search_files(query=\"README.md\") without resolve=true for fuzzy matches, or check the path with get_repo_map(detail=\"tree\")."
    );
}

#[test]
fn test_search_files_result_view_groups_ranked_paths() {
    let view = SearchFilesView::Found {
        query: "tools.rs".to_string(),
        total_matches: 3,
        overflow_count: 1,
        hits: vec![
            crate::live_index::SearchFilesHit {
                tier: SearchFilesTier::StrongPath,
                path: "src/protocol/tools.rs".to_string(),
                coupling_score: None,
                shared_commits: None,
                metadata_reason: None,
            },
            crate::live_index::SearchFilesHit {
                tier: SearchFilesTier::Basename,
                path: "src/sidecar/tools.rs".to_string(),
                coupling_score: None,
                shared_commits: None,
                metadata_reason: None,
            },
            crate::live_index::SearchFilesHit {
                tier: SearchFilesTier::LoosePath,
                path: "src/protocol/tools_helper.rs".to_string(),
                coupling_score: None,
                shared_commits: None,
                metadata_reason: None,
            },
        ],
    };

    let result = search_files_result_view(&view);

    assert!(result.contains("3 matching files"));
    assert!(result.contains("── Strong path matches ──"));
    assert!(result.contains("  src/protocol/tools.rs"));
    assert!(result.contains("── Basename matches ──"));
    assert!(result.contains("  src/sidecar/tools.rs"));
    assert!(result.contains("── Loose path matches ──"));
    assert!(result.contains("  src/protocol/tools_helper.rs"));
    assert!(result.contains("... and 1 more"));
}

#[test]
fn test_search_files_result_view_not_found() {
    let view = SearchFilesView::NotFound {
        query: "README.md".to_string(),
    };

    assert_eq!(
        search_files_result_view(&view),
        "No indexed source files matching 'README.md'"
    );
}

#[test]
fn test_search_files_result_view_renders_metadata_only_section() {
    let view = SearchFilesView::Found {
        query: "package-lock".to_string(),
        total_matches: 2,
        overflow_count: 0,
        hits: vec![
            crate::live_index::SearchFilesHit {
                tier: SearchFilesTier::StrongPath,
                path: "src/loader.rs".to_string(),
                coupling_score: None,
                shared_commits: None,
                metadata_reason: None,
            },
            crate::live_index::SearchFilesHit {
                tier: SearchFilesTier::MetadataOnly,
                path: "backend/package-lock.json".to_string(),
                coupling_score: None,
                shared_commits: None,
                metadata_reason: Some("lockfile".to_string()),
            },
        ],
    };

    let result = search_files_result_view(&view);

    assert!(result.contains("── Metadata-only paths (Tier-2: not parsed) ──"));
    assert!(
        result.contains("  backend/package-lock.json  [metadata-only: lockfile]"),
        "metadata-only hit must carry its reason label: {result}"
    );
    // The metadata section must come AFTER the strong-path section.
    let strong_idx = result.find("── Strong path matches ──").unwrap();
    let metadata_idx = result
        .find("── Metadata-only paths (Tier-2: not parsed) ──")
        .unwrap();
    assert!(
        strong_idx < metadata_idx,
        "metadata-only section must render below source sections: {result}"
    );
}

#[test]
fn test_search_files_resolve_result_view_metadata_only() {
    let view = SearchFilesResolveView::ResolvedMetadataOnly {
        path: "backend/package-lock.json".to_string(),
        reason: "lockfile".to_string(),
    };

    assert_eq!(
        search_files_resolve_result_view(&view),
        "backend/package-lock.json  [metadata-only: lockfile]"
    );
}

// --- file_content tests ---

#[test]
fn test_file_content_full() {
    let content = b"fn main() {\n    println!(\"hi\");\n}";
    let (key, file) = make_file("src/main.rs", content, vec![]);
    let index = make_index(vec![(key, file)]);
    let result = file_content(&index, "src/main.rs", None, None);
    assert!(result.contains("fn main()"), "should return full content");
    assert!(result.contains("println!"), "should return full content");
}

#[test]
fn test_file_content_line_range() {
    let content = b"line 1\nline 2\nline 3\nline 4\nline 5";
    let (key, file) = make_file("src/main.rs", content, vec![]);
    let index = make_index(vec![(key, file)]);
    // Lines 2-4 (1-indexed)
    let result = file_content(&index, "src/main.rs", Some(2), Some(4));
    assert!(!result.contains("line 1"), "should not include line 1");
    assert!(result.contains("line 2"), "should include line 2");
    assert!(result.contains("line 3"), "should include line 3");
    assert!(result.contains("line 4"), "should include line 4");
    assert!(!result.contains("line 5"), "should not include line 5");
}

#[test]
fn test_file_content_not_found() {
    let index = empty_index();
    let result = file_content(&index, "nonexistent.rs", None, None);
    assert_eq!(result, "File not found: nonexistent.rs");
}

#[test]
fn test_file_outline_from_indexed_file_matches_live_index_output() {
    let (key, file) = make_file(
        "src/main.rs",
        b"fn main() {}",
        vec![
            make_symbol("main", SymbolKind::Function, 0, 0, 0),
            make_symbol("helper", SymbolKind::Function, 1, 1, 1),
        ],
    );
    let index = make_index(vec![(key, file)]);

    let live_result = file_outline(&index, "src/main.rs");
    let shared_result =
        file_outline_from_indexed_file(index.capture_shared_file("src/main.rs").unwrap().as_ref());

    assert_eq!(shared_result, live_result);
}

#[test]
fn test_symbol_detail_from_indexed_file_matches_live_index_output() {
    let content = b"fn helper() {}\nfn target() {}\n";
    let (key, file) = make_file(
        "src/main.rs",
        content,
        vec![
            make_symbol_with_bytes("helper", SymbolKind::Function, 0, 0, 0, 0, 13),
            make_symbol_with_bytes("target", SymbolKind::Function, 0, 1, 1, 14, 27),
        ],
    );
    let index = make_index(vec![(key, file)]);

    let live_result = symbol_detail(&index, "src/main.rs", "target", None);
    let shared_result = symbol_detail_from_indexed_file(
        index.capture_shared_file("src/main.rs").unwrap().as_ref(),
        "target",
        None,
        None,
    );

    assert_eq!(shared_result, live_result);
}

#[test]
fn test_symbol_detail_numbers_long_bodies_with_file_line_numbers() {
    let mut content = String::from("// pad\n// pad\n");
    let start = content.len();
    content.push_str("fn big() {\n");
    for _ in 0..21 {
        content.push_str("    x;\n");
    }
    content.push_str("}\n");
    let end = content.len() - 1;
    // Lines 3..=25 (1-based) -> 0-based 2..=24.
    let (key, file) = make_file(
        "src/big.rs",
        content.as_bytes(),
        vec![make_symbol_with_bytes(
            "big",
            SymbolKind::Function,
            0,
            2,
            24,
            start as u32,
            end as u32,
        )],
    );
    let index = make_index(vec![(key, file)]);
    let shared = index.capture_shared_file("src/big.rs").unwrap();

    let default = symbol_detail_from_indexed_file_with(shared.as_ref(), "big", None, None, None);
    let lines: Vec<&str> = default.lines().collect();
    assert_eq!(lines[0], "3: fn big() {");
    assert_eq!(lines[1], "4:     x;");
    assert_eq!(lines[22], "25: }");
    assert!(lines[23].starts_with("[fn, lines 3-25"), "{default}");

    let off = symbol_detail_from_indexed_file_with(shared.as_ref(), "big", None, None, Some(false));
    assert!(off.starts_with("fn big() {\n    x;"), "{off}");
    assert_eq!(
        off,
        symbol_detail_from_indexed_file(shared.as_ref(), "big", None, None)
    );
}

#[test]
fn test_format_tool_token_breakdown_has_no_multiplier_and_labels_estimates() {
    let details = vec![
        ("get_symbol".to_string(), 100u64, 400u64),
        ("search_symbols".to_string(), 50u64, 150u64),
    ];
    let out = format_tool_token_breakdown(&details);

    assert!(out.contains("Tokens served: 150"), "{out}");
    assert!(!out.contains("Efficiency"), "{out}");
    assert!(!out.contains("reduction"), "{out}");
    assert!(
        !regex::Regex::new(r"\d+(\.\d+)?x\b").unwrap().is_match(&out),
        "no Nx multiplier may appear: {out}"
    );
    for line in out.lines().filter(|l| l.contains("saved")) {
        assert!(
            line.to_lowercase().contains("estimated"),
            "unlabelled `saved`: {line}"
        );
    }
    assert!(out.contains("windowed-read baseline"), "{out}");
    assert!(out.contains("grep+windows listing baseline"), "{out}");
    assert!(
        format_token_savings(&crate::sidecar::StatsSnapshot {
            read_fires: 1,
            read_saved_tokens: 10,
            edit_fires: 0,
            edit_saved_tokens: 0,
            write_fires: 0,
            grep_fires: 1,
            grep_saved_tokens: 5,
        })
        .lines()
        .filter(|l| l.contains("saved"))
        .all(|l| l.contains("estimated"))
    );
}

#[test]
fn test_file_content_view_matches_live_index_output() {
    let content = b"line 1\nline 2\nline 3\nline 4\nline 5";
    let (key, file) = make_file("src/main.rs", content, vec![]);
    let index = make_index(vec![(key, file)]);

    let live_result = file_content(&index, "src/main.rs", Some(2), Some(4));
    let captured_result = file_content_view(
        &index.capture_file_content_view("src/main.rs").unwrap(),
        Some(2),
        Some(4),
    );

    assert_eq!(captured_result, live_result);
}

#[test]
fn test_file_content_from_indexed_file_matches_live_index_output() {
    let content = b"line 1\nline 2\nline 3\nline 4\nline 5";
    let (key, file) = make_file("src/main.rs", content, vec![]);
    let index = make_index(vec![(key, file)]);

    let live_result = file_content(&index, "src/main.rs", Some(2), Some(4));
    let shared_result = file_content_from_indexed_file(
        index.capture_shared_file("src/main.rs").unwrap().as_ref(),
        Some(2),
        Some(4),
    );

    assert_eq!(shared_result, live_result);
}

#[test]
fn test_file_content_from_indexed_file_with_context_renders_numbered_full_read() {
    let content = b"line 1\nline 2\nline 3";
    let (key, file) = make_file("src/main.rs", content, vec![]);
    let index = make_index(vec![(key, file)]);

    let result = file_content_from_indexed_file_with_context(
        index.capture_shared_file("src/main.rs").unwrap().as_ref(),
        search::ContentContext::line_range_with_format(None, None, true, false),
    );

    assert_eq!(result, "1: line 1\n2: line 2\n3: line 3");
}

#[test]
fn test_file_content_from_indexed_file_with_context_renders_headered_range_read() {
    let content = b"line 1\nline 2\nline 3\nline 4";
    let (key, file) = make_file("src/main.rs", content, vec![]);
    let index = make_index(vec![(key, file)]);

    let result = file_content_from_indexed_file_with_context(
        index.capture_shared_file("src/main.rs").unwrap().as_ref(),
        search::ContentContext::line_range_with_format(Some(2), Some(3), true, true),
    );

    assert_eq!(result, "src/main.rs [lines 2-3]\n2: line 2\n3: line 3");
}

#[test]
fn test_file_content_from_indexed_file_with_context_renders_numbered_around_line_excerpt() {
    let content = b"line 1\nline 2\nline 3\nline 4\nline 5";
    let (key, file) = make_file("src/main.rs", content, vec![]);
    let index = make_index(vec![(key, file)]);

    let result = file_content_from_indexed_file_with_context(
        index.capture_shared_file("src/main.rs").unwrap().as_ref(),
        search::ContentContext::around_line(3, Some(1), false, false),
    );

    assert_eq!(result, "2: line 2\n3: line 3\n4: line 4");
}

#[test]
fn test_file_content_from_indexed_file_with_context_renders_numbered_around_match_excerpt() {
    let content = b"line 1\nTODO first\nline 3\nTODO second\nline 5";
    let (key, file) = make_file("src/main.rs", content, vec![]);
    let index = make_index(vec![(key, file)]);

    let result = file_content_from_indexed_file_with_context(
        index.capture_shared_file("src/main.rs").unwrap().as_ref(),
        search::ContentContext::around_match("todo", Some(1), false, false),
    );

    assert_eq!(result, "1: line 1\n2: TODO first\n3: line 3");
}

#[test]
fn test_file_content_from_indexed_file_with_context_renders_chunked_excerpt_header() {
    let content = b"line 1\nline 2\nline 3\nline 4\nline 5";
    let (key, file) = make_file("src/main.rs", content, vec![]);
    let index = make_index(vec![(key, file)]);

    let result = file_content_from_indexed_file_with_context(
        index.capture_shared_file("src/main.rs").unwrap().as_ref(),
        search::ContentContext::chunk(2, 2),
    );

    assert_eq!(
        result,
        "src/main.rs [chunk 2/3, lines 3-4]\n3: line 3\n4: line 4"
    );
}

#[test]
fn test_file_content_from_indexed_file_with_context_reports_out_of_range_chunk() {
    let content = b"line 1\nline 2\nline 3";
    let (key, file) = make_file("src/main.rs", content, vec![]);
    let index = make_index(vec![(key, file)]);

    let result = file_content_from_indexed_file_with_context(
        index.capture_shared_file("src/main.rs").unwrap().as_ref(),
        search::ContentContext::chunk(3, 2),
    );

    assert_eq!(result, "Chunk 3 out of range for src/main.rs (2 chunks)");
}

#[test]
fn test_file_content_from_indexed_file_with_context_renders_around_symbol_excerpt() {
    let content = b"line 1\nfn connect() {}\nline 3";
    let (key, file) = make_file(
        "src/main.rs",
        content,
        vec![make_symbol("connect", SymbolKind::Function, 0, 1, 1)],
    );
    let index = make_index(vec![(key, file)]);

    let result = file_content_from_indexed_file_with_context(
        index.capture_shared_file("src/main.rs").unwrap().as_ref(),
        search::ContentContext::around_symbol("connect", None, Some(1)),
    );

    assert_eq!(result, "1: line 1\n2: fn connect() {}\n3: line 3");
}

#[test]
fn test_file_content_from_indexed_file_with_context_reports_ambiguous_around_symbol() {
    let content = b"fn connect() {}\nline 2\nfn connect() {}";
    let (key, file) = make_file(
        "src/main.rs",
        content,
        vec![
            make_symbol("connect", SymbolKind::Function, 0, 0, 0),
            make_symbol("connect", SymbolKind::Function, 0, 2, 2),
        ],
    );
    let index = make_index(vec![(key, file)]);

    let result = file_content_from_indexed_file_with_context(
        index.capture_shared_file("src/main.rs").unwrap().as_ref(),
        search::ContentContext::around_symbol("connect", None, Some(1)),
    );

    assert_eq!(
        result,
        "Ambiguous symbol selector for connect in src/main.rs; pass `symbol_line` to disambiguate. Candidates: 0, 2"
    );
}

#[test]
fn test_file_content_from_indexed_file_with_context_around_symbol_line_selects_exact_match() {
    let content = b"fn connect() {}\nline 2\nfn connect() {}";
    let (key, file) = make_file(
        "src/main.rs",
        content,
        vec![
            make_symbol("connect", SymbolKind::Function, 0, 0, 0),
            make_symbol("connect", SymbolKind::Function, 0, 2, 2),
        ],
    );
    let index = make_index(vec![(key, file)]);

    let result = file_content_from_indexed_file_with_context(
        index.capture_shared_file("src/main.rs").unwrap().as_ref(),
        search::ContentContext::around_symbol("connect", Some(3), Some(0)),
    );

    assert_eq!(result, "3: fn connect() {}");
}

// --- B2: around_symbol returns full indexed span ---

#[test]
fn test_around_symbol_returns_full_multiline_body() {
    // 25-line function to verify we get the full body, not just 3-7 lines
    let mut lines_vec: Vec<String> = Vec::new();
    lines_vec.push("// preamble".to_string());
    lines_vec.push("fn big_function() {".to_string());
    for i in 0..20 {
        lines_vec.push(format!("    let x{i} = {i};"));
    }
    lines_vec.push("}".to_string());
    lines_vec.push("// postamble".to_string());
    let content_str = lines_vec.join("\n");
    let content = content_str.as_bytes();

    // Symbol spans lines 1..22 (0-indexed), i.e. "fn big_function() {" through "}"
    let (key, file) = make_file(
        "src/main.rs",
        content,
        vec![make_symbol("big_function", SymbolKind::Function, 0, 1, 22)],
    );
    let index = make_index(vec![(key, file)]);

    let result = file_content_from_indexed_file_with_context(
        index.capture_shared_file("src/main.rs").unwrap().as_ref(),
        search::ContentContext::around_symbol("big_function", None, None),
    );

    let result_lines: Vec<&str> = result.lines().collect();
    // Symbol is lines 2..23 (1-indexed), default context_lines=0
    assert_eq!(
        result_lines.len(),
        22,
        "should return all 22 lines of the symbol"
    );
    assert!(result_lines[0].contains("fn big_function()"));
    assert!(result_lines[21].contains("}"));
}

#[test]
fn test_around_symbol_with_max_lines_truncates() {
    let content =
        b"line 1\nfn connect() {\n    let a = 1;\n    let b = 2;\n    let c = 3;\n}\nline 7";
    let (key, file) = make_file(
        "src/main.rs",
        content,
        // Symbol spans lines 1..5 (0-indexed), i.e. 6 lines: "fn connect() {" through "}"
        vec![make_symbol("connect", SymbolKind::Function, 0, 1, 5)],
    );
    let index = make_index(vec![(key, file)]);

    let result = file_content_from_indexed_file_with_context(
        index.capture_shared_file("src/main.rs").unwrap().as_ref(),
        search::ContentContext::around_symbol_with_max_lines(
            "connect",
            None,
            None,
            Some(3),
            false,
            false,
        ),
    );

    let result_lines: Vec<&str> = result.lines().collect();
    assert_eq!(result_lines.len(), 4); // 3 content lines + truncation hint
    assert!(result_lines[0].contains("fn connect()"));
    assert!(result_lines[3].contains("[truncated] Truncated at ~3 lines."));
    assert!(result_lines[3].contains("showing first 3"));
}

#[test]
fn test_around_symbol_context_lines_extends_range() {
    let content = b"line 1\nline 2\nfn connect() {\n    body;\n}\nline 6\nline 7";
    let (key, file) = make_file(
        "src/main.rs",
        content,
        // Symbol spans lines 2..4 (0-indexed)
        vec![make_symbol("connect", SymbolKind::Function, 0, 2, 4)],
    );
    let index = make_index(vec![(key, file)]);

    // context_lines=2 should add 2 lines before and after the symbol
    let result = file_content_from_indexed_file_with_context(
        index.capture_shared_file("src/main.rs").unwrap().as_ref(),
        search::ContentContext::around_symbol("connect", None, Some(2)),
    );

    let result_lines: Vec<&str> = result.lines().collect();
    // Symbol is lines 3-5 (1-indexed), context extends to 1-7
    assert_eq!(result_lines.len(), 7);
    assert!(result_lines[0].contains("line 1"));
    assert!(result_lines[6].contains("line 7"));
}

#[test]
fn test_around_symbol_not_found_returns_error() {
    let content = b"fn connect() {}\nline 2";
    let (key, file) = make_file(
        "src/main.rs",
        content,
        vec![make_symbol("connect", SymbolKind::Function, 0, 0, 0)],
    );
    let index = make_index(vec![(key, file)]);

    let result = file_content_from_indexed_file_with_context(
        index.capture_shared_file("src/main.rs").unwrap().as_ref(),
        search::ContentContext::around_symbol("nonexistent", None, None),
    );

    assert!(
        result.contains("No symbol")
            || result.contains("not found")
            || result.contains("Not found"),
        "should indicate symbol not found, got: {result}"
    );
    assert!(
        result.contains("nonexistent"),
        "error should name the missing symbol, got: {result}"
    );
}

#[test]
fn test_around_symbol_includes_doc_comments_in_indexed_range() {
    // Doc comment is on line 0, function signature on line 1, body on lines 2-3
    let content = b"/// Doc comment\nfn connect() {\n    body;\n}\nline 5";
    let (key, file) = make_file(
        "src/main.rs",
        content,
        // Symbol range includes the doc comment line (0..3)
        vec![make_symbol("connect", SymbolKind::Function, 0, 0, 3)],
    );
    let index = make_index(vec![(key, file)]);

    let result = file_content_from_indexed_file_with_context(
        index.capture_shared_file("src/main.rs").unwrap().as_ref(),
        search::ContentContext::around_symbol("connect", None, None),
    );

    let result_lines: Vec<&str> = result.lines().collect();
    assert_eq!(result_lines.len(), 4);
    assert!(result_lines[0].contains("/// Doc comment"));
    assert!(result_lines[3].contains("}"));
}

// --- guard messages ---

#[test]
fn test_loading_guard_message() {
    assert_eq!(
        loading_guard_message(true),
        "Index is loading... initial indexing of this project is in progress and can take a while on large folders. Retry the same call shortly."
    );
    // A warm restore still verifying is loading, not initial indexing.
    assert_eq!(
        loading_guard_message(false),
        "Index is loading... indexing of this project is in progress and can take a while on large folders. Retry the same call shortly."
    );
}

#[test]
fn test_empty_index_recovery_hint_is_surface_aware() {
    use crate::protocol::surface_probe::SurfaceProfile;

    // Full/Meta: index_folder is callable, so it may be named directly.
    assert_eq!(
        empty_index_recovery_hint(SurfaceProfile::Full),
        "Index not loaded. Call index_folder to index a directory."
    );
    assert_eq!(
        empty_index_recovery_hint(SurfaceProfile::Meta),
        "Index not loaded. Call index_folder to index a directory."
    );

    // Compact (TR-02 / FR-012): index_folder is dispatch-gated, so the hint must
    // NOT name it, and it must NOT tell an LLM to "re-launch" (it cannot). It
    // names only operator-actionable recovery that works from a cold / home-cwd
    // start — SYMFORGE_WORKSPACE_ROOT — plus the documented
    // full-surface opt-out.
    let compact = empty_index_recovery_hint(SurfaceProfile::Compact);
    assert!(
        !compact.contains("Call index_folder"),
        "compact hint must not name the gated index_folder tool: {compact}"
    );
    assert!(
        !compact.contains("index_folder(path"),
        "compact hint must not name index_folder as a callable form: {compact}"
    );
    assert!(
        compact.contains("SYMFORGE_WORKSPACE_ROOT"),
        "compact hint must name the workspace-root env recovery: {compact}"
    );
    assert!(
        !compact.contains("symforge init"),
        "init writes no workspace root, so it cannot recover this: {compact}"
    );
    assert!(
        !compact.to_lowercase().contains("re-launch"),
        "compact hint must not tell an LLM to re-launch (it cannot): {compact}"
    );
    assert!(
        compact.contains("SYMFORGE_SURFACE=code"),
        "compact hint must name the documented opt-out: {compact}"
    );
    // The `Index not loaded.` prefix is load-bearing: edit/search/golden-replay
    // classifiers detect the empty-index guard by it.
    assert!(
        compact.starts_with("Index not loaded."),
        "compact hint must keep the classifier prefix: {compact}"
    );
}

// --- not_found helpers ---

#[test]
fn test_not_found_file_format() {
    assert_eq!(not_found_file("src/foo.rs"), "File not found: src/foo.rs");
}

#[test]
fn test_not_indexed_skipped_file_tier2_message() {
    let result = not_indexed_skipped_file(
        "package-lock.json",
        AdmissionTier::MetadataOnly,
        Some(SkipReason::DependencyLockfile),
        Some(406 * 1024),
        true,
    );
    assert_eq!(
        result,
        "Not indexed: package-lock.json is Tier 2 (metadata only) — reason: lockfile, size 406 KB. \
         Use get_file_content for raw reads if you need the contents."
    );
}

#[test]
fn test_not_indexed_skipped_file_tier3_message() {
    let result = not_indexed_skipped_file(
        "big.bin",
        AdmissionTier::HardSkip,
        Some(SkipReason::SizeCeiling),
        Some(200 * 1024 * 1024),
        false,
    );
    assert!(
        result.starts_with("Not indexed: big.bin is Tier 3 (hard-skipped) — reason: >100MB"),
        "Tier-3 message should name tier and reason; got: {result}"
    );
    // 200 MB exceeds the read gate's scan limit: the advice must be the honest
    // withheld sentence, never a pointer at a read the gate will refuse.
    assert!(
        result.contains("get_file_content will refuse"),
        "gated Tier-3 advice must be honest; got: {result}"
    );
    assert!(
        !result.contains("may still read it raw"),
        "gated Tier-3 advice must not promise a refused read; got: {result}"
    );
}

#[test]
fn test_not_indexed_skipped_file_tier2_withheld_advice() {
    // A Tier-2 file the read gate would refuse (e.g. recorded sensitive-content
    // demotion) must NOT be pointed at get_file_content — that advice loops the
    // caller into a guaranteed refusal (the testpilot Tier-2 UX contradiction).
    let result = not_indexed_skipped_file(
        "src/app/recorder.service.ts",
        AdmissionTier::MetadataOnly,
        Some(SkipReason::SizeThreshold),
        Some(532 * 1024),
        false,
    );
    assert!(
        result.contains("get_file_content will refuse"),
        "gated Tier-2 advice must be honest; got: {result}"
    );
    assert!(
        !result.contains("Use get_file_content for raw reads"),
        "gated Tier-2 advice must not point at a refused read; got: {result}"
    );
}

#[test]
fn test_not_indexed_skipped_file_handles_missing_metadata() {
    // Defensive: unknown reason/size must not panic and must render placeholders.
    let result = not_indexed_skipped_file(
        "vendor/x.lock",
        AdmissionTier::MetadataOnly,
        None,
        None,
        true,
    );
    assert!(result.contains("reason: skipped"), "got: {result}");
    assert!(result.contains("size unknown"), "got: {result}");
}

#[test]
fn test_not_found_symbol_lists_available() {
    let sym = make_symbol("existing_fn", SymbolKind::Function, 0, 1, 5);
    let (key, file) = make_file("src/lib.rs", b"fn existing_fn() {}", vec![sym]);
    let index = make_index(vec![(key, file)]);
    let result = not_found_symbol(&index, "src/lib.rs", "missing_fn");
    assert!(result.contains("No symbol missing_fn in src/lib.rs"));
    assert!(result.contains("existing_fn"));
}

#[test]
fn test_not_found_symbol_no_symbols_in_file() {
    let (key, file) = make_file("src/lib.rs", b"", vec![]);
    let index = make_index(vec![(key, file)]);
    let result = not_found_symbol(&index, "src/lib.rs", "foo");
    assert!(result.contains("no indexed symbols"));
}

// ─── find_references_result tests ─────────────────────────────────────

use crate::domain::{ReferenceKind, ReferenceRecord};

fn make_ref(name: &str, kind: ReferenceKind, line: u32, enclosing: Option<u32>) -> ReferenceRecord {
    ReferenceRecord {
        name: name.to_string(),
        qualified_name: None,
        kind,
        byte_range: (0, 1),
        line_range: (line, line),
        enclosing_symbol_index: enclosing,
    }
}

fn make_file_with_refs(
    path: &str,
    content: &[u8],
    symbols: Vec<SymbolRecord>,
    references: Vec<ReferenceRecord>,
) -> (String, IndexedFile) {
    (
        path.to_string(),
        IndexedFile {
            relative_path: path.to_string(),
            language: LanguageId::Rust,
            classification: crate::domain::FileClassification::for_code_path(path),
            content: content.to_vec(),
            symbols,
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: content.len() as u64,
            content_hash: "test".to_string(),
            references,
            alias_map: std::collections::HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        },
    )
}

fn make_index_with_reverse(files: Vec<(String, IndexedFile)>) -> LiveIndex {
    use crate::live_index::trigram::TrigramIndex;
    let cb = CircuitBreakerState::new(0.20);
    let files_map = files
        .into_iter()
        .map(|(path, file)| (path, std::sync::Arc::new(file)))
        .collect::<HashMap<_, _>>();
    let trigram_index = TrigramIndex::build_from_files(&files_map);
    let mut index = LiveIndex {
        files: files_map,
        loaded_at: Instant::now(),
        loaded_at_system: std::time::SystemTime::now(),
        load_duration: Duration::from_millis(42),
        cb_state: cb,
        is_empty: false,
        load_source: crate::live_index::store::IndexLoadSource::FreshLoad,
        snapshot_verify_state: crate::live_index::store::SnapshotVerifyState::NotNeeded,
        reverse_index: HashMap::new(),
        callable_values: Default::default(),
        files_by_basename: HashMap::new(),
        files_by_dir_component: HashMap::new(),
        trigram_index,
        gitignore: None,
        manifest_entries: Vec::new(),
        coupling_store: None,
        local_empty_reason: std::sync::Arc::new(parking_lot::RwLock::new(None)),
        indexed_root: None,
        restore_unproven_paths: Vec::new(),
    };
    index.rebuild_reverse_index();
    index.rebuild_path_indices();
    index
}

#[test]
fn test_find_references_result_groups_by_file_and_shows_context() {
    // Content: 3 lines so we can test context extraction
    let content = b"fn handle() {\n    process(x);\n}\n";
    let sym = make_symbol_with_bytes("handle", SymbolKind::Function, 0, 1, 3, 0, 30);
    let r = make_ref("process", ReferenceKind::Call, 2, Some(0));
    let (key, file) = make_file_with_refs("src/handler.rs", content, vec![sym], vec![r]);
    let index = make_index_with_reverse(vec![(key, file)]);
    let result = find_references_result(&index, "process", None);
    assert!(
        result.contains("1 references in 1 files"),
        "header missing, got: {result}"
    );
    assert!(
        result.contains("src/handler.rs"),
        "file path missing, got: {result}"
    );
    assert!(
        result.contains("process"),
        "reference name missing, got: {result}"
    );
    assert!(
        result.contains("fn handle()"),
        "AST-validated caller declaration header missing, got: {result}"
    );
    assert!(
        result.contains("signature start L1"),
        "distinct callable signature anchor missing, got: {result}"
    );
    assert!(
        result.contains("declared caller: handle"),
        "validated caller identity missing, got: {result}"
    );
    assert!(
        result.contains(
            "Caller declaration line numbers are 1-based; definition ranges are inclusive."
        ),
        "caller declaration range legend missing, got: {result}"
    );
    assert_eq!(
        result
            .matches(
                "Caller declaration line numbers are 1-based; definition ranges are inclusive."
            )
            .count(),
        1,
        "caller range legend should appear once per response: {result}"
    );
}

#[test]
fn test_find_references_result_zero_results() {
    let index = make_index_with_reverse(vec![]);
    let result = find_references_result(&index, "nobody", None);
    assert!(
        result.starts_with("No references found for \"nobody\""),
        "must preserve the classifier-anchored prefix: {result}"
    );
    assert!(
        result.contains("search_symbols(query=nobody)"),
        "empty find_references result must teach a recovery step: {result}"
    );
}

#[test]
fn test_find_references_result_kind_filter_call_only() {
    let content = b"use foo;\nfoo();\n";
    let r_import = make_ref("foo", ReferenceKind::Import, 1, None);
    let r_call = make_ref("foo", ReferenceKind::Call, 2, None);
    let (key, file) = make_file_with_refs("src/lib.rs", content, vec![], vec![r_import, r_call]);
    let index = make_index_with_reverse(vec![(key, file)]);
    let result = find_references_result(&index, "foo", Some("call"));
    // Should only show the call reference, not the import
    assert!(
        result.contains("1 references"),
        "expected only 1 reference, got: {result}"
    );
}

#[test]
fn test_find_references_result_view_matches_live_index_output() {
    let content = b"fn handle() {\n    process(x);\n}\n";
    let sym = make_symbol_with_bytes("handle", SymbolKind::Function, 0, 1, 3, 0, 30);
    let r = make_ref("process", ReferenceKind::Call, 2, Some(0));
    let (key, file) = make_file_with_refs("src/handler.rs", content, vec![sym], vec![r]);
    let index = make_index_with_reverse(vec![(key, file)]);

    let live_result = find_references_result(&index, "process", None);
    let limits = OutputLimits::default();
    let captured_result = find_references_result_view(
        &index.capture_find_references_view("process", None, limits.total_hits),
        "process",
        &limits,
    );

    assert_eq!(captured_result, live_result);
}

#[test]
fn test_find_references_result_view_total_limit_caps_across_files() {
    // 3 files, each with 10 references → 30 total, but total_limit=15
    let mut all_files = Vec::new();
    for i in 0..3 {
        let path = format!("src/file_{i}.rs");
        let content = b"fn f() {}\nfn g() {}\nfn h() {}\n";
        let refs: Vec<ReferenceRecord> = (0..10)
            .map(|j| make_ref("target", ReferenceKind::Call, (j % 3) + 1, None))
            .collect();
        let (key, file) = make_file_with_refs(&path, content, vec![], refs);
        all_files.push((key, file));
    }
    let index = make_index_with_reverse(all_files);
    let view = index.capture_find_references_view("target", None, 200);

    // Without total_hits limit, all 30 refs would be shown (max_per_file is high)
    let unlimited = OutputLimits {
        max_files: 100,
        max_per_file: 100,
        total_hits: usize::MAX,
    };
    let unlimited_result = find_references_result_view(&view, "target", &unlimited);
    assert!(
        !unlimited_result.contains("more references"),
        "unlimited should show all refs"
    );

    // With total_hits=15, only 15 refs should be emitted
    let limits = OutputLimits {
        max_files: 100,
        max_per_file: 100,
        total_hits: 15,
    };
    let result = find_references_result_view(&view, "target", &limits);

    // file_0 gets 10 hits, file_1 gets 5 hits before total_limit reached,
    // file_1 has 5 truncated, file_2 is skipped entirely
    assert!(
        result.contains("... and 5 more references"),
        "file_1 should show 5 truncated hits, got:\n{result}"
    );
    // file_2 should not appear (total_limit already reached before it)
    assert!(
        !result.contains("src/file_2.rs"),
        "file_2 should be skipped, got:\n{result}"
    );
}

#[test]
fn test_find_references_result_view_per_file_limit_within_total() {
    // 1 file with 20 references, max_per_file=5, total_hits=100
    let content = b"fn a() {}\nfn b() {}\nfn c() {}\n";
    let refs: Vec<ReferenceRecord> = (0..20)
        .map(|j| make_ref("target", ReferenceKind::Call, (j % 3) + 1, None))
        .collect();
    let (key, file) = make_file_with_refs("src/lib.rs", content, vec![], refs);
    let index = make_index_with_reverse(vec![(key, file)]);
    let view = index.capture_find_references_view("target", None, 200);

    let limits = OutputLimits {
        max_files: 100,
        max_per_file: 5,
        total_hits: 100,
    };
    let result = find_references_result_view(&view, "target", &limits);

    // Should show 5 refs and truncate 15
    assert!(
        result.contains("... and 15 more references"),
        "expected per-file truncation, got:\n{result}"
    );
}

#[test]
fn test_find_references_compact_view_total_limit_caps_across_files() {
    let mut all_files = Vec::new();
    for i in 0..3 {
        let path = format!("src/file_{i}.rs");
        let content = b"fn f() {}\nfn g() {}\nfn h() {}\n";
        let refs: Vec<ReferenceRecord> = (0..10)
            .map(|j| make_ref("target", ReferenceKind::Call, (j % 3) + 1, None))
            .collect();
        let (key, file) = make_file_with_refs(&path, content, vec![], refs);
        all_files.push((key, file));
    }
    let index = make_index_with_reverse(all_files);
    let view = index.capture_find_references_view("target", None, 200);

    let limits = OutputLimits {
        max_files: 100,
        max_per_file: 100,
        total_hits: 15,
    };
    let result = find_references_compact_view(&view, "target", &limits);

    // file_0 gets 10 hits, file_1 gets 5 hits, file_1 truncates 5, file_2 skipped
    assert!(
        result.contains("... and 5 more"),
        "file_1 should show 5 truncated in compact view, got:\n{result}"
    );
    assert!(
        !result.contains("src/file_2.rs"),
        "file_2 should be skipped in compact view, got:\n{result}"
    );
}

#[test]
fn test_find_references_compact_view_keeps_byte_verified_caller_identity() {
    let source = b"fn beta() { alpha(); }\n";
    let reference = ReferenceRecord {
        name: "alpha".to_string(),
        qualified_name: None,
        kind: ReferenceKind::Call,
        byte_range: (12, 17),
        line_range: (0, 0),
        enclosing_symbol_index: None,
    };
    let (key, file) = make_file_with_refs("src/lib.rs", source, vec![], vec![reference]);
    let index = make_index_with_reverse(vec![(key, file)]);
    let view = index.capture_find_references_view("alpha", None, 10);
    let limits = OutputLimits {
        max_files: 10,
        max_per_file: 10,
        total_hits: 10,
    };

    let result = find_references_compact_view(&view, "alpha", &limits);

    assert!(
        result.contains("caller identity: beta bytes 3..7"),
        "{result}"
    );
    assert!(!result.contains("declared caller:"), "{result}");
    assert!(
        !result.contains(
            "Caller declaration line numbers are 1-based; definition ranges are inclusive."
        ),
        "compact output must not include the full-view range legend: {result}"
    );
    assert!(!result.contains("fn beta()"), "{result}");
    assert!(
        !result.contains("alpha();"),
        "compact output must not restore the caller body: {result}"
    );
}

#[test]
fn test_find_references_compact_view_never_renders_declaration_source_text() {
    let view = FindReferencesView {
        total_refs: 1,
        total_files: 1,
        files: vec![crate::live_index::ReferenceFileView {
            file_path: "src/sample.rs".to_string(),
            hits: vec![crate::live_index::ReferenceHitView {
                context_lines: vec![crate::live_index::ReferenceContextLineView {
                    line_number: 4,
                    text: "target();".to_string(),
                    is_reference_line: true,
                    enclosing_annotation: Some("[caller]".to_string()),
                }],
            }],
            caller_declarations: vec![crate::live_index::query::ReferenceDeclarationView {
                definition_byte_range: (0, 39),
                definition_line_range: (1, 3),
                byte_range: (0, 14),
                line_number: 1,
                signature_start_line: Some(1),
                is_callable: true,
                node_kind: "function_item".to_string(),
                scope: "caller".to_string(),
                identity: None,
                text: "fn caller() ".to_string(),
            }],
            caller_declaration_count: 1,
            caller_declarations_omitted: 0,
            caller_header_unavailable_count: 0,
        }],
        target_candidate_count: 1,
        target_candidates: vec![crate::live_index::query::ReferenceTargetCandidateView {
            path: "src/lib.rs".to_string(),
            name: "target".to_string(),
            kind: "function".to_string(),
            line_range: (0, 1),
            byte_range: (0, 14),
            header: Some("fn target() {}".to_string()),
        }],
        target_indexed_file_parse_coverage_complete: true,
        test_references_excluded: None,
        unproven_uses: Vec::new(),
        unlinked_uses: 0,
    };
    let result = find_references_compact_view(&view, "target", &OutputLimits::default());
    assert!(
        !result.contains("fn caller"),
        "compact output leaked caller source: {result}"
    );
    assert!(result.contains("caller identity unavailable"), "{result}");
    assert!(!result.contains("declared caller:"), "{result}");
    assert!(
        !result.contains(
            "Caller declaration line numbers are 1-based; definition ranges are inclusive."
        ),
        "compact output must not include the full-view range legend: {result}"
    );
    assert!(
        !result.contains("fn target"),
        "compact output leaked candidate source: {result}"
    );

    let mut multi_file_view = view.clone();
    let mut second_file = view.files[0].clone();
    second_file.file_path = "src/second.rs".to_string();
    multi_file_view.files.push(second_file);
    multi_file_view.total_refs = 2;
    multi_file_view.total_files = 2;
    let full = find_references_result_view(&multi_file_view, "target", &OutputLimits::default());
    assert_eq!(
        full.matches(
            "Caller declaration line numbers are 1-based; definition ranges are inclusive."
        )
        .count(),
        1,
        "full caller range legend should appear once across files: {full}"
    );
}

// ─── find_dependents_result tests ─────────────────────────────────────

#[test]
fn test_find_dependents_result_shows_importers() {
    let content_b = b"use crate::db;\n";
    let r = make_ref("db", ReferenceKind::Import, 1, None);
    let (key_b, file_b) = make_file_with_refs("src/handler.rs", content_b, vec![], vec![r]);
    // Also need "src/db.rs" in the index for find_dependents_for_file to work
    let (key_a, file_a) = make_file("src/db.rs", b"pub fn connect() {}", vec![]);
    let index = make_index_with_reverse(vec![(key_a, file_a), (key_b, file_b)]);
    let result = find_dependents_result(&index, "src/db.rs");
    assert!(
        result.contains("File-level dependency graph: 1 files depend on src/db.rs"),
        "header wrong, got: {result}"
    );
    assert!(
        result.contains("Use find_references"),
        "should point callers to symbol-level lookup, got: {result}"
    );
    assert!(
        result.contains("src/handler.rs"),
        "importer missing, got: {result}"
    );
    assert!(
        result.contains("[import]"),
        "import annotation missing, got: {result}"
    );
}

#[test]
fn test_find_dependents_result_zero_dependents() {
    let (key, file) = make_file("src/db.rs", b"", vec![]);
    let index = make_index_with_reverse(vec![(key, file)]);
    let result = find_dependents_result(&index, "src/db.rs");
    assert!(
        result.contains("No file-level dependents found for \"src/db.rs\""),
        "got: {result}"
    );
    assert!(
        result.contains("find_references"),
        "empty state should still point to symbol-level lookup, got: {result}"
    );
}

#[test]
fn test_find_dependents_result_view_matches_live_index_output() {
    let content_b = b"use crate::db;\n";
    let r = make_ref("db", ReferenceKind::Import, 1, None);
    let (key_b, file_b) = make_file_with_refs("src/handler.rs", content_b, vec![], vec![r]);
    let (key_a, file_a) = make_file("src/db.rs", b"pub fn connect() {}", vec![]);
    let index = make_index_with_reverse(vec![(key_a, file_a), (key_b, file_b)]);

    let live_result = find_dependents_result(&index, "src/db.rs");
    let captured_result = find_dependents_result_view(
        &index.capture_find_dependents_view("src/db.rs"),
        "src/db.rs",
        &OutputLimits::default(),
    );

    assert_eq!(captured_result, live_result);
}

#[test]
fn test_find_dependents_mermaid_shows_flowchart() {
    let content_b = b"use crate::db;\n";
    let r = make_ref("db", ReferenceKind::Import, 1, None);
    let (key_b, file_b) = make_file_with_refs("src/handler.rs", content_b, vec![], vec![r]);
    let (key_a, file_a) = make_file("src/db.rs", b"pub fn connect() {}", vec![]);
    let index = make_index_with_reverse(vec![(key_a, file_a), (key_b, file_b)]);
    let view = index.capture_find_dependents_view("src/db.rs");
    let result = find_dependents_mermaid(&view, "src/db.rs", &OutputLimits::default());
    assert!(
        result.starts_with("flowchart LR"),
        "should start with flowchart, got: {result}"
    );
    assert!(result.contains("src/db.rs"), "should mention target file");
    assert!(
        result.contains("src/handler.rs"),
        "should mention dependent"
    );
    assert!(
        result.contains("db"),
        "should show symbol name in edge label"
    );
}

#[test]
fn test_find_dependents_mermaid_empty() {
    let (key, file) = make_file("src/db.rs", b"", vec![]);
    let index = make_index_with_reverse(vec![(key, file)]);
    let view = index.capture_find_dependents_view("src/db.rs");
    let result = find_dependents_mermaid(&view, "src/db.rs", &OutputLimits::default());
    assert_eq!(result, "No dependents found for \"src/db.rs\"");
}

#[test]
fn test_find_dependents_dot_shows_digraph() {
    let content_b = b"use crate::db;\n";
    let r = make_ref("db", ReferenceKind::Import, 1, None);
    let (key_b, file_b) = make_file_with_refs("src/handler.rs", content_b, vec![], vec![r]);
    let (key_a, file_a) = make_file("src/db.rs", b"pub fn connect() {}", vec![]);
    let index = make_index_with_reverse(vec![(key_a, file_a), (key_b, file_b)]);
    let view = index.capture_find_dependents_view("src/db.rs");
    let result = find_dependents_dot(&view, "src/db.rs", &OutputLimits::default());
    assert!(
        result.starts_with("digraph dependents {"),
        "should start with digraph, got: {result}"
    );
    assert!(result.contains("src/db.rs"), "should mention target file");
    assert!(
        result.contains("src/handler.rs"),
        "should mention dependent"
    );
    assert!(result.ends_with('}'), "should end with closing brace");
}

#[test]
fn test_find_dependents_dot_empty() {
    let (key, file) = make_file("src/db.rs", b"", vec![]);
    let index = make_index_with_reverse(vec![(key, file)]);
    let view = index.capture_find_dependents_view("src/db.rs");
    let result = find_dependents_dot(&view, "src/db.rs", &OutputLimits::default());
    assert_eq!(result, "No dependents found for \"src/db.rs\"");
}

#[test]
fn test_find_dependents_mermaid_shows_true_ref_count_not_capped() {
    // Construct a view directly with 5 lines, but set max_per_file=2.
    // The mermaid label should show symbol names (all "db"), not just "5 refs".
    use crate::live_index::query::{DependentFileView, DependentLineView, FindDependentsView};
    let lines: Vec<DependentLineView> = (1..=5)
        .map(|i| DependentLineView {
            line_number: i,
            line_content: format!("use crate::db; // ref {i}"),
            kind: "import".to_string(),
            name: "db".to_string(),
        })
        .collect();
    let view = FindDependentsView {
        files: vec![DependentFileView {
            file_path: "src/handler.rs".to_string(),
            lines,
        }],
    };
    let limits = OutputLimits::new(20, 2); // max_per_file=2, but 5 actual refs
    let result = find_dependents_mermaid(&view, "src/db.rs", &limits);
    assert!(
        result.contains("db"),
        "mermaid label should include symbol name 'db'. Got: {result}"
    );
}

#[test]
fn test_find_dependents_dot_shows_true_ref_count_not_capped() {
    use crate::live_index::query::{DependentFileView, DependentLineView, FindDependentsView};
    let lines: Vec<DependentLineView> = (1..=5)
        .map(|i| DependentLineView {
            line_number: i,
            line_content: format!("use crate::db; // ref {i}"),
            kind: "import".to_string(),
            name: "db".to_string(),
        })
        .collect();
    let view = FindDependentsView {
        files: vec![DependentFileView {
            file_path: "src/handler.rs".to_string(),
            lines,
        }],
    };
    let limits = OutputLimits::new(20, 2);
    let result = find_dependents_dot(&view, "src/db.rs", &limits);
    assert!(
        result.contains("db"),
        "dot label should include symbol name 'db'. Got: {result}"
    );
}

// ─── Item 1: compact dependents + bounded default detail ──────────────

#[test]
fn test_find_dependents_compact_view_shows_per_kind_counts() {
    use crate::live_index::query::{DependentFileView, DependentLineView, FindDependentsView};
    let mk = |kind: &str, line: u32| DependentLineView {
        line_number: line,
        line_content: format!("ref at {line}"),
        kind: kind.to_string(),
        name: "db".to_string(),
    };
    let view = FindDependentsView {
        files: vec![DependentFileView {
            file_path: "src/handler.rs".to_string(),
            lines: vec![
                mk("call", 1),
                mk("call", 2),
                mk("type_usage", 3),
                mk("import", 4),
            ],
        }],
    };
    // max_per_file is intentionally small to prove the kind counts span ALL
    // lines, not just the first max_per_file.
    let limits = OutputLimits::new(20, 2);
    let result = find_dependents_compact_view(&view, "src/db.rs", &limits);
    assert!(
        result.contains("src/handler.rs  (4 refs: 2 call, 1 import, 1 type_usage)"),
        "compact view should render per-kind counts over all lines; got: {result}"
    );
}

#[test]
fn test_find_dependents_result_view_default_caps_detail_at_5() {
    use crate::live_index::query::{DependentFileView, DependentLineView, FindDependentsView};
    let lines: Vec<DependentLineView> = (1..=12)
        .map(|i| DependentLineView {
            line_number: i,
            line_content: format!("use crate::db; // ref {i}"),
            kind: "import".to_string(),
            name: "db".to_string(),
        })
        .collect();
    let view = FindDependentsView {
        files: vec![DependentFileView {
            file_path: "src/handler.rs".to_string(),
            lines,
        }],
    };
    // OutputLimits with max_per_file=5 mirrors the handler's new default.
    let limits = OutputLimits::new(20, 5);
    let result = find_dependents_result_view(&view, "src/db.rs", &limits);
    let rendered_ref_lines = result.matches("[import]").count();
    assert_eq!(
        rendered_ref_lines, 5,
        "default detail should cap rendered reference lines at 5; got: {result}"
    );
    assert!(
        result.contains("... and 7 more references"),
        "should show the remaining-reference tail; got: {result}"
    );
}

// ─── context_bundle_result tests ──────────────────────────────────────

#[test]
fn test_context_bundle_result_includes_body_and_sections() {
    let content = b"fn process(x: i32) -> i32 {\n    x + 1\n}\n";
    let sym = make_symbol_with_bytes("process", SymbolKind::Function, 0, 1, 3, 0, 41);
    let (key, file) = make_file_with_refs("src/lib.rs", content, vec![sym], vec![]);
    let index = make_index_with_reverse(vec![(key, file)]);
    let result = context_bundle_result(&index, "src/lib.rs", "process", None);
    assert!(result.contains("fn process"), "body missing, got: {result}");
    assert!(
        result.contains("[fn, src/lib.rs:"),
        "footer missing, got: {result}"
    );
    assert!(
        result.contains("Callers"),
        "Callers section missing, got: {result}"
    );
    assert!(
        result.contains("Callees"),
        "Callees section missing, got: {result}"
    );
    assert!(
        result.contains("Type usages"),
        "Type usages section missing, got: {result}"
    );
}

#[test]
fn test_context_bundle_result_caps_callers_at_20() {
    // Build 25 Call references to "process" from different positions
    let refs: Vec<ReferenceRecord> = (0u32..25)
        .map(|i| make_ref("process", ReferenceKind::Call, i + 100, None))
        .collect();
    let content = b"fn caller() {} fn process() {}";
    let sym_caller = make_symbol_with_bytes("caller", SymbolKind::Function, 0, 1, 1, 0, 14);
    let sym_process = make_symbol_with_bytes("process", SymbolKind::Function, 0, 1, 1, 15, 30);
    // Add a process symbol as the target
    let (key, file) =
        make_file_with_refs("src/lib.rs", content, vec![sym_caller, sym_process], refs);
    let index = make_index_with_reverse(vec![(key, file)]);
    let result = context_bundle_result(&index, "src/lib.rs", "process", None);
    assert!(
        result.contains("...and"),
        "overflow message missing, got: {result}"
    );
    assert!(
        result.contains("more callers"),
        "overflow count missing, got: {result}"
    );
}

#[test]
fn test_context_bundle_result_symbol_not_found() {
    let (key, file) = make_file("src/lib.rs", b"fn foo() {}", vec![]);
    let index = make_index_with_reverse(vec![(key, file)]);
    let result = context_bundle_result(&index, "src/lib.rs", "nonexistent", None);
    assert!(
        result.contains("No symbol nonexistent in src/lib.rs"),
        "got: {result}"
    );
}

#[test]
fn test_context_bundle_result_empty_sections_show_zero() {
    let content = b"fn process() {}";
    let sym = make_symbol_with_bytes("process", SymbolKind::Function, 0, 1, 1, 0, 15);
    let (key, file) = make_file_with_refs("src/lib.rs", content, vec![sym], vec![]);
    let index = make_index_with_reverse(vec![(key, file)]);
    let result = context_bundle_result(&index, "src/lib.rs", "process", None);
    assert!(
        result.contains("Callers (0)"),
        "zero callers section missing, got: {result}"
    );
    assert!(
        result.contains("Callees (0)"),
        "zero callees section missing, got: {result}"
    );
    assert!(
        result.contains("Type usages (0)"),
        "zero type usages section missing, got: {result}"
    );
}

#[test]
fn test_context_bundle_result_view_matches_live_index_output() {
    let content = b"fn process(x: i32) -> i32 {\n    x + 1\n}\n";
    let sym = make_symbol_with_bytes("process", SymbolKind::Function, 0, 1, 3, 0, 41);
    let (key, file) = make_file_with_refs("src/lib.rs", content, vec![sym], vec![]);
    let index = make_index_with_reverse(vec![(key, file)]);

    let live_result = context_bundle_result(&index, "src/lib.rs", "process", None);
    let captured_result = context_bundle_result_view(
        &index.capture_context_bundle_view("src/lib.rs", "process", None, None),
        "full",
    );

    assert_eq!(captured_result, live_result);
}

#[test]
fn test_context_bundle_result_view_ambiguous_symbol() {
    let result = context_bundle_result_view(
        &ContextBundleView::AmbiguousSymbol {
            path: "src/lib.rs".to_string(),
            name: "process".to_string(),
            candidate_lines: vec![1, 10],
        },
        "full",
    );

    assert!(
        result.contains("Ambiguous symbol selector"),
        "got: {result}"
    );
    assert!(result.contains("1"), "got: {result}");
    assert!(result.contains("10"), "got: {result}");
}

#[test]
fn test_context_bundle_result_view_renders_unresolved_same_name_member_calls() {
    // SF-002: the surfaced section must render under a clearly-labeled line,
    // distinct from the Callers/Callees counts (which exclude it).
    let empty_section = ContextBundleSectionView {
        total_count: 0,
        overflow_count: 0,
        entries: vec![],
        unique_count: 0,
    };
    let result = context_bundle_result_view(
        &ContextBundleView::Found(Box::new(ContextBundleFoundView {
            file_path: "src/testing.ts".to_string(),
            body: "startExploration() { return this.service.startExploration(); }".to_string(),
            kind_label: "fn".to_string(),
            line_range: (1, 1),
            byte_count: 60,
            callers: empty_section.clone(),
            callees: empty_section.clone(),
            type_usages: empty_section,
            unresolved_same_name_member_calls: vec![ContextBundleReferenceView {
                display_name: "startExploration".to_string(),
                file_path: "src/testing.ts".to_string(),
                line_number: 2,
                enclosing: None,
                enclosing_name: None,
                enclosing_kind: None,
                enclosing_start_line: None,
                confidence: "exact",
                occurrence_count: 1,
            }],
            dependencies: vec![],
            implementation_suggestions: vec![],
        })),
        "full",
    );

    // The exact counts stay zero — the surfaced call is NOT a caller/callee.
    assert!(result.contains("Callers (0)"), "got: {result}");
    assert!(result.contains("Callees (0)"), "got: {result}");
    // The new section is rendered with its clearly-labeled header.
    assert!(
        result.contains(
            "Unresolved same-name member calls (1) [receiver type unresolved; not counted as callers/callees]:"
        ),
        "missing unresolved-member-call header: {result}"
    );
    assert!(
        result.contains("startExploration"),
        "missing surfaced call name: {result}"
    );
    assert!(
        result.contains("src/testing.ts:2"),
        "missing surfaced call location: {result}"
    );
}

#[test]
fn test_context_bundle_result_view_suggests_impl_blocks_for_zero_caller_struct() {
    let empty_section = ContextBundleSectionView {
        total_count: 0,
        overflow_count: 0,
        entries: vec![],
        unique_count: 0,
    };
    let result = context_bundle_result_view(
        &ContextBundleView::Found(Box::new(ContextBundleFoundView {
            file_path: "src/actors.rs".to_string(),
            body: "struct MyActor;".to_string(),
            kind_label: "struct".to_string(),
            line_range: (0, 0),
            byte_count: 15,
            callers: empty_section.clone(),
            callees: empty_section.clone(),
            type_usages: empty_section,
            unresolved_same_name_member_calls: vec![],
            dependencies: vec![],
            implementation_suggestions: vec![
                ImplBlockSuggestionView {
                    display_name: "impl MyActor".to_string(),
                    file_path: "src/actors.rs".to_string(),
                    line_number: 3,
                },
                ImplBlockSuggestionView {
                    display_name: "impl Actor for MyActor".to_string(),
                    file_path: "src/actors.rs".to_string(),
                    line_number: 7,
                },
            ],
        })),
        "full",
    );

    assert!(
        result.contains("0 direct callers"),
        "missing zero-caller tip: {result}"
    );
    assert!(
        result.contains("impl MyActor (src/actors.rs:3)"),
        "missing inherent impl suggestion: {result}"
    );
    assert!(
        result.contains("impl Actor for MyActor (src/actors.rs:7)"),
        "missing trait impl suggestion: {result}"
    );
}

#[test]
fn test_context_bundle_result_view_with_max_tokens_truncates_dependencies_in_priority_order() {
    let empty_section = ContextBundleSectionView {
        total_count: 0,
        overflow_count: 0,
        entries: vec![],
        unique_count: 0,
    };
    let result = context_bundle_result_view_with_max_tokens(
        &ContextBundleView::Found(Box::new(ContextBundleFoundView {
            file_path: "src/lib.rs".to_string(),
            body: "fn plan(alpha: Alpha) -> Output { todo!() }".to_string(),
            kind_label: "fn".to_string(),
            line_range: (0, 0),
            byte_count: 44,
            callers: empty_section.clone(),
            callees: empty_section.clone(),
            type_usages: empty_section,
            unresolved_same_name_member_calls: vec![],
            dependencies: vec![
                TypeDependencyView {
                    name: "Alpha".to_string(),
                    kind_label: "struct".to_string(),
                    file_path: "src/types.rs".to_string(),
                    line_range: (10, 12),
                    body: "struct Alpha {\n    value: i32,\n}\n".to_string(),
                    depth: 0,
                },
                TypeDependencyView {
                    name: "Gamma".to_string(),
                    kind_label: "struct".to_string(),
                    file_path: "src/types.rs".to_string(),
                    line_range: (20, 40),
                    body: format!(
                        "struct Gamma {{\n{}\n}}\n",
                        "    payload: [u8; 64],\n".repeat(10)
                    ),
                    depth: 1,
                },
            ],
            implementation_suggestions: vec![],
        })),
        "full",
        Some(100),
    );

    assert!(
        result.contains("── Alpha [struct, src/types.rs:11-13]"),
        "expected direct dependency to fit the budget: {result}"
    );
    assert!(
        !result.contains("── Gamma [struct, src/types.rs:21-41"),
        "transitive dependency should be omitted once the budget is exhausted: {result}"
    );
    assert!(
        result.contains("Truncated at ~100 tokens."),
        "expected truncation footer: {result}"
    );
    assert!(
        result.contains("1 additional type dependencies not shown."),
        "expected omitted dependency count: {result}"
    );
}

// --- format_token_savings tests ---

#[test]
fn test_format_token_savings_all_zeros_returns_empty() {
    let snap = crate::sidecar::StatsSnapshot {
        read_fires: 0,
        read_saved_tokens: 0,
        edit_fires: 0,
        edit_saved_tokens: 0,
        write_fires: 0,
        grep_fires: 0,
        grep_saved_tokens: 0,
    };
    let result = format_token_savings(&snap);
    assert!(
        result.is_empty(),
        "all-zero snapshot should return empty string; got: {result}"
    );
}

#[test]
fn test_format_token_savings_shows_section_header() {
    let snap = crate::sidecar::StatsSnapshot {
        read_fires: 1,
        read_saved_tokens: 250,
        edit_fires: 0,
        edit_saved_tokens: 0,
        write_fires: 0,
        grep_fires: 0,
        grep_saved_tokens: 0,
    };
    let result = format_token_savings(&snap);
    assert!(
        result.contains("Token Savings"),
        "result must contain 'Token Savings' header; got: {result}"
    );
}

#[test]
fn test_format_token_savings_read_fires_and_tokens() {
    let snap = crate::sidecar::StatsSnapshot {
        read_fires: 3,
        read_saved_tokens: 750,
        edit_fires: 0,
        edit_saved_tokens: 0,
        write_fires: 0,
        grep_fires: 0,
        grep_saved_tokens: 0,
    };
    let result = format_token_savings(&snap);
    assert!(
        result.contains("Read"),
        "should show Read line; got: {result}"
    );
    assert!(
        result.contains("3 fires"),
        "should show fire count; got: {result}"
    );
    assert!(
        result.contains("750"),
        "should show saved tokens; got: {result}"
    );
}

#[test]
fn test_format_token_savings_total_is_sum_of_parts() {
    let snap = crate::sidecar::StatsSnapshot {
        read_fires: 2,
        read_saved_tokens: 100,
        edit_fires: 1,
        edit_saved_tokens: 50,
        write_fires: 0,
        grep_fires: 3,
        grep_saved_tokens: 200,
    };
    let result = format_token_savings(&snap);
    // Total = 100 + 50 + 200 = 350
    assert!(
        result.contains("350"),
        "total should be sum of read+edit+grep savings (350); got: {result}"
    );
    assert!(
        result.contains("Total:"),
        "should have Total line; got: {result}"
    );
}

#[test]
fn test_format_token_savings_write_fires_no_savings_field() {
    let snap = crate::sidecar::StatsSnapshot {
        read_fires: 0,
        read_saved_tokens: 0,
        edit_fires: 0,
        edit_saved_tokens: 0,
        write_fires: 2,
        grep_fires: 0,
        grep_saved_tokens: 0,
    };
    let result = format_token_savings(&snap);
    assert!(
        result.contains("Write"),
        "should show Write line; got: {result}"
    );
    assert!(
        result.contains("2 fires"),
        "should show write fire count; got: {result}"
    );
    // Write has no savings — just fire count
    assert!(
        !result.contains("tokens saved\nTotal"),
        "write line should not show saved tokens"
    );
}

#[test]
fn test_format_token_savings_omits_zero_hook_types() {
    // Only read fired — edit and grep should not appear.
    let snap = crate::sidecar::StatsSnapshot {
        read_fires: 1,
        read_saved_tokens: 100,
        edit_fires: 0,
        edit_saved_tokens: 0,
        write_fires: 0,
        grep_fires: 0,
        grep_saved_tokens: 0,
    };
    let result = format_token_savings(&snap);
    assert!(result.contains("Read"), "should show Read; got: {result}");
    assert!(
        !result.contains("Edit:"),
        "Edit should be omitted when zero; got: {result}"
    );
    assert!(
        !result.contains("Grep:"),
        "Grep should be omitted when zero; got: {result}"
    );
    assert!(
        !result.contains("Write:"),
        "Write should be omitted when zero; got: {result}"
    );
}

#[test]
fn test_format_hook_adoption_returns_empty_for_no_attempts() {
    let snap = crate::cli::hook::HookAdoptionSnapshot::default();
    assert!(format_hook_adoption(&snap).is_empty());
}

#[test]
fn test_format_hook_adoption_shows_workflow_totals_and_first_repo_start() {
    let snap = crate::cli::hook::HookAdoptionSnapshot {
        source_read: crate::cli::hook::WorkflowAdoptionCounts {
            routed: 3,
            no_sidecar: 1,
            sidecar_error: 0,
            daemon_fallback: 0,
        },
        source_search: crate::cli::hook::WorkflowAdoptionCounts {
            routed: 2,
            no_sidecar: 0,
            sidecar_error: 1,
            daemon_fallback: 0,
        },
        repo_start: crate::cli::hook::WorkflowAdoptionCounts {
            routed: 1,
            no_sidecar: 0,
            sidecar_error: 0,
            daemon_fallback: 0,
        },
        prompt_context: crate::cli::hook::WorkflowAdoptionCounts::default(),
        post_edit_impact: crate::cli::hook::WorkflowAdoptionCounts {
            routed: 0,
            no_sidecar: 1,
            sidecar_error: 0,
            daemon_fallback: 0,
        },
        first_repo_start: Some(crate::cli::hook::HookOutcome::Routed),
        ..Default::default()
    };

    let result = format_hook_adoption(&snap);
    assert!(result.contains("Hook Adoption"), "missing header: {result}");
    assert!(
        result.contains("Owned workflows routed: 6/9 (67%)"),
        "missing totals line: {result}"
    );
    assert!(
        result.contains("Fail-open outcomes: 3 (no sidecar 2, sidecar errors 1)"),
        "missing fail-open breakdown: {result}"
    );
    assert!(
        result.contains("Source read: routed 3, no sidecar 1"),
        "missing source-read line: {result}"
    );
    assert!(
        result.contains("Source search: routed 2, sidecar errors 1"),
        "missing source-search line: {result}"
    );
    assert!(
        result.contains("Post-edit impact: routed 0, no sidecar 1"),
        "missing post-edit line: {result}"
    );
    assert!(
        result.contains("First repo start: routed"),
        "missing first repo-start line: {result}"
    );
    assert!(
        result.contains("Actionable note: sidecar errors are real routing failures"),
        "should distinguish actionable sidecar errors from no-sidecar outcomes: {result}"
    );
}

#[test]
fn test_format_hook_adoption_separates_post_edit_answers_given_before_publication() {
    let snap = crate::cli::hook::HookAdoptionSnapshot {
        post_edit_impact: crate::cli::hook::WorkflowAdoptionCounts {
            routed: 5,
            no_sidecar: 0,
            sidecar_error: 0,
            daemon_fallback: 0,
        },
        impact_pending: 2,
        ..Default::default()
    };

    let result = format_hook_adoption(&snap);
    assert!(
        result.contains("Post-edit impact: routed 5, pending 2 (no impact shown yet)"),
        "health must separate answered-with-impact from answered-pending: {result}"
    );
}

#[test]
fn test_format_hook_adoption_marks_no_sidecar_fail_open_as_mostly_benign() {
    let snap = crate::cli::hook::HookAdoptionSnapshot {
        source_read: crate::cli::hook::WorkflowAdoptionCounts {
            routed: 0,
            no_sidecar: 2,
            sidecar_error: 0,
            daemon_fallback: 1,
        },
        source_search: crate::cli::hook::WorkflowAdoptionCounts::default(),
        repo_start: crate::cli::hook::WorkflowAdoptionCounts {
            routed: 0,
            no_sidecar: 1,
            sidecar_error: 0,
            daemon_fallback: 0,
        },
        prompt_context: crate::cli::hook::WorkflowAdoptionCounts::default(),
        post_edit_impact: crate::cli::hook::WorkflowAdoptionCounts::default(),
        first_repo_start: Some(crate::cli::hook::HookOutcome::NoSidecar),
        ..Default::default()
    };

    let result = format_hook_adoption(&snap);
    assert!(
        result.contains("Daemon fallback counts as routed work"),
        "should explain daemon fallback semantics: {result}"
    );
    assert!(
        result.contains("Fail-open here is mostly benign"),
        "no-sidecar-only fail-open should be framed as mostly benign: {result}"
    );
}

#[test]
fn test_format_hook_adoption_names_all_no_sidecar_fail_open_honestly() {
    let snap = crate::cli::hook::HookAdoptionSnapshot {
        source_read: crate::cli::hook::WorkflowAdoptionCounts {
            routed: 0,
            no_sidecar: 2,
            sidecar_error: 0,
            daemon_fallback: 0,
        },
        ..Default::default()
    };

    let result = format_hook_adoption(&snap);
    assert!(
        result.contains("All hook attempts failed open (no sidecar found)"),
        "pure no-sidecar outcomes should keep the missing-sidecar diagnosis: {result}"
    );
    assert!(
        !result.contains("Actionable note: sidecar errors"),
        "pure no-sidecar outcomes must not be mislabeled as routing errors: {result}"
    );
}

#[test]
fn test_format_hook_adoption_names_all_sidecar_errors_honestly() {
    let snap = crate::cli::hook::HookAdoptionSnapshot {
        source_read: crate::cli::hook::WorkflowAdoptionCounts {
            routed: 0,
            no_sidecar: 0,
            sidecar_error: 2,
            daemon_fallback: 0,
        },
        ..Default::default()
    };

    let result = format_hook_adoption(&snap);
    assert!(
        result.contains("Actionable note: sidecar errors are real routing failures"),
        "pure sidecar errors should retain their actionable diagnosis: {result}"
    );
    assert!(
        !result.contains("All hook attempts failed open (no sidecar found)"),
        "sidecar errors must never be described as an absent sidecar: {result}"
    );
}

#[test]
fn test_format_hook_adoption_breaks_fail_open_down_by_reason() {
    let snap = crate::cli::hook::HookAdoptionSnapshot {
        source_read: crate::cli::hook::WorkflowAdoptionCounts {
            routed: 1,
            no_sidecar: 1,
            sidecar_error: 2,
            daemon_fallback: 0,
        },
        fail_open_reasons: [
            ("index_not_ready".to_string(), 2),
            ("sidecar_port_missing".to_string(), 1),
        ]
        .into_iter()
        .collect(),
        scope: Some("session session-1, daemon:42".to_string()),
        ..Default::default()
    };
    let result = format_hook_adoption(&snap);
    assert!(
        result.contains("Fail-open reasons: index_not_ready 2, sidecar_port_missing 1"),
        "missing per-reason line: {result}"
    );
    assert!(
        result
            .contains("── Hook Adoption (this sidecar lifetime: session session-1, daemon:42) ──"),
        "heading must name what was counted: {result}"
    );
}

#[test]
fn test_format_hook_adoption_reports_unknown_session_instead_of_counting() {
    let snap = crate::cli::hook::HookAdoptionSnapshot {
        session_unknown: true,
        ..Default::default()
    };
    let result = format_hook_adoption(&snap);
    assert!(result.contains("session unknown"), "got: {result}");
    assert!(!result.contains("Owned workflows routed"), "got: {result}");
}

#[test]
fn test_format_hook_adoption_mixed_no_sidecar_and_errors_stays_honest() {
    let snap = crate::cli::hook::HookAdoptionSnapshot {
        source_read: crate::cli::hook::WorkflowAdoptionCounts {
            routed: 0,
            no_sidecar: 1,
            sidecar_error: 1,
            daemon_fallback: 0,
        },
        ..Default::default()
    };

    let result = format_hook_adoption(&snap);
    assert!(
        result.contains("Actionable note: sidecar errors are real routing failures"),
        "a mixed nothing-routed run with counted sidecar errors keeps the actionable diagnosis: {result}"
    );
    assert!(
        !result.contains("All hook attempts failed open (no sidecar found)"),
        "counted sidecar errors must never be described as an absent sidecar, even mixed with no-sidecar outcomes: {result}"
    );
}

// --- compact_savings_footer tests ---

#[test]
fn test_competent_manual_baseline_caps_large_files() {
    assert_eq!(competent_manual_baseline_chars(500_000), 4000);
    assert_eq!(competent_manual_baseline_chars(100), 100);
}

#[test]
fn test_is_small_indexed_file_by_lines_or_chars() {
    assert!(is_small_indexed_file(5000, 45));
    assert!(is_small_indexed_file(150, 200));
    assert!(!is_small_indexed_file(5000, 200));
}

#[test]
fn test_resolve_read_max_tokens_defaults_to_window() {
    assert_eq!(resolve_read_max_tokens(None, 500_000), 1000);
    assert_eq!(resolve_read_max_tokens(None, 100), 64);
    assert_eq!(resolve_read_max_tokens(Some(500), 500_000), 500);
}

#[test]
fn test_saved_tokens_vs_competent_manual_uses_window() {
    assert_eq!(saved_tokens_vs_competent_manual(200, 500_000), 950);
}

#[test]
fn test_compact_savings_footer_shows_savings() {
    let footer = compact_savings_footer(200, 2000);
    assert!(footer.contains("whole-file read"), "got: {footer}");
    assert!(
        !footer.contains("windowed read"),
        "an unmeasured windowed-read baseline must not appear: {footer}"
    );
}

#[test]
fn test_compact_savings_footer_empty_when_no_savings() {
    let footer = compact_savings_footer(2000, 200);
    assert!(footer.is_empty());
}

#[test]
fn test_compact_savings_footer_empty_for_small_files() {
    let footer = compact_savings_footer(50, 100);
    assert!(footer.is_empty());
}

// ── search_symbols tier ordering tests ───────────────────────────────────

#[test]
fn test_search_symbols_exact_match_tier_header() {
    let sym = make_symbol("parse", SymbolKind::Function, 0, 1, 5);
    let (key, file) = make_file("src/lib.rs", b"fn parse() {}", vec![sym]);
    let index = make_index(vec![(key, file)]);
    let result = search_symbols_result(&index, "parse");
    assert!(
        result.contains("Exact matches"),
        "should show 'Exact matches' tier header; got: {result}"
    );
}

#[test]
fn test_search_symbols_prefix_match_tier_header() {
    let sym = make_symbol("parse_file", SymbolKind::Function, 0, 1, 5);
    let (key, file) = make_file("src/lib.rs", b"fn parse_file() {}", vec![sym]);
    let index = make_index(vec![(key, file)]);
    let result = search_symbols_result(&index, "parse");
    assert!(
        result.contains("Prefix matches"),
        "should show 'Prefix matches' tier header; got: {result}"
    );
}

#[test]
fn test_search_symbols_substring_match_tier_header() {
    let sym = make_symbol("do_parse_now", SymbolKind::Function, 0, 1, 5);
    let (key, file) = make_file("src/lib.rs", b"fn do_parse_now() {}", vec![sym]);
    let index = make_index(vec![(key, file)]);
    let result = search_symbols_result(&index, "parse");
    assert!(
        result.contains("Substring matches"),
        "should show 'Substring matches' tier header; got: {result}"
    );
}

#[test]
fn test_search_symbols_exact_before_prefix_before_substring() {
    // exact: "parse", prefix: "parse_file", substring: "do_parse"
    let symbols = vec![
        make_symbol("do_parse", SymbolKind::Function, 0, 1, 2),
        make_symbol("parse_file", SymbolKind::Function, 0, 3, 4),
        make_symbol("parse", SymbolKind::Function, 0, 5, 6),
    ];
    let (key, file) = make_file(
        "src/lib.rs",
        b"fn do_parse() {} fn parse_file() {} fn parse() {}",
        symbols,
    );
    let index = make_index(vec![(key, file)]);
    let result = search_symbols_result(&index, "parse");

    let exact_pos = result
        .find("Exact matches")
        .expect("missing Exact matches header");
    let prefix_pos = result
        .find("Prefix matches")
        .expect("missing Prefix matches header");
    let substr_pos = result
        .find("Substring matches")
        .expect("missing Substring matches header");

    assert!(exact_pos < prefix_pos, "Exact must appear before Prefix");
    assert!(
        prefix_pos < substr_pos,
        "Prefix must appear before Substring"
    );

    // "parse" must appear after "Exact matches" and before "Prefix matches"
    let parse_pos = result[exact_pos..]
        .find("\n  ")
        .map(|p| exact_pos + p)
        .expect("no symbol line after Exact header");
    assert!(
        parse_pos < prefix_pos,
        "exact match 'parse' must be in Exact section"
    );
}

#[test]
fn test_search_symbols_omits_empty_tier_sections() {
    // Only exact match — prefix and substring headers must NOT appear
    let sym = make_symbol("search", SymbolKind::Function, 0, 1, 5);
    let (key, file) = make_file("src/lib.rs", b"fn search() {}", vec![sym]);
    let index = make_index(vec![(key, file)]);
    let result = search_symbols_result(&index, "search");
    assert!(
        !result.contains("Prefix matches"),
        "no prefix matches: header must be omitted; got: {result}"
    );
    assert!(
        !result.contains("Substring matches"),
        "no substring matches: header must be omitted; got: {result}"
    );
}

#[test]
fn test_search_symbols_within_exact_tier_alphabetical() {
    let symbols = vec![
        make_symbol("z_fn", SymbolKind::Function, 0, 1, 2),
        make_symbol("a_fn", SymbolKind::Function, 0, 3, 4),
        make_symbol("m_fn", SymbolKind::Function, 0, 5, 6),
    ];
    let (key, file) = make_file(
        "src/lib.rs",
        b"fn z_fn() {} fn a_fn() {} fn m_fn() {}",
        symbols,
    );
    let index = make_index(vec![(key, file)]);
    let result = search_symbols_result(&index, "a_fn");
    // Only "a_fn" matches exactly — just verify it shows up in Exact
    assert!(result.contains("Exact matches"), "got: {result}");
    assert!(result.contains("a_fn"), "got: {result}");
}

#[test]
fn test_search_symbols_within_prefix_tier_shorter_names_first() {
    // "parse" is query, "parse_x" (7 chars) should come before "parse_longer" (12 chars)
    let symbols = vec![
        make_symbol("parse_longer", SymbolKind::Function, 0, 1, 2),
        make_symbol("parse_x", SymbolKind::Function, 0, 3, 4),
    ];
    let (key, file) = make_file(
        "src/lib.rs",
        b"fn parse_longer() {} fn parse_x() {}",
        symbols,
    );
    let index = make_index(vec![(key, file)]);
    let result = search_symbols_result(&index, "parse");

    // In the prefix section, parse_x must appear before parse_longer
    let prefix_pos = result
        .find("Prefix matches")
        .expect("missing Prefix matches");
    let section_after = &result[prefix_pos..];
    let x_pos = section_after
        .find("parse_x")
        .expect("parse_x not in prefix section");
    let longer_pos = section_after
        .find("parse_longer")
        .expect("parse_longer not in prefix section");
    assert!(
        x_pos < longer_pos,
        "shorter prefix match 'parse_x' must appear before 'parse_longer'"
    );
}

// ── file_tree tests ───────────────────────────────────────────────────────

fn make_file_with_lang(
    path: &str,
    content: &[u8],
    symbols: Vec<SymbolRecord>,
    lang: crate::domain::LanguageId,
) -> (String, IndexedFile) {
    (
        path.to_string(),
        IndexedFile {
            relative_path: path.to_string(),
            language: lang,
            classification: crate::domain::FileClassification::for_code_path(path),
            content: content.to_vec(),
            symbols,
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: content.len() as u64,
            content_hash: "test".to_string(),
            references: vec![],
            alias_map: std::collections::HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        },
    )
}

#[test]
fn test_file_tree_shows_files_with_symbol_count() {
    let sym = make_symbol("main", SymbolKind::Function, 0, 1, 5);
    let (key, file) = make_file_with_lang(
        "src/main.rs",
        b"fn main() {}",
        vec![sym],
        crate::domain::LanguageId::Rust,
    );
    let index = make_index(vec![(key, file)]);
    let result = file_tree(&index, "", 2);
    assert!(
        result.contains("main.rs"),
        "should show filename; got: {result}"
    );
    assert!(
        result.contains("1 symbol"),
        "should show symbol count; got: {result}"
    );
}

#[test]
fn test_file_tree_view_matches_live_index_output() {
    let sym1 = make_symbol("foo", SymbolKind::Function, 0, 1, 3);
    let sym2 = make_symbol("bar", SymbolKind::Function, 0, 1, 3);
    let (k1, f1) = make_file_with_lang(
        "src/a.rs",
        b"fn foo() {}",
        vec![sym1],
        crate::domain::LanguageId::Rust,
    );
    let (k2, f2) = make_file_with_lang(
        "tests/b.rs",
        b"fn bar() {}",
        vec![sym2],
        crate::domain::LanguageId::Rust,
    );
    let index = make_index(vec![(k1, f1), (k2, f2)]);

    let live_result = file_tree(&index, "", 3);
    let captured_result = file_tree_view(&index.capture_repo_outline_view().files, "", 3);

    assert_eq!(captured_result, live_result);
}

#[test]
fn test_file_tree_shows_directory_with_file_counts() {
    let sym1 = make_symbol("foo", SymbolKind::Function, 0, 1, 3);
    let sym2 = make_symbol("bar", SymbolKind::Function, 0, 1, 3);
    let (k1, f1) = make_file_with_lang(
        "src/a.rs",
        b"fn foo() {}",
        vec![sym1],
        crate::domain::LanguageId::Rust,
    );
    let (k2, f2) = make_file_with_lang(
        "src/b.rs",
        b"fn bar() {}",
        vec![sym2],
        crate::domain::LanguageId::Rust,
    );
    let index = make_index(vec![(k1, f1), (k2, f2)]);
    let result = file_tree(&index, "", 1);
    // At depth 1, "src" directory should be shown collapsed with file/symbol counts
    assert!(
        result.contains("src"),
        "should show src directory; got: {result}"
    );
}

#[test]
fn test_file_tree_footer_shows_totals() {
    let sym = make_symbol("foo", SymbolKind::Function, 0, 1, 3);
    let (k1, f1) = make_file_with_lang(
        "src/a.rs",
        b"fn foo() {}",
        vec![sym],
        crate::domain::LanguageId::Rust,
    );
    let (k2, f2) = make_file_with_lang(
        "lib/b.rs",
        b"fn bar() {}",
        vec![],
        crate::domain::LanguageId::Rust,
    );
    let index = make_index(vec![(k1, f1), (k2, f2)]);
    let result = file_tree(&index, "", 3);
    // Footer must show directories, files, symbols totals
    assert!(
        result.contains("files"),
        "footer should mention files; got: {result}"
    );
    assert!(
        result.contains("symbols"),
        "footer should mention symbols; got: {result}"
    );
}

#[test]
fn test_file_tree_respects_path_filter() {
    let sym = make_symbol("foo", SymbolKind::Function, 0, 1, 3);
    let (k1, f1) = make_file_with_lang(
        "src/a.rs",
        b"fn foo() {}",
        vec![sym],
        crate::domain::LanguageId::Rust,
    );
    let (k2, f2) = make_file_with_lang(
        "tests/b.rs",
        b"fn test_b() {}",
        vec![],
        crate::domain::LanguageId::Rust,
    );
    let index = make_index(vec![(k1, f1), (k2, f2)]);
    let result = file_tree(&index, "src", 3);
    assert!(
        result.contains("a.rs"),
        "src filter should show a.rs; got: {result}"
    );
    assert!(
        !result.contains("b.rs"),
        "src filter should not show tests/b.rs; got: {result}"
    );
}

#[test]
fn test_file_tree_repeated_basenames_remain_hierarchical() {
    let sym = make_symbol("foo", SymbolKind::Function, 0, 1, 3);
    let index = make_index(vec![
        make_file_with_lang(
            "src/live_index/mod.rs",
            b"fn foo() {}",
            vec![sym.clone()],
            crate::domain::LanguageId::Rust,
        ),
        make_file_with_lang(
            "src/protocol/mod.rs",
            b"fn foo() {}",
            vec![sym],
            crate::domain::LanguageId::Rust,
        ),
    ]);
    let result = file_tree(&index, "", 3);
    assert!(result.contains("live_index/"), "got: {result}");
    assert!(result.contains("protocol/"), "got: {result}");
    assert!(!result.contains("live_index/mod.rs"), "got: {result}");
    assert!(!result.contains("protocol/mod.rs"), "got: {result}");
}

#[test]
fn test_file_tree_depth_collapses_deep_directories() {
    // At depth=1, nested directories beyond root level should be collapsed
    let sym = make_symbol("deep", SymbolKind::Function, 0, 1, 3);
    let (k1, f1) = make_file_with_lang(
        "src/deep/nested/file.rs",
        b"fn deep() {}",
        vec![sym],
        crate::domain::LanguageId::Rust,
    );
    let index = make_index(vec![(k1, f1)]);
    let result = file_tree(&index, "", 1);
    // file.rs should not be individually listed at depth=1
    assert!(
        !result.contains("file.rs"),
        "file.rs should be collapsed at depth=1; got: {result}"
    );
}

#[test]
fn test_file_tree_empty_index() {
    let index = make_index(vec![]);
    let result = file_tree(&index, "", 2);
    assert!(
        result.contains("0 files") || result.contains("No source files"),
        "got: {result}"
    );
}

#[test]
fn test_repo_map_shows_tier2_tagged() {
    use crate::domain::index::{AdmissionDecision, AdmissionTier, SkipReason, SkippedFile};

    // No indexed files — only a Tier 2 skipped file.
    let skipped = vec![SkippedFile {
        path: "model.safetensors".to_string(),
        size: 4_509_715_456, // ~4.2 GB
        extension: Some("safetensors".to_string()),
        decision: AdmissionDecision {
            tier: AdmissionTier::MetadataOnly,
            reason: Some(SkipReason::DenylistedExtension),
        },
    }];

    let result = file_tree_view_with_skipped(&[], &skipped, "", 2);
    assert!(
        result.contains("[skipped:"),
        "expected [skipped: tag for Tier 2 file, got: {result}"
    );
    assert!(
        result.contains("model.safetensors"),
        "expected filename in output, got: {result}"
    );
    assert!(
        result.contains("artifact"),
        "expected SkipReason display 'artifact' in tag, got: {result}"
    );
    // Tier 3 footer should NOT appear.
    assert!(
        !result.contains("hard-skipped"),
        "should not have tier3 footer, got: {result}"
    );
}

#[test]
fn test_repo_map_tier3_footer_only() {
    use crate::domain::index::{AdmissionDecision, AdmissionTier, SkipReason, SkippedFile};

    let skipped = vec![
        SkippedFile {
            path: "data/huge1.bin".to_string(),
            size: 200 * 1024 * 1024,
            extension: Some("bin".to_string()),
            decision: AdmissionDecision {
                tier: AdmissionTier::HardSkip,
                reason: Some(SkipReason::SizeCeiling),
            },
        },
        SkippedFile {
            path: "data/huge2.bin".to_string(),
            size: 300 * 1024 * 1024,
            extension: Some("bin".to_string()),
            decision: AdmissionDecision {
                tier: AdmissionTier::HardSkip,
                reason: Some(SkipReason::SizeCeiling),
            },
        },
    ];

    let sym = make_symbol("foo", SymbolKind::Function, 0, 1, 3);
    let (k, f) = make_file_with_lang(
        "src/main.rs",
        b"fn foo() {}",
        vec![sym],
        crate::domain::LanguageId::Rust,
    );
    let index = make_index(vec![(k, f)]);
    let view = index.capture_repo_outline_view();

    let result = file_tree_view_with_skipped(&view.files, &skipped, "", 2);

    // Tier 3 files must NOT appear in the tree body.
    assert!(
        !result.contains("huge1.bin"),
        "Tier 3 file should not be in tree, got: {result}"
    );
    assert!(
        !result.contains("huge2.bin"),
        "Tier 3 file should not be in tree, got: {result}"
    );
    // Footer must appear.
    assert!(
        result.contains("2 hard-skipped"),
        "expected '2 hard-skipped' footer, got: {result}"
    );
    assert!(
        result.contains("not shown (>100MB)"),
        "expected '>100MB' in footer, got: {result}"
    );
    // The indexed file must still appear.
    assert!(
        result.contains("main.rs"),
        "indexed file should appear, got: {result}"
    );
}

#[test]
fn test_format_type_dependencies_renders_bodies_and_depth() {
    let deps = vec![
        TypeDependencyView {
            name: "UserConfig".to_string(),
            kind_label: "struct".to_string(),
            file_path: "src/config.rs".to_string(),
            line_range: (0, 2),
            body: "pub struct UserConfig {\n    pub name: String,\n}".to_string(),
            depth: 0,
        },
        TypeDependencyView {
            name: "Address".to_string(),
            kind_label: "struct".to_string(),
            file_path: "src/address.rs".to_string(),
            line_range: (0, 1),
            body: "pub struct Address {\n    pub city: String,\n}".to_string(),
            depth: 1,
        },
    ];
    let result = format_type_dependencies(&deps);
    assert!(
        result.contains("Dependencies (2):"),
        "header missing, got: {result}"
    );
    assert!(
        result.contains("── UserConfig [struct, src/config.rs:1-3] ──"),
        "UserConfig entry missing (0-based 0-2 displayed as 1-based 1-3), got: {result}"
    );
    assert!(
        result.contains("pub struct UserConfig"),
        "UserConfig body missing, got: {result}"
    );
    assert!(
        result.contains("(depth 1)"),
        "depth marker missing for Address, got: {result}"
    );
    // Direct dependency (depth 0) should NOT have depth marker.
    assert!(
        !result.contains("(depth 0)"),
        "depth 0 should have no marker, got: {result}"
    );
}

#[test]
fn test_extract_declaration_name_rust_fn() {
    assert_eq!(
        super::extract_declaration_name("pub fn hello_world() -> String {"),
        Some("hello_world".to_string())
    );
    assert_eq!(
        super::extract_declaration_name("fn main() {"),
        Some("main".to_string())
    );
    assert_eq!(
        super::extract_declaration_name("pub(crate) async fn process(x: u32) -> Result {"),
        Some("process".to_string())
    );
}

#[test]
fn test_extract_declaration_name_struct() {
    assert_eq!(
        super::extract_declaration_name("pub struct Config {"),
        Some("Config".to_string())
    );
    assert_eq!(
        super::extract_declaration_name("struct Inner;"),
        Some("Inner".to_string())
    );
}

#[test]
fn test_extract_declaration_name_non_declaration() {
    assert_eq!(super::extract_declaration_name("let x = 5;"), None);
    assert_eq!(
        super::extract_declaration_name("// fn commented_out()"),
        None
    );
    assert_eq!(
        super::extract_declaration_name("use std::collections::HashMap;"),
        None
    );
}

#[test]
fn test_extract_declaration_name_csharp_const() {
    // C# const: `const string Foo = "bar"` — name is Foo, not string
    assert_eq!(
        super::extract_declaration_name("const string ConnectionString = \"...\";"),
        Some("ConnectionString".to_string())
    );
    assert_eq!(
        super::extract_declaration_name("const int MaxRetries = 3;"),
        Some("MaxRetries".to_string())
    );
    // Rust const should still work (type after colon, not before name)
    assert_eq!(
        super::extract_declaration_name("const MAX_SIZE: usize = 100;"),
        Some("MAX_SIZE".to_string())
    );
}

// ─── extract_signature / apply_verbosity tests (U6) ──────────────────────

#[test]
fn test_extract_signature_single_line_full_decl() {
    // Full single-line Rust fn — visibility, generics, params, return type all preserved
    let body = "pub fn foo<T: Display>(x: T) -> Result<String> {\n    todo!()\n}";
    assert_eq!(
        super::extract_signature(body),
        "pub fn foo<T: Display>(x: T) -> Result<String>"
    );
}

#[test]
fn test_extract_signature_pub_crate_visibility() {
    let body = "pub(crate) fn bar(x: i32) -> bool {\n    x > 0\n}";
    assert_eq!(
        super::extract_signature(body),
        "pub(crate) fn bar(x: i32) -> bool"
    );
}

#[test]
fn test_extract_signature_multi_line_joins_to_one_line() {
    // Multi-line fn signature — params on separate lines
    let body = "pub fn process<T>(\n    input: T,\n    verbose: bool,\n) -> Result<String> {\n    todo!()\n}";
    let sig = super::extract_signature(body);
    // Must be a single line
    assert!(
        !sig.contains('\n'),
        "signature must be one line, got: {sig:?}"
    );
    // Must include visibility, generics, return type
    assert!(
        sig.contains("pub fn process"),
        "missing pub fn process: {sig:?}"
    );
    assert!(sig.contains("<T>"), "missing generic: {sig:?}");
    assert!(
        sig.contains("-> Result<String>"),
        "missing return type: {sig:?}"
    );
}

#[test]
fn test_extract_signature_skips_doc_comments() {
    let body =
        "/// Does something important\n/// Multi-line doc\npub fn documented() -> u32 {\n    42\n}";
    let sig = super::extract_signature(body);
    assert_eq!(sig, "pub fn documented() -> u32");
}

#[test]
fn test_extract_signature_struct_with_generics() {
    let body = "pub struct Wrapper<T: Clone> {\n    inner: T,\n}";
    let sig = super::extract_signature(body);
    assert_eq!(sig, "pub struct Wrapper<T: Clone>");
}

#[test]
fn test_extract_signature_trait_decl() {
    let body = "pub trait Processor: Send + Sync {\n    fn process(&self);\n}";
    let sig = super::extract_signature(body);
    assert_eq!(sig, "pub trait Processor: Send + Sync");
}

#[test]
fn test_apply_verbosity_signature_is_one_line() {
    // Verifies output stability — always one line regardless of body size
    let body = "pub fn foo<T: Display>(x: T) -> Result<String> {\n    let a = 1;\n    let b = 2;\n    todo!()\n}";
    let result = super::apply_verbosity(body, "signature");
    assert!(
        !result.contains('\n'),
        "signature verbosity must produce one line, got: {result:?}"
    );
    assert!(
        result.contains("pub fn foo"),
        "must include pub fn foo: {result:?}"
    );
    assert!(
        result.contains("-> Result<String>"),
        "must include return type: {result:?}"
    );
}

#[test]
fn test_apply_verbosity_full_returns_whole_body() {
    let body = "pub fn foo() {\n    let x = 1;\n}";
    assert_eq!(super::apply_verbosity(body, "full"), body);
}

#[test]
fn test_apply_verbosity_compact_includes_doc() {
    let body = "/// Does the thing\npub fn bar() -> u32 {\n    1\n}";
    let result = super::apply_verbosity(body, "compact");
    assert!(
        result.contains("pub fn bar() -> u32"),
        "missing sig: {result:?}"
    );
    assert!(result.contains("Does the thing"), "missing doc: {result:?}");
    assert!(
        !result.contains("1\n"),
        "body should not be in compact: {result:?}"
    );
}

#[test]
fn test_heuristic_from_name_capitalizes_rest_fragment() {
    let summary = super::heuristic_from_name(
        "render_find_references_compact_view",
        "fn render_find_references_compact_view() -> String",
    );
    assert_eq!(
        summary.as_deref(),
        Some("Renders Find references compact view")
    );
}

#[test]
fn test_auto_summarize_uses_capitalized_heuristic_phrase() {
    let summary =
        super::auto_summarize("fn capture_context_bundle_view() -> String {\n    String::new()\n}");
    assert_eq!(summary, "Captures Context bundle view");
}

// ── cap_file_content_output tests ──────────────────────────────────────────

#[test]
fn test_enforce_token_budget_uses_canonical_truncation_marker() {
    let output = "alpha\n".repeat(100);
    let result = super::enforce_token_budget(output, Some(4));

    assert!(
        result.contains("[truncated] Truncated at ~4 tokens."),
        "budget truncation should use the canonical marker: {result}"
    );
}

#[test]
fn test_cap_under_limit_unchanged() {
    let s = "hello\nworld\n".to_string();
    let result = super::cap_file_content_output(s.clone());
    assert_eq!(result, s);
}

#[test]
fn test_cap_exactly_at_limit_unchanged() {
    let s = "x".repeat(super::GET_FILE_CONTENT_MAX_BYTES);
    let result = super::cap_file_content_output(s.clone());
    assert_eq!(result.len(), super::GET_FILE_CONTENT_MAX_BYTES);
    assert!(
        !result.contains("truncated"),
        "should not add footer at exact cap"
    );
}

#[test]
fn test_cap_over_limit_truncates_and_adds_footer() {
    let line = "a".repeat(100) + "\n";
    let s = line.repeat(800); // ~80 KB
    let result = super::cap_file_content_output(s);
    assert!(
        result.len() <= super::GET_FILE_CONTENT_MAX_BYTES,
        "capped output should be <= cap, got {} bytes",
        result.len()
    );
    assert!(
        result.contains("[truncated] Truncated at ~"),
        "should contain canonical truncation footer"
    );
    assert!(
        result.contains("chunk_index"),
        "footer should suggest chunk_index"
    );
}

#[test]
fn test_cap_truncates_at_line_boundary() {
    // Build output that crosses the cap mid-line
    let before_cap = "line\n".repeat(super::GET_FILE_CONTENT_MAX_BYTES / 5 + 1);
    let result = super::cap_file_content_output(before_cap);
    assert!(
        result.contains("[truncated] Truncated at ~"),
        "should be truncated"
    );
    // The truncated portion (before footer) should end with a newline
    let footer_start = result
        .find("\n[truncated] Truncated at ~")
        .unwrap_or(result.len());
    let body = &result[..footer_start];
    assert!(
        body.ends_with('\n'),
        "body before footer should end at line boundary"
    );
}

#[test]
fn test_cap_single_giant_line_truncates_at_byte_boundary() {
    // No newlines — should still truncate without panic
    let s = "x".repeat(super::GET_FILE_CONTENT_MAX_BYTES + 1000);
    let result = super::cap_file_content_output(s);
    assert!(
        result.len() <= super::GET_FILE_CONTENT_MAX_BYTES,
        "should be capped even with no newlines"
    );
    assert!(result.contains("truncated"));
}

#[test]
fn test_cap_idempotent() {
    let line = "b".repeat(100) + "\n";
    let s = line.repeat(800);
    let once = super::cap_file_content_output(s);
    let twice = super::cap_file_content_output(once.clone());
    assert_eq!(once, twice, "cap helper should be idempotent");
}

fn sample_runtime_status(mode: RuntimeMode) -> RuntimeStatus {
    RuntimeStatus {
        mode,
        project_root: Some("/home/user/project".to_string()),
        project_id: "project-abcdef0123456789".to_string(),
        session_id: "session-1".to_string(),
        index_generation: 7,
        project_generation: 1,
        reset_project_generation: None,
        load_source: IndexLoadSource::FreshLoad,
    }
}

#[test]
fn test_runtime_status_includes_binary_version_in_every_mode() {
    // Regression: `local_process` mode carries no `daemon_version`, so the
    // running binary version was invisible there. The version must now appear
    // in the runtime status line for EVERY mode.
    let expected = format!("version={}", env!("CARGO_PKG_VERSION"));
    for mode in [
        RuntimeMode::LocalProcess,
        RuntimeMode::DaemonReusedSession,
        RuntimeMode::DaemonDegradedLocalFallback,
    ] {
        let status = sample_runtime_status(mode);

        let full = format_runtime_status(&status);
        assert!(
            full.contains(&expected),
            "full runtime status for {mode:?} must include `{expected}`, got: {full}"
        );

        let compact = format_runtime_status_compact(&status);
        assert!(
            compact.contains(&expected),
            "compact runtime status for {mode:?} must include `{expected}`, got: {compact}"
        );
    }
}

// SF-003: validate_file_syntax_result must report the import-type-array grammar
// limitation as `Status: ok`, not `Status: partial`.

fn indexed_ts_file(path: &str, source: &[u8]) -> IndexedFile {
    let result = crate::parsing::process_file(path, source, LanguageId::TypeScript);
    IndexedFile::from_parse_result(result, source.to_vec())
}

#[test]
fn test_sf003_validate_file_syntax_reports_ok_for_import_type_array() {
    let source = b"class C { private subs: import('rxjs').Subscription[] = []; }";
    let file = indexed_ts_file("workflow-builder.component.ts", source);
    // Precondition: tree-sitter still classifies this as a partial parse.
    assert!(
        matches!(file.parse_status, ParseStatus::PartialParse { .. }),
        "precondition: grammar reports a partial parse"
    );

    let rendered = validate_file_syntax_result("workflow-builder.component.ts", &file);
    assert!(
        rendered.contains("Status: ok"),
        "SF-003 import-type-array must render `Status: ok`, got:\n{rendered}"
    );
    assert!(
        !rendered.contains("Status: partial"),
        "SF-003 import-type-array must NOT render `Status: partial`, got:\n{rendered}"
    );
    assert!(
        rendered.contains("parser limitation"),
        "the ok status should carry the parser-limitation note, got:\n{rendered}"
    );
}

#[test]
fn test_sf003_validate_file_syntax_reports_ok_for_type_alias_array() {
    let source = b"type S = import('rxjs').Subscription[];";
    let file = indexed_ts_file("types.ts", source);
    let rendered = validate_file_syntax_result("types.ts", &file);
    assert!(
        rendered.contains("Status: ok"),
        "type-alias import-type-array must render `Status: ok`, got:\n{rendered}"
    );
}

#[test]
fn test_sf003_validate_file_syntax_keeps_partial_for_genuine_error() {
    // Negative control at the render layer: a genuinely broken file sharing the
    // import-type-array prefix must still render `Status: partial`.
    let source = b"class C { private subs: import('rxjs').Subscription[] = [ ; foo bar baz }";
    let file = indexed_ts_file("broken.ts", source);
    let rendered = validate_file_syntax_result("broken.ts", &file);
    assert!(
        rendered.contains("Status: partial"),
        "a genuinely broken file must still render `Status: partial`, got:\n{rendered}"
    );
    assert!(
        !rendered.contains("Status: ok"),
        "a genuinely broken file must NOT render `Status: ok`, got:\n{rendered}"
    );
}

#[test]
fn test_sf003_health_excludes_import_type_array_from_unexpected_partials() {
    let valid = indexed_ts_file(
        "workflow-builder.component.ts",
        b"class C { private subs: import('rxjs').Subscription[] = []; }",
    );
    let broken = indexed_ts_file(
        "broken.ts",
        b"class C { private subs: import('rxjs').Subscription[] = [ ; foo bar baz }",
    );
    assert!(
        matches!(valid.parse_status, ParseStatus::PartialParse { .. }),
        "precondition: the valid SF-003 file is a partial parse"
    );

    let index = make_index(vec![
        ("workflow-builder.component.ts".to_string(), valid),
        ("broken.ts".to_string(), broken),
    ]);
    let stats = index.health_stats();

    // The valid SF-003 file must NOT be flagged as an unexpected repo-owned partial.
    assert!(
        !stats
            .unexpected_partial_parse_files
            .iter()
            .any(|p| p == "workflow-builder.component.ts"),
        "SF-003 valid file must not appear in unexpected_partial_parse_files, got: {:?}",
        stats.unexpected_partial_parse_files
    );
    // It still appears in the partial superset (grammar genuinely returned partial).
    assert!(
        stats
            .partial_parse_files
            .iter()
            .any(|p| p == "workflow-builder.component.ts"),
        "SF-003 valid file should still be in the partial_parse_files superset"
    );
    // The genuinely broken file IS still reported as an unexpected partial.
    assert!(
        stats
            .unexpected_partial_parse_files
            .iter()
            .any(|p| p == "broken.ts"),
        "a genuinely broken file must remain an unexpected partial, got: {:?}",
        stats.unexpected_partial_parse_files
    );
}

// --- Item 4: inspect_match must not double the kind word ---

#[test]
fn test_symbol_kind_name_label_avoids_doubling_for_prefixed_names() {
    // impl/trait symbols store a name that already carries the kind prefix.
    assert_eq!(
        symbol_kind_name_label("impl", "impl LanguageId"),
        "impl LanguageId"
    );
    assert_eq!(
        symbol_kind_name_label("struct", "struct BucketManager"),
        "struct BucketManager"
    );
    // Plain function/struct names do NOT carry the prefix, so it is prepended.
    assert_eq!(
        symbol_kind_name_label("fn", "from_extension"),
        "fn from_extension"
    );
    assert_eq!(
        symbol_kind_name_label("struct", "BucketManager"),
        "struct BucketManager"
    );
    // A name that merely starts with the kind token as a substring (no space
    // boundary) is NOT treated as already-prefixed.
    assert_eq!(symbol_kind_name_label("fn", "fnord"), "fn fnord");
    // Empty kind label yields the bare name.
    assert_eq!(symbol_kind_name_label("", "anything"), "anything");
}

#[test]
fn test_inspect_match_scope_and_enclosing_do_not_double_kind() {
    use crate::live_index::query::{EnclosingSymbolView, InspectMatchFoundView, InspectMatchView};

    let view = InspectMatchView::Found(InspectMatchFoundView {
        path: "src/domain/index.rs".to_string(),
        line: 400,
        excerpt: "400: let prefix = match self {".to_string(),
        enclosing: Some(EnclosingSymbolView {
            name: "from_extension".to_string(),
            kind_label: "fn".to_string(),
            line_range: (395, 410),
        }),
        // Outer impl block whose stored name already carries the "impl" prefix.
        parent_chain: vec![
            EnclosingSymbolView {
                name: "impl LanguageId".to_string(),
                kind_label: "impl".to_string(),
                line_range: (390, 420),
            },
            EnclosingSymbolView {
                name: "from_extension".to_string(),
                kind_label: "fn".to_string(),
                line_range: (395, 410),
            },
        ],
        siblings: vec![],
        siblings_overflow: 0,
    });

    let result = inspect_match_result_view(&view);
    assert!(
        result.contains("Scope: impl LanguageId → fn from_extension"),
        "scope chain must not double the kind word; got: {result}"
    );
    assert!(
        !result.contains("impl impl LanguageId"),
        "kind word must not be doubled; got: {result}"
    );
    assert!(
        result.contains("Enclosing symbol: fn from_extension"),
        "enclosing line should carry the kind exactly once; got: {result}"
    );
}

// ── Feature 020 repository-knowledge health (M-001/M-002) ─────────────────────

/// Build a small canonical `RepositoryManifest` with the given coverage and per
/// entry terminal dispositions, for the M-002 rendering-layer invariants.
fn m002_tiny_manifest(
    coverage: CoverageStatus,
    entries: Vec<(&str, FileDisposition)>,
) -> RepositoryManifest {
    use crate::domain::{
        CatalogEntry, CatalogPath, FileClassification, ManifestResourceUsage, RepositoryId,
        SourceId, SourceIdentity, SourceLocation, SourceVersion, WorkingTreeState,
    };
    let catalog: Vec<CatalogEntry> = entries
        .into_iter()
        .map(|(path, disposition)| CatalogEntry {
            path: CatalogPath {
                public_id: path.to_string(),
                normalized_utf8: Some(path.to_string()),
            },
            size: 10,
            language: None,
            classification: FileClassification::for_code_path(path),
            disposition,
            content_hash: None,
        })
        .collect();
    let usage = ManifestResourceUsage {
        catalog_entries: catalog.len() as u64,
        catalog_metadata_bytes: 128,
        admitted_content_bytes: 64,
    };
    RepositoryManifest::new(
        1,
        1,
        crate::knowledge::SECRET_POLICY_VERSION,
        SourceIdentity {
            repository_id: RepositoryId::new("repo-test"),
            source_id: SourceId::new("source-test"),
            location: SourceLocation::WorkingTree {
                worktree_id: "wt-test".to_string(),
            },
        },
        SourceVersion {
            branch: None,
            commit: None,
            working_tree: WorkingTreeState::NotApplicable,
        },
        coverage,
        catalog,
        Vec::new(),
        usage,
    )
    .expect("tiny manifest builds")
}

/// M-002(a): a source's terminal admission disposition (encoded in the canonical
/// digest) is rendered identically wherever the source appears — the primary
/// manifest line and the per-source source-set line both derive it from the same
/// manifest via the shared token helper, and the disposition aggregate counts a
/// terminal disposition exactly once.
#[test]
fn m002_terminal_disposition_is_rendered_identically_wherever_a_source_appears() {
    let manifest = m002_tiny_manifest(
        CoverageStatus::Complete,
        vec![
            (
                "src/ok.rs",
                FileDisposition::Indexed {
                    targets: crate::domain::IndexTargets::Code,
                    parse_status: crate::domain::ParseStatus::Parsed,
                },
            ),
            (
                "src/broken.rs",
                FileDisposition::Indexed {
                    targets: crate::domain::IndexTargets::Code,
                    parse_status: crate::domain::ParseStatus::Failed,
                },
            ),
        ],
    );

    let tokens = manifest_coverage_digest(Some(&manifest));
    let manifest_line = render_manifest_line(Some(&manifest), &FreshnessStatus::Current, 1024);
    let source_line = render_source_entry_line("srcshort", true, 1, 1, 1, Some(&manifest));
    assert!(
        manifest_line.contains(&tokens),
        "primary manifest line must carry the shared coverage/digest tokens: {manifest_line}"
    );
    assert!(
        source_line.contains(&tokens),
        "per-source line must carry the same coverage/digest tokens: {source_line}"
    );

    // The Failed entry is counted once as failed, never also as parsed.
    let dispositions = render_disposition_line(&manifest.entries);
    assert!(dispositions.contains("indexed=2"), "{dispositions}");
    assert!(dispositions.contains("parsed=1"), "{dispositions}");
    assert!(dispositions.contains("failed=1"), "{dispositions}");
    // Both entries are code-only ingest targets (M-001 "target" mix).
    assert!(
        dispositions.contains("targets code=2 knowledge=0 both=0"),
        "{dispositions}"
    );
}

/// M-002(b): a budget-degraded observation is reported as bounded/degraded and
/// never as a silent partial manifest — a Degraded manifest renders
/// `coverage=degraded` (not `complete`), and a budget-exceeded observation
/// (which publishes NO manifest) renders an explicit `absent` marker carrying
/// the capacity reason.
#[test]
fn m002_budget_degraded_manifest_reports_bounded_never_a_silent_partial() {
    let degraded = m002_tiny_manifest(
        CoverageStatus::Degraded,
        vec![(
            "src/lib.rs",
            FileDisposition::Indexed {
                targets: crate::domain::IndexTargets::Code,
                parse_status: crate::domain::ParseStatus::Parsed,
            },
        )],
    );
    let degraded_line = render_manifest_line(Some(&degraded), &FreshnessStatus::Current, 4096);
    assert!(
        degraded_line.contains("coverage=degraded"),
        "degraded coverage must be surfaced: {degraded_line}"
    );
    assert!(
        !degraded_line.contains("coverage=complete"),
        "degraded coverage must never masquerade as complete: {degraded_line}"
    );

    let budget_hit = render_manifest_line(
        None,
        &FreshnessStatus::Degraded {
            last_valid_content_generation: 3,
            reason_codes: vec![crate::domain::FreshnessReason::CatalogEntryCapacityExceeded],
        },
        4096,
    );
    assert!(budget_hit.contains("absent"), "{budget_hit}");
    assert!(
        budget_hit.contains("no partial manifest"),
        "budget-degraded state must state that no partial manifest is published: {budget_hit}"
    );
    assert!(
        budget_hit.contains("CatalogEntryCapacityExceeded"),
        "the capacity reason must be surfaced: {budget_hit}"
    );
    assert!(
        !budget_hit.contains("coverage=complete"),
        "an absent manifest must never render as complete coverage: {budget_hit}"
    );
}

/// M-002/HIGH-1: `authorization` stays inside the closed `normal |
/// explicit_protected` set and is derivable from placement alone — including the
/// `MemoryOnly` case, which is resolved from `failures` (a `ProjectLocal` failure
/// means a normal both-tier failure; only-`UserLocal` failures mean the
/// project-local probe was skipped, i.e. explicit-protected). It never reports
/// `indeterminate`.
#[test]
fn m002_authorization_is_closed_set_and_derived_from_memory_only_failures() {
    use crate::domain::{
        AccessErrorKind, ProjectId, ProjectStateDir, SourceAccessMode, StateFailure,
        StateLocationKind, StatePlacement, UserLocalPlacementReason,
    };
    // Absolute path required by ProjectStateDir; the directory is never read by
    // placement_authorization (it inspects only the variant/reason/failures).
    let dir = || ProjectStateDir::new(std::env::temp_dir().join("state"));

    let normal_mem = StatePlacement::MemoryOnly {
        failures: vec![
            StateFailure {
                location: StateLocationKind::ProjectLocal,
                safe_reason: AccessErrorKind::PermissionDenied,
            },
            StateFailure {
                location: StateLocationKind::UserLocal,
                safe_reason: AccessErrorKind::PermissionDenied,
            },
        ],
    };
    let protected_mem = StatePlacement::MemoryOnly {
        failures: vec![StateFailure {
            location: StateLocationKind::UserLocal,
            safe_reason: AccessErrorKind::PermissionDenied,
        }],
    };
    let project_local = StatePlacement::ProjectLocal { directory: dir() };
    let protected_user = StatePlacement::UserLocal {
        directory: dir(),
        root_id: ProjectId("p".to_string()),
        reason: UserLocalPlacementReason::ExplicitProtected,
    };
    // User-local FALLBACK (project-local was unavailable) is still a normal
    // binding — only ExplicitProtected escalates the authorization label.
    let fallback_user = StatePlacement::UserLocal {
        directory: dir(),
        root_id: ProjectId("p".to_string()),
        reason: UserLocalPlacementReason::ProjectLocalUnavailable {
            safe_reason: AccessErrorKind::PermissionDenied,
        },
    };

    assert_eq!(
        placement_authorization(Some(&normal_mem)),
        Some(SourceAccessMode::NormalProject)
    );
    assert_eq!(
        placement_authorization(Some(&protected_mem)),
        Some(SourceAccessMode::ExplicitProtected)
    );
    assert_eq!(
        placement_authorization(Some(&project_local)),
        Some(SourceAccessMode::NormalProject)
    );
    assert_eq!(
        placement_authorization(Some(&protected_user)),
        Some(SourceAccessMode::ExplicitProtected)
    );
    assert_eq!(placement_authorization(None), None);

    assert_eq!(
        authorization_label(Some(&protected_mem)),
        "explicit_protected"
    );
    assert_eq!(authorization_label(Some(&normal_mem)), "normal");
    assert_eq!(authorization_label(None), "not_applicable");
    // User-local fallback resolves to the normal authorization, not protected.
    assert_eq!(
        placement_authorization(Some(&fallback_user)),
        Some(SourceAccessMode::NormalProject)
    );
    assert_eq!(authorization_label(Some(&fallback_user)), "normal");
}

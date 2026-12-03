//! Shared search request contracts and option defaults.

use super::filters::{
    negated_glob_as_exclude, normalize_path_prefix, normalize_search_text_glob,
    parse_language_filter,
};
use super::serde_input::{lenient_bool, lenient_option_vec, lenient_u32, lenient_u64};
use crate::live_index::search;
use serde::{Deserialize, Serialize};

/// Input for `search_symbols`.
#[derive(Deserialize, Serialize)]
#[cfg_attr(feature = "server", derive(schemars::JsonSchema))]
pub struct SearchSymbolsInput {
    /// Search query (case-insensitive substring match). Optional when `kind` or `path_prefix` is
    /// provided — omitting `query` enables browse mode.
    #[serde(default)]
    pub query: Option<String>,
    /// Optional kind filter using display names such as `fn`, `class`, or `interface`.
    pub kind: Option<String>,
    /// Optional relative path prefix scope, for example `src/` or `src/protocol`.
    pub path_prefix: Option<String>,
    /// Optional canonical language name such as `Rust`, `TypeScript`, `C#`, or `C++`.
    pub language: Option<String>,
    /// Optional maximum number of matches to return (default 50, capped at 100).
    #[serde(default, deserialize_with = "lenient_u32")]
    pub limit: Option<u32>,
    /// When true, include generated files in the result set.
    #[serde(default, deserialize_with = "lenient_bool")]
    pub include_generated: Option<bool>,
    /// When true, include test files in the result set.
    #[serde(default, deserialize_with = "lenient_bool")]
    pub include_tests: Option<bool>,
    /// When true, include vendored/third-party paths (vendor/, node_modules/, third_party/).
    /// Default false -- vendor noise dominates symbol lookup in repos with embedded grammars.
    #[serde(default, deserialize_with = "lenient_bool")]
    pub include_vendor: Option<bool>,
    /// When true, include personal tooling paths (.claude/gsd-*).
    /// Default false -- personal sidecars rarely answer codebase symbol questions.
    #[serde(default, deserialize_with = "lenient_bool")]
    pub include_personal_tooling: Option<bool>,
    /// When true, estimate token cost instead of returning content.
    #[serde(default, deserialize_with = "lenient_bool")]
    pub estimate: Option<bool>,
    /// Response token budget.
    #[serde(default, deserialize_with = "lenient_u64")]
    pub max_tokens: Option<u64>,
    /// Optional open-project ID/alias; exclusive with `projects`. Omit both for
    /// the active project. IDs/aliases only, never paths; path selectors error
    /// with guidance to `index_folder(add:true)`.
    #[serde(default)]
    pub project: Option<String>,
    /// Feature 012 (Phase 3): target an EXPLICIT subset of open projects by
    /// id/alias, or `["*"]` for every open project. Mutually exclusive with
    /// `project`. An empty list is rejected (no silent "all"). Daemon-only.
    // `#[cfg_attr(feature = "server", schemars(with = "Vec<String>"))]` keeps this a plain `type: "array"`
    // schema, NOT the `type: ["array", "null"]` union that strict MCP clients
    // reject (mirrors `SearchTextInput::terms`; enforced by
    // `tests/strict_client_schema_compat.rs`); serde keeps the field optional.
    #[serde(default)]
    #[cfg_attr(feature = "server", schemars(with = "Vec<String>"))]
    pub projects: Option<Vec<String>>,
}

/// Input for `search_text`.
#[derive(Deserialize, Serialize, Default)]
#[cfg_attr(feature = "server", derive(schemars::JsonSchema))]
pub struct SearchTextInput {
    /// Search query (case-insensitive substring match unless `regex` is true).
    pub query: Option<String>,
    /// Optional list of terms to match with OR semantics.
    #[serde(default, deserialize_with = "lenient_option_vec")]
    #[cfg_attr(feature = "server", schemars(with = "Vec<String>"))]
    pub terms: Option<Vec<String>>,
    /// Interpret `query` as a regex pattern instead of a literal substring.
    #[serde(default, deserialize_with = "lenient_bool")]
    pub regex: Option<bool>,
    /// Optional relative path prefix scope, for example `src/` or `src/protocol`.
    pub path_prefix: Option<String>,
    /// Optional canonical language name such as `Rust`, `TypeScript`, `C#`, or `C++`.
    pub language: Option<String>,
    /// Optional maximum number of matches to return across all files (default 50, max 10000).
    #[serde(default, deserialize_with = "lenient_u32")]
    pub limit: Option<u32>,
    /// Optional maximum number of matches to return per file (default 5, max 10000).
    #[serde(default, deserialize_with = "lenient_u32")]
    pub max_per_file: Option<u32>,
    /// When true, include generated files in the result set.
    #[serde(default, deserialize_with = "lenient_bool")]
    pub include_generated: Option<bool>,
    #[doc = "When true, include test files and `#[cfg(test)]` modules in the result set."]
    #[doc = "Literal and regex searches include tests by default; set this false to exclude them."]
    #[serde(default, deserialize_with = "lenient_bool")]
    pub include_tests: Option<bool>,
    /// When true, include vendored/third-party paths (vendor/, node_modules/, third_party/).
    /// Default false -- vendor noise dominates results in repos with embedded grammars.
    #[serde(default, deserialize_with = "lenient_bool")]
    pub include_vendor: Option<bool>,
    /// When true, include personal tooling paths (.claude/gsd-*).
    /// Default false -- personal sidecars rarely answer code questions.
    #[serde(default, deserialize_with = "lenient_bool")]
    pub include_personal_tooling: Option<bool>,
    /// Repo-relative include glob, e.g. `src/**/*.ts`; without `/` it matches at any depth.
    pub glob: Option<String>,
    /// Exclude glob, same form, e.g. `*.spec.ts`.
    pub exclude_glob: Option<String>,
    /// Optional symmetric number of surrounding lines to render around each match.
    #[serde(default, deserialize_with = "lenient_u32")]
    pub context: Option<u32>,
    /// Optional case-sensitivity override. Literal mode defaults to false; regex mode defaults to true.
    #[serde(default, deserialize_with = "lenient_bool")]
    pub case_sensitive: Option<bool>,
    /// When true, require whole-word matches for literal searches. Not supported with `regex=true`.
    #[serde(default, deserialize_with = "lenient_bool")]
    pub whole_word: Option<bool>,
    /// Group matches: "file" (default), "symbol" (one entry per enclosing symbol),
    /// "usage" (exclude imports and comments), "names" (flat deduplicated list of
    /// symbol names containing matches — useful as input to batch operations), or
    /// "count" (one `path: n` line per file plus a total; ignores limit/max_per_file).
    pub group_by: Option<String>,
    /// With group_by="symbol": also return each enclosing symbol's body, up to the
    /// response budget.
    #[serde(default, deserialize_with = "lenient_bool")]
    pub include_body: Option<bool>,
    /// When true, for each match include a compact list of callers of the enclosing symbol.
    #[serde(default, deserialize_with = "lenient_bool")]
    pub follow_refs: Option<bool>,
    /// Max number of file matches to enrich with callers when follow_refs=true (default 3).
    #[serde(default, deserialize_with = "lenient_u32")]
    pub follow_refs_limit: Option<u32>,
    /// When true, re-rank results by semantic importance (caller count, churn, symbol kind)
    /// rather than simple match count. Default: false.
    #[serde(default, deserialize_with = "lenient_bool")]
    pub ranked: Option<bool>,
    /// When true, estimate token cost instead of returning content.
    #[serde(default, deserialize_with = "lenient_bool")]
    pub estimate: Option<bool>,
    /// Response token budget; output truncates at a line boundary.
    #[serde(default, deserialize_with = "lenient_u64")]
    pub max_tokens: Option<u64>,
    /// When true, interpret `query` as an ast-grep structural pattern instead of a text search.
    /// Matches AST patterns using tree-sitter. Use `$VAR` for single-node metavariables
    /// and `$$$` for multi-node wildcards. Example: `fn $NAME($$$) { $$$ }`.
    #[serde(default, deserialize_with = "lenient_bool")]
    pub structural: Option<bool>,
    /// Optional open-project ID/alias; exclusive with `projects`. Omit both for
    /// the active project. IDs/aliases only, never paths.
    #[serde(default)]
    pub project: Option<String>,
    /// Feature 012 (Phase 3): target an EXPLICIT subset of open projects by
    /// id/alias, or `["*"]` for every open project. Mutually exclusive with
    /// `project`; an empty list is rejected. Daemon-only.
    // `#[cfg_attr(feature = "server", schemars(with = "Vec<String>"))]` keeps this a plain `type: "array"`
    // schema, NOT the `type: ["array", "null"]` union that strict MCP clients
    // reject (mirrors `SearchTextInput::terms`; enforced by
    // `tests/strict_client_schema_compat.rs`); serde keeps the field optional.
    #[serde(default)]
    #[cfg_attr(feature = "server", schemars(with = "Vec<String>"))]
    pub projects: Option<Vec<String>>,
}

/// Input for `search_files`.
#[derive(Deserialize, Serialize)]
#[cfg_attr(feature = "server", derive(schemars::JsonSchema))]
pub struct SearchFilesInput {
    /// Optional open-project ID or unique name (daemon). Omit for the active
    /// project; local/embedded servers refuse non-matching selectors.
    #[serde(default)]
    pub project: Option<String>,
    /// Daemon only: select open projects by ID/name or `["*"]` for all. Exclusive
    /// with `project`; applies only to plain fuzzy queries. Resolve/coupling modes
    /// stay single-project.
    // `#[cfg_attr(feature = "server", schemars(with = "Vec<String>"))]` keeps this a plain `type: "array"`
    // schema, NOT the `type: ["array", "null"]` union that strict MCP clients
    // reject (mirrors the sibling discovery verbs; enforced by
    // `tests/strict_client_schema_compat.rs`); serde keeps the field optional.
    #[serde(default)]
    #[cfg_attr(feature = "server", schemars(with = "Vec<String>"))]
    pub projects: Option<Vec<String>>,
    /// Filename, folder name, or partial path. Required for search and resolve modes. Optional when `changed_with` is provided.
    #[serde(default)]
    pub query: String,
    /// Optional maximum number of matches to return (default 20, capped at 50).
    #[serde(default, deserialize_with = "lenient_u32")]
    pub limit: Option<u32>,
    /// Optional current file path to boost local results.
    pub current_file: Option<String>,
    /// Deprecated since v7.x: prefer `rank_by="path+cochange"` with
    /// `anchor_path=<path>`. This compatibility path still finds files that
    /// frequently co-change with this file via git temporal coupling, but is
    /// scheduled for removal in v8.x.
    pub changed_with: Option<String>,
    /// Set to true for exact path resolution mode: resolves an ambiguous filename or partial path to one exact project path.
    #[serde(default, deserialize_with = "lenient_bool")]
    pub resolve: Option<bool>,
    /// When true, estimate token cost instead of returning content.
    #[serde(default, deserialize_with = "lenient_bool")]
    pub estimate: Option<bool>,
    /// Response token budget.
    #[serde(default, deserialize_with = "lenient_u64")]
    pub max_tokens: Option<u64>,
    /// When true, append a compact ranking explanation unless ranking diagnostics are disabled by policy.
    /// Missing values default off; `SYMFORGE_DEBUG_RANKING=1` may still default diagnostics on operationally.
    #[serde(default, deserialize_with = "lenient_bool")]
    pub debug_ranking: Option<bool>,
    /// Optional ranking: `"frecency"` fuses available session/persistent history
    /// with path ranking; otherwise the response reports fallback, unavailable,
    /// or policy-disabled evidence. `"path+cochange"` fuses path match with
    /// coupling when `anchor_path` is set and data is ready; otherwise it reports
    /// preparation, fallback, unavailable, stale, or policy-disabled evidence.
    /// Other values (including `None`) keep default tier ordering. The separate
    /// `changed_with=` branch remains compatible.
    #[serde(default)]
    pub rank_by: Option<String>,
    /// Anchor file used as the co-change pivot when `rank_by="path+cochange"`.
    #[serde(default)]
    pub anchor_path: Option<String>,
    /// When true, include vendored/third-party paths (vendor/, node_modules/, third_party/).
    /// Default false -- vendor noise dominates path lookup in repos with embedded grammars.
    #[serde(default, deserialize_with = "lenient_bool")]
    pub include_vendor: Option<bool>,
    /// When true, include personal tooling paths (.claude/gsd-*).
    /// Default false -- personal sidecars rarely answer codebase path questions.
    #[serde(default, deserialize_with = "lenient_bool")]
    pub include_personal_tooling: Option<bool>,
    /// Optional relative path prefix scope, for example `src/` or `src/protocol`.
    pub path_prefix: Option<String>,
}

pub(crate) fn search_symbols_options_from_input(
    input: &SearchSymbolsInput,
) -> Result<search::SymbolSearchOptions, String> {
    let is_browse = input
        .query
        .as_ref()
        .map(|q| q.trim().is_empty())
        .unwrap_or(true);
    let default_limit = if is_browse { 20u32 } else { 50u32 };
    Ok(search::SymbolSearchOptions {
        path_scope: normalize_path_prefix(input.path_prefix.as_deref()),
        search_scope: search::SearchScope::Code,
        result_limit: search::ResultLimit::new(
            input.limit.unwrap_or(default_limit).min(100) as usize
        ),
        noise_policy: search::NoisePolicy {
            include_generated: input.include_generated.unwrap_or(false),
            include_tests: input.include_tests.unwrap_or(false),
            include_vendor: input.include_vendor.unwrap_or(false),
            include_ignored: false,
        },
        include_personal_tooling: input.include_personal_tooling.unwrap_or(false),
        language_filter: parse_language_filter(input.language.as_deref())?,
    })
}

pub(crate) fn search_text_options_from_input(
    input: &SearchTextInput,
) -> Result<search::TextSearchOptions, String> {
    let is_regex = input.regex.unwrap_or(false);
    let is_ranked = input.ranked.unwrap_or(false);
    let structural = input.structural.unwrap_or(false);

    let include_tests = input.include_tests.unwrap_or(!structural || is_regex);
    let include_generated = input.include_generated.unwrap_or(false);

    // When ranked=true the user wants results ordered by importance, which
    // requires scanning broadly first.  A low total_limit starves the
    // ranker — boost it so common terms still surface enough files.
    let total_limit = input.limit.unwrap_or(if is_ranked { 200 } else { 50 }) as usize;
    let (glob, exclude_glob) =
        match negated_glob_as_exclude(input.glob.as_deref(), input.exclude_glob.as_deref()) {
            Some(negated) => (None, Some(negated)),
            None => (input.glob.as_deref(), input.exclude_glob.as_deref()),
        };

    Ok(search::TextSearchOptions {
        path_scope: normalize_path_prefix(input.path_prefix.as_deref()),
        search_scope: if structural {
            search::SearchScope::Code
        } else {
            search::SearchScope::All
        },
        noise_policy: search::NoisePolicy {
            include_generated,
            include_tests,
            include_vendor: input.include_vendor.unwrap_or(false),
            include_ignored: false,
        },
        include_personal_tooling: input.include_personal_tooling.unwrap_or(false),
        language_filter: parse_language_filter(input.language.as_deref())?,
        total_limit,
        max_per_file: input.max_per_file.unwrap_or(5) as usize,
        glob: normalize_search_text_glob(glob),
        exclude_glob: normalize_search_text_glob(exclude_glob),
        context: input.context.map(|context| context as usize),
        case_sensitive: input.case_sensitive,
        whole_word: input.whole_word.unwrap_or(false),
        ranked: is_ranked,
        churn_scores: None,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::process::Stdio;

    use super::{SearchTextInput, search, search_text_options_from_input};
    use crate::index_lifecycle::guidance::search::execute_text_search_for_code_mode;
    use crate::live_index::PublishedGeneration;

    #[test]
    fn negated_glob_becomes_exclude_glob() {
        let options = search_text_options_from_input(&SearchTextInput {
            glob: Some("!*.test.ts".to_string()),
            ..SearchTextInput::default()
        })
        .unwrap();
        assert_eq!(options.glob, None);
        assert_eq!(options.exclude_glob.as_deref(), Some("*.test.ts"));
        let kept = search_text_options_from_input(&SearchTextInput {
            glob: Some("!*.test.ts".to_string()),
            exclude_glob: Some("*.md".to_string()),
            ..SearchTextInput::default()
        })
        .unwrap();
        assert_eq!(kept.exclude_glob.as_deref(), Some("*.md"));
        assert_eq!(kept.glob.as_deref(), Some("!*.test.ts"));
        let globs = search::compile_text_glob_filters(&kept).unwrap();
        assert!(globs.matches("src/a.ts"));
        assert!(!globs.matches("src/a.test.ts"));
        assert!(!globs.matches("docs/a.md"));
    }

    fn locations(
        generation: &PublishedGeneration,
        input: &SearchTextInput,
    ) -> BTreeSet<(String, usize)> {
        execute_text_search_for_code_mode(generation, input, &|_| false)
            .expect("valid search input")
            .result
            .expect("search succeeds")
            .files
            .into_iter()
            .flat_map(|file| {
                let path = file.path;
                file.matches
                    .into_iter()
                    .map(move |matched| (path.clone(), matched.line_number))
            })
            .collect()
    }

    #[test]
    fn text_search_includes_documentation_and_tests_with_ripgrep_parity() {
        let structural = super::search_text_options_from_input(&SearchTextInput {
            structural: Some(true),
            ..SearchTextInput::default()
        })
        .expect("structural defaults");
        assert_eq!(structural.search_scope, super::search::SearchScope::Code);
        assert!(!structural.noise_policy.include_tests);

        let root = tempfile::tempdir().expect("fixture root");
        for dir in ["src", "docs", "tests"] {
            std::fs::create_dir_all(root.path().join(dir)).expect("create fixture directory");
        }
        std::fs::write(
            root.path().join("src/code.rs"),
            "fn fr26_code() -> &'static str { \"FR26_PARITY_NEEDLE\" }\n",
        )
        .expect("write code fixture");
        std::fs::write(
            root.path().join("docs/guide.md"),
            "FR26_PARITY_NEEDLE\nFR26_DOC_ONLY\n",
        )
        .expect("write documentation fixture");
        std::fs::write(
            root.path().join("tests/sample.rs"),
            "fn fr26_test() -> &'static str { \"FR26_PARITY_NEEDLE\" }\n",
        )
        .expect("write test fixture");
        std::fs::write(root.path().join("src/no_match.rs"), "fn ordinary() {}\n")
            .expect("write negative control");

        let shared = crate::live_index::LiveIndex::load(root.path()).expect("load fixture index");
        let generation = shared.published_generation();
        let default = SearchTextInput {
            query: Some("FR26_PARITY_NEEDLE".to_owned()),
            case_sensitive: Some(true),
            ..SearchTextInput::default()
        };
        let expected = BTreeSet::from([
            ("docs/guide.md".to_owned(), 1),
            ("src/code.rs".to_owned(), 1),
            ("tests/sample.rs".to_owned(), 1),
        ]);
        let actual = locations(&generation, &default);
        assert_eq!(
            actual, expected,
            "default search omitted an indexed file class"
        );

        let docs_only = locations(
            &generation,
            &SearchTextInput {
                query: Some("FR26_DOC_ONLY".to_owned()),
                case_sensitive: Some(true),
                ..SearchTextInput::default()
            },
        );
        assert_eq!(
            docs_only,
            BTreeSet::from([("docs/guide.md".to_owned(), 2)]),
            "documentation-only search must return its actual row"
        );

        let tests_excluded = locations(
            &generation,
            &SearchTextInput {
                query: Some("FR26_PARITY_NEEDLE".to_owned()),
                case_sensitive: Some(true),
                include_tests: Some(false),
                ..SearchTextInput::default()
            },
        );
        assert_eq!(
            tests_excluded,
            BTreeSet::from([
                ("docs/guide.md".to_owned(), 1),
                ("src/code.rs".to_owned(), 1),
            ]),
            "include_tests=false must still exclude test files"
        );

        let rg = crate::process_util::hidden_command("rg")
            .args([
                "--no-config",
                "--no-heading",
                "--line-number",
                "--only-matching",
                "--replace",
                "",
                "--fixed-strings",
                "--color",
                "never",
                "--",
                "FR26_PARITY_NEEDLE",
                ".",
            ])
            .current_dir(root.path())
            .stdin(Stdio::null())
            .output();
        let rg = match rg {
            Ok(output) => output,
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    && std::env::var_os("SYMFORGE_REQUIRE_RG").is_none() =>
            {
                eprintln!(
                    "FR-26 ripgrep parity skipped: rg unavailable; set SYMFORGE_REQUIRE_RG=1 to require it"
                );
                return;
            }
            Err(error) => panic!(
                "could not start ripgrep for search parity: {:?}",
                error.kind()
            ),
        };
        assert!(
            rg.status.success(),
            "ripgrep failed on synthetic fixture with status {:?}",
            rg.status.code()
        );
        let rg_locations = String::from_utf8_lossy(&rg.stdout)
            .lines()
            .map(|record| {
                let mut fields = record.splitn(3, ':');
                let path = fields.next().expect("ripgrep path").replace('\\', "/");
                let line = fields
                    .next()
                    .and_then(|line| line.parse::<usize>().ok())
                    .expect("ripgrep line number");
                (path.trim_start_matches("./").to_owned(), line)
            })
            .collect::<BTreeSet<_>>();
        assert_eq!(actual, rg_locations, "ripgrep and search locations differ");
    }
}

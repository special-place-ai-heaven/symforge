use std::time::{Duration, SystemTime};

use crate::domain::LanguageId;
use crate::domain::index::{AdmissionTier, SkipReason};
use crate::watcher_state::{WatcherInfo, WatcherState};

use super::query::normalize_path_query;
use super::search::{NoiseClass, NoisePolicy};
use super::store::{
    IndexLoadSource, IndexState, IndexedFile, LiveIndex, ParseStatus, SnapshotVerifyState,
};
pub struct HealthStats {
    pub file_count: usize,
    pub symbol_count: usize,
    pub parsed_count: usize,
    pub partial_parse_count: usize,
    /// Partial parses that are not explicitly classified as expected vendor noise.
    pub unexpected_partial_parse_count: usize,
    /// Expected partial parses heuristically classified as vendored / third-party
    /// dependency source (path-based: `vendor/`, `node_modules/`, `deps/`, ...).
    /// SF-STRESS-009: this is a heuristic path label, not a soundness proof.
    pub expected_vendor_partial_parse_count: usize,
    /// Expected partial parses heuristically classified as machine-generated /
    /// build output (path-based: `dist/`, `.min.css`, `.map`, generated dirs).
    /// SF-STRESS-009.
    pub expected_generated_partial_parse_count: usize,
    /// Expected partial parses heuristically classified as test fixtures /
    /// snapshots (path-based: `test_data/`, `fixtures/`, `__snapshots__/`, ...).
    /// These are intentionally-malformed inputs, not repo-owned defects.
    /// SF-STRESS-009.
    pub expected_test_fixture_partial_parse_count: usize,
    /// Expected partial parses heuristically classified as server/build template
    /// DSL embedded in a host-grammar file (`{% %}`, `{{ }}`, `<% %>`,
    /// `.mstemplate`). SF-STRESS-009.
    pub expected_template_dsl_partial_parse_count: usize,
    /// Expected partial parses from framework template syntax that the host
    /// tree-sitter grammar cannot model (SF-004: Angular `@if`/`@for`/... in
    /// `.html`, which tree-sitter-html 0.23.2 has no rules for).
    pub expected_framework_partial_parse_count: usize,
    /// Expected partial parses from a known host-language grammar limitation
    /// (SF-003: `import('mod').Member[]` import-type arrays that
    /// tree-sitter-typescript 0.23.2 mis-parses). These are valid source, not
    /// repo-owned defects, so they are bucketed separately from unexpected
    /// partials — but they MUST still be accounted for so the quarantine
    /// registry total matches the header partial count.
    pub expected_language_partial_parse_count: usize,
    pub failed_count: usize,
    pub load_duration: Duration,
    /// Current state of the file watcher.
    pub watcher_state: WatcherState,
    /// Total number of file-system events processed by the watcher.
    pub events_processed: u64,
    /// Wall-clock time of the most recent event processed, if any.
    pub last_event_at: Option<SystemTime>,
    /// Effective debounce window in milliseconds.
    pub debounce_window_ms: u64,
    /// Number of watcher overflow/reconciliation triggers observed.
    pub overflow_count: u64,
    /// Wall-clock time of the most recent overflow event.
    pub last_overflow_at: Option<SystemTime>,
    /// Total stale files refreshed by reconciliation sweeps.
    pub stale_files_found: u64,
    /// Wall-clock time of the most recent reconciliation sweep.
    pub last_reconcile_at: Option<SystemTime>,
    /// Sorted, deduplicated list of files with partial-parse status.
    pub partial_parse_files: Vec<String>,
    /// Sorted, deduplicated list of unexpected partial-parse files.
    pub unexpected_partial_parse_files: Vec<String>,
    /// Sorted, deduplicated list of expected vendored partial-parse files.
    pub expected_vendor_partial_parse_files: Vec<String>,
    /// Sorted, deduplicated list of expected machine-generated partial-parse files.
    pub expected_generated_partial_parse_files: Vec<String>,
    /// Sorted, deduplicated list of expected test-fixture partial-parse files.
    pub expected_test_fixture_partial_parse_files: Vec<String>,
    /// Sorted, deduplicated list of expected template-DSL partial-parse files.
    pub expected_template_dsl_partial_parse_files: Vec<String>,
    /// Sorted, deduplicated list of expected framework template partial-parse files.
    pub expected_framework_partial_parse_files: Vec<String>,
    /// Sorted, deduplicated list of expected host-language-limitation partial-parse
    /// files (SF-003 TypeScript import-type arrays).
    pub expected_language_partial_parse_files: Vec<String>,
    /// Sorted, deduplicated list of files with failed parse status and their error messages.
    pub failed_files: Vec<(String, String)>,
    /// Admission tier counts: (Tier1 indexed, Tier2 metadata-only, Tier3 hard-skipped).
    pub tier_counts: (usize, usize, usize),
    /// Reason the index is empty at startup (e.g. no safe root, auto-index off).
    /// Surfaced as a banner in `health` output so MCP clients see why no symbols loaded.
    pub local_empty_reason: Option<String>,
    /// SF-009: number of Tier-1 (recognized-extension, symbol-bearing) indexed
    /// files that are NOT git-tracked AND NOT gitignored. Surfaced so a user can
    /// SEE when the index holds non-version-controlled scratch source without
    /// changing what gets admitted. FAILS OPEN to `0` when there is no git
    /// repository / no readable index (so a non-git tempdir does not report
    /// every file as untracked). Computed via the git index (`git ls-files`
    /// semantics), NOT the `ignore` crate, which has no tracked-files concept.
    pub untracked_indexed: usize,
}

pub const EXPECTED_VENDOR_PARTIAL_PARSE_REASON: &str = "expected vendor (heuristic path-based): vendored/third-party dependency source; \
not repo-owned, parse loss is upstream";

pub const EXPECTED_GENERATED_PARTIAL_PARSE_REASON: &str = "expected generated (heuristic path-based): machine-generated/build output; \
not hand-authored, parse loss does not indicate a repo defect";

pub const EXPECTED_TEST_FIXTURE_PARTIAL_PARSE_REASON: &str = "expected test fixture (heuristic path-based): test fixture/snapshot; \
often intentionally malformed input, not a repo-owned defect";

pub const EXPECTED_TEMPLATE_DSL_PARTIAL_PARSE_REASON: &str = "expected template DSL (heuristic path/content-based): server/build template \
markers ({% %}/{{ }}/<% %>) the host grammar cannot model; symbols extracted best-effort";

pub const EXPECTED_FRAMEWORK_PARTIAL_PARSE_REASON: &str = "expected framework: Angular template control-flow not supported by tree-sitter-html; \
symbols extracted best-effort";

pub const EXPECTED_LANGUAGE_PARTIAL_PARSE_REASON: &str = "expected language: TypeScript import-type array (import('mod').Member[]) not supported by \
tree-sitter-typescript 0.23.2; symbols extracted best-effort";

/// Angular control-flow block keywords (`@if`/`@for`/`@switch`/`@defer`).
///
/// `scan_angular_text` emits these verbatim as the symbol name, so matching on
/// the extracted symbol name is precise — only an Angular control-flow construct
/// produces a symbol with one of these names. `@let` is excluded here because the
/// scanner emits the binding's *variable name* (not the literal `@let`) and a
/// `@let` declaration has no relational `>` operator, so it is not the parse
/// trigger this bucket excuses.
const ANGULAR_CONTROL_FLOW_KEYWORDS: [&str; 4] = ["@if", "@for", "@switch", "@defer"];

/// SF-004: recognize a partial parse whose ONLY cause is Angular template
/// control-flow (`@if (a > b) {`, `@for`, `@switch`, `@defer`, `@else if`) in a
/// `.html` file. `tree-sitter-html 0.23.2` has zero Angular rules; the `<`/`>`
/// relational operator inside the control expression is lexed as a tag delimiter,
/// producing an ERROR node even though SymForge text-scans the construct and still
/// extracts symbols.
///
/// Soundness — this delegates to
/// [`crate::parsing::is_expected_angular_template_control_flow_limitation`], which
/// validates the WHOLE file via neutralize-and-reparse (the proven SF-003
/// pattern), NOT a single diagnostic line. The cheap pre-gate here keeps the
/// expensive re-parse off the hot path:
///   1. the file is HTML and a partial parse, AND
///   2. at least one extracted symbol is an Angular control-flow block (named
///      `@if`/`@for`/`@switch`/`@defer`; these come ONLY from `scan_angular_text`).
///
/// Only when the pre-gate passes do we re-parse: the file is excused iff
/// neutralizing the relational operators inside the Angular openers makes the
/// whole file parse completely clean. Any unrelated defect (unclosed `<div>`,
/// stray `</div>`/erroneous_end_tag, broken attribute anywhere) keeps the
/// transformed parse dirty, so the real defect is never masked.
pub(crate) fn is_expected_framework_partial_parse(file: &IndexedFile) -> bool {
    use crate::domain::SymbolKind;

    if !matches!(file.language, LanguageId::Html) {
        return false;
    }
    if !matches!(file.parse_status, ParseStatus::PartialParse { .. }) {
        return false;
    }

    let has_angular_control_flow_symbol = file.symbols.iter().any(|s| {
        s.kind == SymbolKind::Module && ANGULAR_CONTROL_FLOW_KEYWORDS.contains(&s.name.as_str())
    });
    if !has_angular_control_flow_symbol {
        return false;
    }

    // Sound confirmation: neutralize ONLY the Angular control-flow relational
    // operators and re-parse the WHOLE file. A clean re-parse proves those
    // operators were the sole cause; any unrelated defect keeps it dirty.
    crate::parsing::is_expected_angular_template_control_flow_limitation(
        &file.language,
        &file.content,
    )
}

/// Heuristic (path-based) classification of a partial parse into an "expected"
/// noise bucket, or `Unexpected` when no heuristic matches.
///
/// SF-STRESS-009: the previous classifier only recognized symforge's own
/// `vendor/tree-sitter-scss/src/` headers, so `expected_vendor_partial` was
/// structurally 0 on every other repo and the headline "unexpected repo-owned
/// partial" metric was dominated by vendored / generated / fixture / template
/// noise. This reuses the SAME path heuristics the search filters use
/// ([`crate::domain::FileClassification`] + [`NoisePolicy::classify_path`]) plus a content
/// signal for template DSLs, so the buckets actually fire.
///
/// These buckets are HEURISTIC and PATH-BASED — they are an honest best-effort
/// label, NOT a neutralize-and-reparse soundness proof (unlike the SF-003 /
/// SF-004 framework/language buckets). The rendered reason strings say so. A
/// genuine repo-owned `src/` partial matches none of these heuristics and stays
/// `Unexpected` (loud).
///
/// Precedence: vendor > generated > test-fixture > template-DSL. Vendor wins so
/// a vendored `dist/` bundle reads as vendor, not generated; test-fixture is
/// checked before template-DSL so a fixture HTML template reads as a fixture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HeuristicPartialBucket {
    Vendor,
    Generated,
    TestFixture,
    TemplateDsl,
    Unexpected,
}

/// Build-template / server-template DSL markers embedded in an otherwise
/// host-grammar file (DTL/Jinja `{% %}`, Go/Handlebars `{{ }}`, EJS/ERB
/// `<% %>`). The host tree-sitter grammar (HTML, CSS, JS) has no rules for these
/// constructs, so they produce ERROR nodes that are a template-engine artifact,
/// not a repo-owned defect. `.mstemplate` filenames (jellyfin) are also covered.
fn has_template_dsl_marker(file: &IndexedFile, path: &str) -> bool {
    let lower_path = path.replace('\\', "/").to_ascii_lowercase();
    if lower_path.contains(".mstemplate.") || lower_path.ends_with(".mstemplate") {
        return true;
    }
    // Only inspect text content for host grammars that can legitimately host a
    // template DSL; skip binary-ish or non-markup languages to keep this cheap
    // and avoid false positives (e.g. `{{` in a Rust macro).
    if !matches!(
        file.language,
        LanguageId::Html | LanguageId::Css | LanguageId::Scss | LanguageId::JavaScript
    ) {
        return false;
    }
    let Ok(text) = std::str::from_utf8(&file.content) else {
        return false;
    };
    text.contains("{%") || text.contains("<%") || text.contains("{{")
}

/// Heuristically bucket a partial parse. See [`HeuristicPartialBucket`].
pub(crate) fn classify_heuristic_partial_bucket(
    path: &str,
    file: &IndexedFile,
    gitignore: Option<&ignore::gitignore::Gitignore>,
) -> HeuristicPartialBucket {
    let noise_class = NoisePolicy::classify_path(path, gitignore);

    // 1. Vendored / third-party dependency source. Either the per-file
    //    classification or the search-side path heuristic flags it.
    if file.classification.is_vendor || matches!(noise_class, NoiseClass::Vendor) {
        return HeuristicPartialBucket::Vendor;
    }

    // 2. Machine-generated / build output (dist/, .min.css, .map, baselines via
    //    the generated path heuristic).
    if file.classification.is_generated || matches!(noise_class, NoiseClass::Generated) {
        return HeuristicPartialBucket::Generated;
    }

    // 3. Test fixtures / snapshots (test_data, fixtures, __snapshots__, ...).
    //    Keyed on the shared test-segment heuristic so rust-analyzer err
    //    fixtures and HTML snapshots, laravel bad-syntax fixtures, and
    //    TypeScript baselines stop counting as repo-owned defects.
    if file.classification.is_test {
        return HeuristicPartialBucket::TestFixture;
    }

    // 4. Server/build template DSL embedded in a host-grammar file.
    if has_template_dsl_marker(file, path) {
        return HeuristicPartialBucket::TemplateDsl;
    }

    HeuristicPartialBucket::Unexpected
}

/// Owned per-path admission-tier lookup result for protocol handlers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdmissionTierLookupView {
    pub tier: AdmissionTier,
    pub path: String,
    pub size: Option<u64>,
    pub extension: Option<String>,
    pub language: Option<LanguageId>,
    pub reason: Option<SkipReason>,
}

impl LiveIndex {
    /// Capture per-path admission-tier metadata without changing tool response behavior.
    pub fn capture_admission_tier_lookup_view(
        &self,
        relative_path: &str,
    ) -> Option<AdmissionTierLookupView> {
        let path = normalize_path_query(relative_path);
        if let Some(entry) = self.manifest_entries.iter().find(|entry| {
            normalize_path_query(super::store::scouted_catalog_path(&entry.path)) == path
        }) && let Some(decision) = super::store::compatibility_admission_decision(entry)
        {
            let entry_path = super::store::scouted_catalog_path(&entry.path).to_string();
            return Some(AdmissionTierLookupView {
                tier: decision.tier,
                path: entry_path.clone(),
                size: Some(entry.size),
                extension: std::path::Path::new(&entry_path)
                    .extension()
                    .and_then(|extension| extension.to_str())
                    .map(ToOwned::to_owned),
                language: entry.language,
                reason: decision.reason,
            });
        }
        if let Some(file) = self.files.get(&path) {
            return Some(AdmissionTierLookupView {
                tier: AdmissionTier::Normal,
                path: file.relative_path.clone(),
                size: Some(file.byte_len),
                extension: None,
                language: Some(file.language),
                reason: None,
            });
        }

        None
    }

    /// Number of indexed files.
    pub fn file_count(&self) -> usize {
        self.files.len()
    }

    /// Total symbols across all indexed files.
    pub fn symbol_count(&self) -> usize {
        self.files.values().map(|f| f.symbols.len()).sum()
    }

    /// `true` when the index has been loaded and the circuit breaker has NOT tripped.
    ///
    /// Delegates to [`Self::index_state`] so the two never disagree — an index the
    /// tool guards refuse must not report itself ready in `status`.
    pub fn is_ready(&self) -> bool {
        matches!(self.index_state(), IndexState::Ready)
    }

    /// Returns the current index state.
    pub fn index_state(&self) -> IndexState {
        if self.is_empty {
            return IndexState::Empty;
        }
        // A bootstrap placeholder that acquired files — targeted-retrieval
        // freshening admits one before the detached initial load binds a root —
        // has no `indexed_root`, so `capture_published_manifest` returns None,
        // publication captures no source identity, and knowledge publishes
        // unbound (`source=unknown`). It is not Ready; it is still loading.
        //
        // Gate on `load_source`, NOT on `indexed_root.is_none()`: the P1
        // local-ref lane (`LiveIndex::from_source_files`) is legitimately
        // rootless and builds its own source identity unconditionally
        // (`build_ref_source_generation`), so a root-based guard would pin that
        // lane at Loading forever.
        if self.load_source == IndexLoadSource::EmptyBootstrap {
            // Two different placeholders share `EmptyBootstrap`, and only one of
            // them has a load coming. The cold-start lane in `main` spawns a
            // detached `reload_for_state_placement`, so Loading is true and
            // transient. The no-root lane — `main`'s `else` arm, the one that
            // calls `set_local_empty_reason` — spawns NOTHING: `watcher_root` is
            // None, so the `if let Some(ref root) = watcher_root` guard never
            // fires and no reload ever runs, so `load_source` can never leave
            // `EmptyBootstrap`. Reporting Loading there tells the agent to retry
            // something that never lands AND hides
            // `format::empty_index_recovery_hint` — the only message naming the
            // real recovery. `local_empty_reason` is set in that lane, and by the
            // daemon's `bootstrap_project_index_within` when its background load
            // fails (no load is coming there either), and cleared by
            // `apply_reload_data` beside its `load_source` and `indexed_root`
            // assignments, so it is the discriminator.
            //
            // Cited by NAME, not line number: the original versions of these
            // comments were 50+ lines stale within one edit of being written. A
            // citation that rots on the next insertion is decoration, not
            // evidence. Symbol names survive edits and are greppable.
            return if self.local_empty_reason().is_some() {
                IndexState::Empty
            } else {
                IndexState::Loading
            };
        }
        if matches!(
            self.snapshot_verify_state,
            SnapshotVerifyState::Pending | SnapshotVerifyState::Running(_)
        ) {
            return IndexState::Loading;
        }
        // A verify that died leaves every restored row unproven. Degraded, not
        // Loading (nothing is coming) and not Ready (nothing was verified): the
        // guards refuse on it exactly as on a tripped breaker.
        if let SnapshotVerifyState::Failed(report) = &self.snapshot_verify_state {
            return IndexState::CircuitBreakerTripped {
                summary: format!(
                    "snapshot verify failed ({}); the {} restored files stay hidden until \
                     index_folder rebuilds this project from source",
                    report.reason.as_deref().unwrap_or("no reason recorded"),
                    report.mismatch_count
                ),
            };
        }
        if self.cb_state.is_tripped() {
            IndexState::CircuitBreakerTripped {
                summary: self.cb_state.summary(),
            }
        } else {
            IndexState::Ready
        }
    }

    /// Returns the wall-clock time when the index was last loaded.
    pub fn loaded_at_system(&self) -> SystemTime {
        self.loaded_at_system
    }

    /// SF-009: count Tier-1 indexed files that are NOT git-tracked AND NOT
    /// gitignored — i.e. recognized-extension source files that have been admitted
    /// into the index but are not under version control. Surfacing only; this does
    /// NOT change admission.
    ///
    /// **Fails open to `0`** when:
    ///   - the index has no recorded root (`indexed_root` is `None`), or
    ///   - no git repository is discoverable from that root, or
    ///   - the git index cannot be read (e.g. a freshly `git init`-ed repo with no
    ///     index yet).
    ///
    /// Without this fail-open, every file in a non-git working tree would count as
    /// "untracked", which is noise, not signal. The tracked set is derived from the
    /// git index (`git ls-files` semantics) via [`crate::git::GitRepo`], NOT the
    /// `ignore` crate — the `ignore` crate models gitignore rules but has no concept
    /// of which files are tracked.
    ///
    /// Covers BOTH index-build paths uniformly: it reads `self.files` (the
    /// Tier-1 population) regardless of whether the index was built by
    /// `LiveIndex::load` or `build_reload_data` (the reload / `index_folder`
    /// path). Both now run the same admission pipeline over `discover_all_files`,
    /// so they admit the same Tier-2 population; the Tier-1 set this count
    /// inspects lives in `self.files` either way.
    fn count_untracked_indexed(&self) -> usize {
        // Fail open: no recorded root means we cannot anchor a git lookup.
        let Some(root) = self.indexed_root.as_ref() else {
            return 0;
        };

        // Fail open: no git repo discoverable, or no readable index.
        let Ok(git_repo) = crate::git::GitRepo::open(root) else {
            return 0;
        };
        let Ok(tracked) = git_repo.tracked_paths() else {
            return 0;
        };

        // Empty tracked set: treat as fail-open. A repo with a readable but empty
        // index (no committed/staged files) would otherwise flag every indexed file
        // as untracked, which is the every-file-counts failure mode we avoid.
        if tracked.is_empty() {
            return 0;
        }

        let tracked_set: std::collections::HashSet<&str> =
            tracked.iter().map(|p| p.as_str()).collect();

        self.files
            .keys()
            .filter(|path| !tracked_set.contains(path.as_str()) && !self.is_path_gitignored(path))
            .count()
    }

    /// Compute health statistics for the index.
    ///
    /// Watcher fields are populated with safe defaults (Off state, zero counts).
    /// Use `health_stats_with_watcher` when a watcher is active.
    pub fn health_stats(&self) -> HealthStats {
        let mut parsed_count = 0usize;
        let mut partial_parse_count = 0usize;
        let mut failed_count = 0usize;
        let mut symbol_count = 0usize;

        for file in self.files.values() {
            symbol_count += file.symbols.len();
            match &file.parse_status {
                ParseStatus::Parsed => parsed_count += 1,
                ParseStatus::PartialParse { .. } => partial_parse_count += 1,
                ParseStatus::Failed { .. } => failed_count += 1,
            }
        }

        let mut partial_parse_files = Vec::new();
        let mut unexpected_partial_parse_files = Vec::new();
        let mut expected_vendor_partial_parse_files = Vec::new();
        let mut expected_generated_partial_parse_files = Vec::new();
        let mut expected_test_fixture_partial_parse_files = Vec::new();
        let mut expected_template_dsl_partial_parse_files = Vec::new();
        let mut expected_framework_partial_parse_files = Vec::new();
        let mut expected_language_partial_parse_files = Vec::new();
        for (path, file) in &self.files {
            if matches!(file.parse_status, ParseStatus::PartialParse { .. }) {
                partial_parse_files.push(path.clone());
                // Precedence: the two SOUND (neutralize-and-reparse) buckets are
                // tried first so a proven framework/language limitation keeps its
                // precise label even when it sits under a heuristic path; the
                // heuristic path/content buckets then absorb the broad
                // vendored/generated/fixture/template noise (SF-STRESS-009).
                if is_expected_framework_partial_parse(file) {
                    // SF-004: a partial parse caused only by Angular template
                    // control-flow (`@if`/`@for`/... in `.html`) that
                    // tree-sitter-html cannot model. Symbols are still extracted
                    // best-effort; this is a known framework limitation, not a
                    // repo-owned defect, so it is bucketed separately and never
                    // counted as an unexpected partial.
                    expected_framework_partial_parse_files.push(path.clone());
                } else if crate::parsing::is_expected_typescript_import_type_array_limitation(
                    &file.language,
                    &file.content,
                    crate::domain::LanguageId::is_tsx_path(path),
                ) {
                    // SF-003: a partial parse caused only by the known
                    // tree-sitter-typescript 0.23.2 import-type-array grammar
                    // limitation is valid TypeScript. It is never counted as an
                    // unexpected repo-owned partial (it is not a real defect), but
                    // it IS bucketed as an expected language-grammar partial so the
                    // quarantine registry accounts for every partial parse — the
                    // header partial count and the registry total stay in sync.
                    expected_language_partial_parse_files.push(path.clone());
                } else {
                    // SF-STRESS-009: heuristic path/content classification. These
                    // labels are honest best-effort, NOT soundness proofs — the
                    // rendered reasons say "heuristic". A genuine repo-owned `src/`
                    // partial matches none of these and stays Unexpected (loud).
                    match classify_heuristic_partial_bucket(
                        path,
                        file,
                        self.gitignore
                            .as_ref()
                            .and_then(|rules| rules.noise.as_ref()),
                    ) {
                        HeuristicPartialBucket::Vendor => {
                            expected_vendor_partial_parse_files.push(path.clone());
                        }
                        HeuristicPartialBucket::Generated => {
                            expected_generated_partial_parse_files.push(path.clone());
                        }
                        HeuristicPartialBucket::TestFixture => {
                            expected_test_fixture_partial_parse_files.push(path.clone());
                        }
                        HeuristicPartialBucket::TemplateDsl => {
                            expected_template_dsl_partial_parse_files.push(path.clone());
                        }
                        HeuristicPartialBucket::Unexpected => {
                            unexpected_partial_parse_files.push(path.clone());
                        }
                    }
                }
            }
        }
        partial_parse_files.sort();
        partial_parse_files.dedup();
        unexpected_partial_parse_files.sort();
        unexpected_partial_parse_files.dedup();
        expected_vendor_partial_parse_files.sort();
        expected_vendor_partial_parse_files.dedup();
        expected_generated_partial_parse_files.sort();
        expected_generated_partial_parse_files.dedup();
        expected_test_fixture_partial_parse_files.sort();
        expected_test_fixture_partial_parse_files.dedup();
        expected_template_dsl_partial_parse_files.sort();
        expected_template_dsl_partial_parse_files.dedup();
        expected_framework_partial_parse_files.sort();
        expected_framework_partial_parse_files.dedup();
        expected_language_partial_parse_files.sort();
        expected_language_partial_parse_files.dedup();

        let mut failed_files: Vec<(String, String)> = self
            .files
            .iter()
            .filter_map(|(path, f)| {
                if let ParseStatus::Failed { error } = &f.parse_status {
                    Some((path.clone(), error.clone()))
                } else {
                    None
                }
            })
            .collect();
        failed_files.sort_by(|a, b| a.0.cmp(&b.0));

        HealthStats {
            file_count: self.files.len(),
            symbol_count,
            parsed_count,
            partial_parse_count,
            unexpected_partial_parse_count: unexpected_partial_parse_files.len(),
            expected_vendor_partial_parse_count: expected_vendor_partial_parse_files.len(),
            expected_generated_partial_parse_count: expected_generated_partial_parse_files.len(),
            expected_test_fixture_partial_parse_count: expected_test_fixture_partial_parse_files
                .len(),
            expected_template_dsl_partial_parse_count: expected_template_dsl_partial_parse_files
                .len(),
            expected_framework_partial_parse_count: expected_framework_partial_parse_files.len(),
            expected_language_partial_parse_count: expected_language_partial_parse_files.len(),
            failed_count,
            load_duration: self.load_duration,
            watcher_state: WatcherState::Off,
            events_processed: 0,
            last_event_at: None,
            debounce_window_ms: 200,
            overflow_count: 0,
            last_overflow_at: None,
            stale_files_found: 0,
            last_reconcile_at: None,
            partial_parse_files,
            unexpected_partial_parse_files,
            expected_vendor_partial_parse_files,
            expected_generated_partial_parse_files,
            expected_test_fixture_partial_parse_files,
            expected_template_dsl_partial_parse_files,
            expected_framework_partial_parse_files,
            expected_language_partial_parse_files,
            failed_files,
            tier_counts: self.tier_counts(),
            local_empty_reason: self.local_empty_reason(),
            untracked_indexed: self.count_untracked_indexed(),
        }
    }

    /// Compute health statistics, populating watcher fields from the provided `WatcherInfo`.
    ///
    /// Use this variant when the file watcher is active and its state should be reflected
    /// in health reports.
    pub fn health_stats_with_watcher(&self, watcher: &WatcherInfo) -> HealthStats {
        let mut stats = self.health_stats();
        stats.watcher_state = watcher.state.clone();
        stats.events_processed = watcher.events_processed;
        stats.last_event_at = watcher.last_event_at;
        stats.debounce_window_ms = watcher.debounce_window_ms;
        stats.overflow_count = watcher.overflow_count;
        stats.last_overflow_at = watcher.last_overflow_at;
        stats.stale_files_found = watcher.stale_files_found;
        stats.last_reconcile_at = watcher.last_reconcile_at;
        stats
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::FileClassification;
    use crate::live_index::store::{IndexedFile, ParseStatus};
    use std::sync::Arc;

    fn partial_ts_file(path: &str, content: &str) -> IndexedFile {
        IndexedFile {
            relative_path: path.to_string(),
            language: LanguageId::TypeScript,
            classification: FileClassification::for_code_path(path),
            content: content.as_bytes().to_vec(),
            symbols: Vec::new(),
            parse_status: ParseStatus::PartialParse {
                warning: "syntax error".to_string(),
            },
            parse_diagnostic: None,
            byte_len: content.len() as u64,
            content_hash: "test-hash".to_string(),
            references: Vec::new(),
            alias_map: std::collections::HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        }
    }

    /// Build a partial-parse file with an explicit language and content. Used by
    /// the SF-STRESS-009 heuristic-bucket tests, which need non-TypeScript host
    /// grammars (HTML/CSS) and varied vendor/generated/fixture/template paths.
    fn partial_file(path: &str, language: LanguageId, content: &str) -> IndexedFile {
        IndexedFile {
            relative_path: path.to_string(),
            language,
            classification: FileClassification::for_code_path(path),
            content: content.as_bytes().to_vec(),
            symbols: Vec::new(),
            parse_status: ParseStatus::PartialParse {
                warning: "syntax error".to_string(),
            },
            parse_diagnostic: None,
            byte_len: content.len() as u64,
            content_hash: "test-hash".to_string(),
            references: Vec::new(),
            alias_map: std::collections::HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        }
    }

    fn index_with_files(files: Vec<IndexedFile>) -> LiveIndex {
        let mut index = LiveIndex::empty_live_index();
        index.is_empty = false;
        for file in files {
            index
                .files
                .insert(file.relative_path.clone(), Arc::new(file));
        }
        index
    }

    /// Regression for the health accounting mismatch: a TypeScript file whose
    /// partial parse is excused as the known SF-003 import-type-array grammar
    /// limitation MUST still be accounted for in the quarantine registry.
    ///
    /// Before the fix it was counted in `partial_parse_count` (the header) but
    /// landed in NO category vector, so the registry `total` (which sums the
    /// named buckets) was less than the header partial count — the excused file
    /// was invisible to every diagnostic list.
    #[test]
    fn sf003_excused_partial_is_accounted_in_quarantine_registry() {
        // The exact reported SF-003 repro shape (tree-sitter-typescript 0.23.2
        // mis-parses the `[]` suffix on an import-type member). This genuinely
        // produces a partial parse but is a known grammar limitation, not a
        // repo-owned defect.
        let excused = partial_ts_file("src/app.ts", "type S = import('rxjs').Subscription[];");
        // A genuinely broken TypeScript file — a real repo-owned partial.
        let broken = partial_ts_file("src/broken.ts", "function f( { return ;");

        let stats = index_with_files(vec![excused, broken]).health_stats();

        // Header counts both as partial.
        assert_eq!(
            stats.partial_parse_count, 2,
            "both files are ParseStatus::PartialParse"
        );

        // The registry total must equal partial + failed: every partial file is
        // accounted for in exactly one named category.
        let registry_total = stats.unexpected_partial_parse_count
            + stats.expected_vendor_partial_parse_count
            + stats.expected_framework_partial_parse_count
            + stats.expected_language_partial_parse_count
            + stats.failed_count;
        assert_eq!(
            registry_total,
            stats.partial_parse_count + stats.failed_count,
            "registry total must account for every partial parse (header={}, \
             unexpected={}, vendor={}, framework={}, language={}, failed={})",
            stats.partial_parse_count,
            stats.unexpected_partial_parse_count,
            stats.expected_vendor_partial_parse_count,
            stats.expected_framework_partial_parse_count,
            stats.expected_language_partial_parse_count,
            stats.failed_count,
        );

        // The SF-003 file is bucketed as an expected language-grammar partial,
        // NOT as an unexpected repo-owned defect.
        assert_eq!(
            stats.expected_language_partial_parse_count, 1,
            "the SF-003 import-type-array file is an expected language partial"
        );
        assert!(
            stats
                .expected_language_partial_parse_files
                .contains(&"src/app.ts".to_string()),
            "the SF-003 file must appear in the expected-language partial list"
        );

        // The genuinely broken file remains an unexpected repo-owned partial.
        assert_eq!(stats.unexpected_partial_parse_count, 1);
        assert!(
            stats
                .unexpected_partial_parse_files
                .contains(&"src/broken.ts".to_string()),
            "the genuinely broken file stays an unexpected partial"
        );
    }

    /// SF-STRESS-009: the heuristic classifier must fire on the corpus-proven
    /// path shapes. A `deps/` vendored partial, a `dist/.min.css` generated
    /// partial, a `__snapshots__`/`test_data` fixture partial, and a `{% %}`
    /// template-DSL partial must each land in their own expected bucket, while a
    /// genuine repo-owned `src/` partial stays UNEXPECTED (loud). Before the fix
    /// every one of these counted as an unexpected repo-owned partial.
    #[test]
    fn sf009_heuristic_buckets_fire_on_corpus_path_shapes() {
        // redis-shape: a vendored dependency under deps/ (was unexpected).
        let deps_vendor = partial_file(
            "deps/hiredis/sds.c",
            LanguageId::C,
            "struct sds { int len } badly_formed",
        );
        // laravel/bootstrap-shape: minified generated CSS under dist/.
        let dist_generated = partial_file(
            "dist/css/bootstrap.min.css",
            LanguageId::Css,
            ".a{color:#fff} .b{ broken",
        );
        // rust-analyzer/TypeScript-shape: an intentionally-malformed snapshot
        // fixture under __snapshots__ / test_data.
        let snapshot_fixture = partial_file(
            "crates/parser/test_data/parser/err/0000_unclosed.rs",
            LanguageId::Rust,
            "fn f( { // deliberately unclosed fixture",
        );
        // django/caddy-shape: a server-template DSL embedded in HTML ({% %}).
        let template_dsl = partial_file(
            "django/contrib/admin/templates/admin/base.html",
            LanguageId::Html,
            "<html>{% load i18n static tz %}<body>{% if user %}</body>",
        );
        // A genuine repo-owned source partial — must stay loud.
        let real_src = partial_file("src/app/widget.ts", LanguageId::TypeScript, "function f( {");

        let stats = index_with_files(vec![
            deps_vendor,
            dist_generated,
            snapshot_fixture,
            template_dsl,
            real_src,
        ])
        .health_stats();

        // Every partial is accounted for exactly once: the registry total equals
        // the header partial count (the load-bearing invariant).
        let registry_total = stats.unexpected_partial_parse_count
            + stats.expected_vendor_partial_parse_count
            + stats.expected_generated_partial_parse_count
            + stats.expected_test_fixture_partial_parse_count
            + stats.expected_template_dsl_partial_parse_count
            + stats.expected_framework_partial_parse_count
            + stats.expected_language_partial_parse_count;
        assert_eq!(
            registry_total, stats.partial_parse_count,
            "every partial must be bucketed exactly once (header={}, sum={})",
            stats.partial_parse_count, registry_total
        );

        assert!(
            stats
                .expected_vendor_partial_parse_files
                .contains(&"deps/hiredis/sds.c".to_string()),
            "a deps/ partial must bucket as expected_vendor: {:?}",
            stats.expected_vendor_partial_parse_files
        );
        assert!(
            stats
                .expected_generated_partial_parse_files
                .contains(&"dist/css/bootstrap.min.css".to_string()),
            "a dist/.min.css partial must bucket as expected_generated: {:?}",
            stats.expected_generated_partial_parse_files
        );
        assert!(
            stats
                .expected_test_fixture_partial_parse_files
                .contains(&"crates/parser/test_data/parser/err/0000_unclosed.rs".to_string()),
            "a test_data fixture partial must bucket as expected_test_fixture: {:?}",
            stats.expected_test_fixture_partial_parse_files
        );
        assert!(
            stats
                .expected_template_dsl_partial_parse_files
                .contains(&"django/contrib/admin/templates/admin/base.html".to_string()),
            "a {{% %}} template partial must bucket as expected_template_dsl: {:?}",
            stats.expected_template_dsl_partial_parse_files
        );

        // The genuine repo-owned source partial stays UNEXPECTED — heuristics
        // must never silence a real loss.
        assert_eq!(
            stats.unexpected_partial_parse_count, 1,
            "exactly one genuine repo-owned partial remains unexpected"
        );
        assert!(
            stats
                .unexpected_partial_parse_files
                .contains(&"src/app/widget.ts".to_string()),
            "the real src/ partial must stay unexpected (loud): {:?}",
            stats.unexpected_partial_parse_files
        );
    }

    /// SF-STRESS-009: vendor wins over generated. A vendored file that also looks
    /// generated (`node_modules/.../bundle.min.js`) buckets as vendor, not
    /// generated — the more accurate root cause.
    #[test]
    fn sf009_vendor_precedence_over_generated() {
        let vendored_bundle = partial_file(
            "node_modules/some-pkg/dist/bundle.min.js",
            LanguageId::JavaScript,
            "var a = { broken",
        );
        let stats = index_with_files(vec![vendored_bundle]).health_stats();

        assert_eq!(stats.expected_vendor_partial_parse_count, 1);
        assert_eq!(stats.expected_generated_partial_parse_count, 0);
        assert!(
            stats
                .expected_vendor_partial_parse_files
                .contains(&"node_modules/some-pkg/dist/bundle.min.js".to_string()),
            "vendored path must win the vendor bucket over the generated heuristic"
        );
    }

    /// SF-STRESS-009: the template-DSL content signal must not fire on a plain
    /// host-grammar file with no template markers — those stay unexpected.
    #[test]
    fn sf009_template_dsl_requires_markers() {
        let plain_html = partial_file(
            "src/views/page.html",
            LanguageId::Html,
            "<html><body><div></body></html>",
        );
        let stats = index_with_files(vec![plain_html]).health_stats();

        assert_eq!(
            stats.expected_template_dsl_partial_parse_count, 0,
            "a marker-free HTML partial must NOT bucket as template-DSL"
        );
        assert_eq!(
            stats.unexpected_partial_parse_count, 1,
            "a marker-free repo-owned HTML partial stays unexpected"
        );
    }
}

// ── Frozen SEAM-HEALTH anchors (C5) ────────────────────────────────────────
// The V11 health projection keeps committed generations and bounded
// attempts as DISJOINT ledgers (`index_lifecycle::query::HealthProjection`);
// these are the two halves at their live surface, split by
// [`split_health_projection`] so a renderer cannot conflate them back into
// one number.

/// The committed-generation half of the committed-versus-attempt split.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommittedGenerationHealth {
    /// Generations that reached the single commit point.
    pub committed_generations: u64,
}

/// The bounded-attempt half of the committed-versus-attempt split.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AttemptHealth {
    /// Attempts admitted under the verification work bound.
    pub bounded_attempts: u64,
}

/// Split the V11 projection into its two live-surface halves.
pub fn split_health_projection(
    projection: crate::live_index::index_lifecycle::query::HealthProjection,
) -> (CommittedGenerationHealth, AttemptHealth) {
    (
        CommittedGenerationHealth {
            committed_generations: projection.committed_generations,
        },
        AttemptHealth {
            bounded_attempts: projection.bounded_attempts,
        },
    )
}

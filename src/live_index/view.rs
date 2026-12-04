//! SEMVER: these types are intentionally **NOT** part of the frozen `embed`
//! contract (`src/embed.rs` `contract` module). They are reachable by embedders
//! only via the deep-path re-export `symforge::embed::live_index::view::*` and
//! are explicitly UNSTABLE (internals may churn at MINOR).
//! Do not add them to `embed.rs` or its contract test (D3 / SC-011).
//!
//! Invariants:
//! * `LiveIndex` is unchanged; the commit identity lives on [`IndexBase`], never
//!   inside `LiveIndex` (avoids touching the frozen `LiveIndex` contract).
//! * An [`IndexBase`] is immutable once published; a new commit produces a NEW
//!   `IndexBase` (new key + incremented `base_generation`), never a mutation.
//! * `base_generation` is a NEW counter distinct from
//!   `SharedIndexHandle::project_generation` (project identity vs commit
//!   identity, research D2).

use std::path::PathBuf;
use std::sync::Arc;

use crate::domain::{ReferenceKind, ReferenceRecord};

use super::search::{
    PathScope, SymbolMatchTier, SymbolSearchOptions, TextSearchError, TextSearchOptions,
    TextSearchResult, search_symbols_with_options, search_text_with_options,
};
use super::store::{IndexedFile, LiveIndex};
use crate::live_index::query::{SearchFilesHit, SearchFilesView};

/// The commit identity component of a [`BaseKey`].
///
/// `Sha` carries `head_sha` (`git.rs:403`); `Dirtyless` is the sentinel used
/// when the canonical root is not a git repository (so a non-git tree still has
/// a stable, shareable base identity).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum CommitId {
    /// Resolved git HEAD sha for the canonical root.
    Sha(String),
    /// Sentinel for a non-git canonical root.
    Dirtyless,
}

/// Identity of an immutable set of repository facts.
///
/// Two consumers with an equal `BaseKey` MUST share one [`IndexBase`]
/// allocation (SC-002). Different worktrees of one logical repo have different
/// `canonical_root`s and therefore distinct keys (no cross-state contamination,
/// User Story 3 edge case).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct BaseKey {
    /// The declared, canonicalized workspace root.
    pub canonical_root: PathBuf,
    /// `head_sha` or [`CommitId::Dirtyless`] when not a git repo.
    pub commit: CommitId,
}

impl BaseKey {
    pub fn new(canonical_root: impl Into<PathBuf>, commit: CommitId) -> Self {
        Self {
            canonical_root: canonical_root.into(),
            commit,
        }
    }
}

/// Wraps the existing immutable snapshot with a sharable identity + fence token.
///
/// The base payload type is `Arc<LiveIndex>` — already contracted in `embed.rs`
/// — so the base layer needs zero facade change (D3 / SC-011). `base_generation`
/// is a NEW monotonic counter, distinct from `project_generation`.
#[derive(Clone)]
pub struct IndexBase {
    /// Sharable identity `(canonical_root, commit)`.
    pub key: BaseKey,
    /// The existing immutable snapshot, shared by `Arc` across consumers.
    pub index: Arc<LiveIndex>,
    pub base_generation: u64,
    #[cfg(feature = "server")]
    pub(crate) evidence: Option<crate::protocol::result_status::ProjectEvidence>,
}

impl IndexBase {
    /// Publish a base for `key` at `base_generation` wrapping `index`.
    pub fn new(key: BaseKey, index: Arc<LiveIndex>, base_generation: u64) -> Self {
        Self {
            key,
            index,
            base_generation,
            #[cfg(feature = "server")]
            evidence: None,
        }
    }

    #[cfg(feature = "server")]
    pub(crate) fn from_publication(
        key: BaseKey,
        project_name: &str,
        generation: &super::PublishedGeneration,
    ) -> Self {
        let evidence =
            crate::daemon::snapshot_project_evidence(&key.canonical_root, project_name, generation);
        Self {
            key,
            index: Arc::clone(&generation.live),
            base_generation: 1,
            evidence: Some(evidence),
        }
    }
}

pub struct IndexView<'a> {
    base: &'a LiveIndex,
}

impl<'a> IndexView<'a> {
    pub fn base_only(base: &'a LiveIndex) -> Self {
        Self { base }
    }

    pub fn get_file(&self, relative_path: &str) -> Option<&IndexedFile> {
        self.base.get_file(relative_path)
    }

    pub fn all_files(&self) -> Vec<(String, &IndexedFile)> {
        self.base.all_files().map(|(p, f)| (p.clone(), f)).collect()
    }

    pub fn search_symbols(
        &self,
        query: &str,
        kind_filter: Option<&str>,
        options: &SymbolSearchOptions,
    ) -> Vec<ViewSymbolHit> {
        search_symbols_with_options(self.base, query, kind_filter, options)
            .hits
            .into_iter()
            .map(|hit| ViewSymbolHit {
                name: hit.name,
                path: hit.path,
                kind: hit.kind,
                line: hit.line,
                tier: hit.tier,
            })
            .collect()
    }

    pub fn search_text(
        &self,
        query: Option<&str>,
        terms: Option<&[String]>,
        regex: bool,
        options: &TextSearchOptions,
    ) -> Result<TextSearchResult, TextSearchError> {
        search_text_with_options(self.base, query, terms, regex, options)
    }

    pub fn find_references(
        &self,
        name: &str,
        kind_filter: Option<ReferenceKind>,
        include_filtered: bool,
    ) -> Vec<(String, &'a ReferenceRecord)> {
        self.base
            .find_references_for_name(name, kind_filter, include_filtered)
            .into_iter()
            .map(|(path, reference)| (path.to_string(), reference))
            .collect()
    }
}

/// A symbol hit from a single [`IndexView`] search, before project attribution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViewSymbolHit {
    pub name: String,
    pub path: String,
    pub kind: String,
    pub line: u32,
    pub tier: SymbolMatchTier,
}

/// Selects which projects in a [`WorkingSet`] a cross-project query targets
/// (FR-004 / SC-001).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Targets {
    /// A single project by id.
    One(String),
    /// An explicit subset of project ids.
    Subset(Vec<String>),
    /// Every project in the working set.
    All,
}

impl Targets {
    /// Whether `project_id` is selected by these targets.
    fn selects(&self, project_id: &str) -> bool {
        match self {
            Self::One(id) => id == project_id,
            Self::Subset(ids) => ids.iter().any(|id| id == project_id),
            Self::All => true,
        }
    }
}

/// A query hit tagged with the project it came from (FR-004 / SC-001). Generic
/// over the per-view hit payload so symbol/text/reference queries can all attach
/// source attribution uniformly.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectHit<T> {
    /// The id of the working-set project this hit came from.
    pub project_id: String,
    /// The underlying per-view hit.
    pub hit: T,
}

#[derive(Clone)]
pub struct WorkingSetEntry {
    /// Stable per-consumer project identity (used for hit attribution + targeting).
    pub project_id: String,
    /// The shared immutable base (shared by `Arc` across consumers, SC-002).
    pub base: Arc<IndexBase>,
}

/// A single consumer's set of open projects (data-model `WorkingSet`).
///
/// Supports add/remove/get/iter and cross-project query with source-attributed
/// results (FR-004 / SC-001). Mutations affect ONLY this consumer's working set
/// (FR-006). Two consumers' working sets that hold the same `(canonical_root,
/// commit)` base MUST be passed the SAME `Arc<IndexBase>` by the caller so the
/// base allocation is shared (SC-002); see [`WorkingSet::add`].
#[derive(Clone, Default)]
pub struct WorkingSet {
    entries: Vec<WorkingSetEntry>,
}

impl WorkingSet {
    /// An empty working set.
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    /// SC-002 CONTRACT: the CALLER owns base sharing. To share one `IndexBase`
    /// allocation across two projects (in this set or across consumers), pass a
    /// clone of the SAME `Arc<IndexBase>` (`Arc::clone`) to each `add`. This
    /// method stores the `Arc` as given; it never deep-copies the base. Adding
    /// the same `(canonical_root, commit)` via distinct `Arc`s would NOT share —
    /// that is a caller error the registry layer (Phase 3) is responsible for
    /// avoiding by interning bases by `BaseKey`. See
    /// [`WorkingSet::shares_base_with`] for an assertion helper.
    pub fn add(&mut self, project_id: impl Into<String>, base: Arc<IndexBase>) {
        let project_id = project_id.into();
        if let Some(slot) = self.get_mut(&project_id) {
            slot.base = base;
        } else {
            self.entries.push(WorkingSetEntry { project_id, base });
        }
    }

    /// Remove a project by id. Returns the removed entry if present.
    pub fn remove(&mut self, project_id: &str) -> Option<WorkingSetEntry> {
        let pos = self
            .entries
            .iter()
            .position(|e| e.project_id == project_id)?;
        Some(self.entries.remove(pos))
    }

    /// Borrow a project entry by id.
    pub fn get(&self, project_id: &str) -> Option<&WorkingSetEntry> {
        self.entries.iter().find(|e| e.project_id == project_id)
    }

    pub fn get_mut(&mut self, project_id: &str) -> Option<&mut WorkingSetEntry> {
        self.entries.iter_mut().find(|e| e.project_id == project_id)
    }

    /// Iterate the working-set entries in insertion order.
    pub fn iter(&self) -> impl Iterator<Item = &WorkingSetEntry> {
        self.entries.iter()
    }

    /// Number of open projects.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the working set is empty.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// SC-002 assertion helper: do two projects in THIS working set share one
    /// `IndexBase` allocation (`Arc::ptr_eq`)? `false` if either id is absent.
    /// The registry layer relies on this to verify base interning.
    pub fn shares_base_with(&self, project_a: &str, project_b: &str) -> bool {
        match (self.get(project_a), self.get(project_b)) {
            (Some(a), Some(b)) => Arc::ptr_eq(&a.base, &b.base),
            _ => false,
        }
    }

    pub fn search_symbols(
        &self,
        targets: &Targets,
        query: &str,
        kind_filter: Option<&str>,
        options: &SymbolSearchOptions,
    ) -> Vec<ProjectHit<ViewSymbolHit>> {
        let mut out = Vec::new();
        for entry in self
            .entries
            .iter()
            .filter(|e| targets.selects(&e.project_id))
        {
            let view = IndexView::base_only(&entry.base.index);
            for hit in view.search_symbols(query, kind_filter, options) {
                out.push(ProjectHit {
                    project_id: entry.project_id.clone(),
                    hit,
                });
            }
        }
        out
    }

    pub fn search_text(
        &self,
        targets: &Targets,
        query: Option<&str>,
        terms: Option<&[String]>,
        regex: bool,
        options: &TextSearchOptions,
    ) -> Result<Vec<ProjectHit<TextSearchResult>>, TextSearchError> {
        let mut out = Vec::new();
        for entry in self
            .entries
            .iter()
            .filter(|e| targets.selects(&e.project_id))
        {
            let view = IndexView::base_only(&entry.base.index);
            let result = view.search_text(query, terms, regex, options)?;
            out.push(ProjectHit {
                project_id: entry.project_id.clone(),
                hit: result,
            });
        }
        Ok(out)
    }

    /// Cross-project file search (outstanding-work Task 4): per targeted
    /// entry, run the EXISTING per-project ranked file search
    /// ([`LiveIndex::capture_search_files_view_with_noise`]) on the entry's
    /// base index and tag each ranked hit by project. Plain fuzzy-query mode
    /// only — resolve/coupling modes stay single-project. Each project's hits
    /// arrive internally rank-ordered and `per_project_limit`-bounded; the
    /// caller applies the ONE global cross-project cap after merging.
    pub fn search_files(
        &self,
        targets: &Targets,
        query: &str,
        per_project_limit: usize,
        include_vendor: bool,
        include_personal_tooling: bool,
        path_scope: &PathScope,
    ) -> Vec<ProjectHit<SearchFilesHit>> {
        let mut out = Vec::new();
        for entry in self
            .entries
            .iter()
            .filter(|e| targets.selects(&e.project_id))
        {
            let view = entry.base.index.capture_search_files_view_with_noise(
                query,
                per_project_limit,
                None,
                None,
                include_vendor,
                include_personal_tooling,
                path_scope,
            );
            if let SearchFilesView::Found { hits, .. } = view {
                for hit in hits {
                    out.push(ProjectHit {
                        project_id: entry.project_id.clone(),
                        hit,
                    });
                }
            }
        }
        out
    }

    pub fn find_references(
        &self,
        targets: &Targets,
        name: &str,
        kind_filter: Option<ReferenceKind>,
        include_filtered: bool,
    ) -> Vec<ProjectHit<(String, ReferenceRecord)>> {
        let mut out = Vec::new();
        for entry in self
            .entries
            .iter()
            .filter(|e| targets.selects(&e.project_id))
        {
            let view = IndexView::base_only(&entry.base.index);
            for (path, reference) in view.find_references(name, kind_filter, include_filtered) {
                out.push(ProjectHit {
                    project_id: entry.project_id.clone(),
                    hit: (path, reference.clone()),
                });
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{FileClassification, LanguageId};
    use crate::live_index::store::{IndexedFile, LiveIndex, ParseStatus};
    use std::collections::HashMap;
    use std::time::Instant;

    /// Build a minimal synthetic `IndexedFile` for spike tests. All fields are
    /// `pub`; content is the load-bearing bit we assert resolution on.
    fn make_file(path: &str, content: &str) -> IndexedFile {
        IndexedFile {
            relative_path: path.to_string(),
            language: LanguageId::Rust,
            classification: FileClassification::for_code_path(path),
            content: content.as_bytes().to_vec(),
            symbols: Vec::new(),
            parse_status: ParseStatus::Parsed,
            parse_diagnostic: None,
            byte_len: content.len() as u64,
            content_hash: format!("h:{}", content.len()),
            references: Vec::new(),
            alias_map: HashMap::new(),
            mtime_secs: 0,
            secrets: None,
        }
    }

    /// Build a synthetic base `LiveIndex` of `n` files: `f{0}.rs .. f{n-1}.rs`.
    /// Uses sibling (`super`) access to `empty_live_index()` + the `files` map —
    /// engine-internal, no server/network deps (compiles under `embed`).
    fn synthetic_index(n: usize) -> LiveIndex {
        let mut idx = LiveIndex::empty_live_index();
        idx.is_empty = false;
        idx.loaded_at = Instant::now();
        let mut files: HashMap<String, Arc<IndexedFile>> = HashMap::with_capacity(n);
        for i in 0..n {
            let path = format!("f{i}.rs");
            let file = make_file(&path, &format!("fn f{i}() {{}}"));
            files.insert(path, Arc::new(file));
        }
        idx.files = files;
        idx
    }

    fn base_key(commit: &str) -> BaseKey {
        BaseKey::new("/repo/root", CommitId::Sha(commit.to_string()))
    }

    // ── Proof 1 — SC-002 shared base, no second files-map clone ──────────────
    #[test]
    fn proof1_shared_base_no_clone() {
        let live = synthetic_index(100);
        // Snapshot the strong_count of an inner file Arc BEFORE wrapping.
        let probe = Arc::clone(live.files.get("f0.rs").expect("f0"));
        let inner_count_baseline = Arc::strong_count(&probe);

        let base = Arc::new(IndexBase::new(base_key("c0"), Arc::new(live), 1));

        let base_2 = Arc::clone(&base);

        // SC-002: the two bases are the SAME allocation.
        assert!(
            Arc::ptr_eq(&base, &base_2),
            "consumers must share one IndexBase allocation"
        );
        // The shared LiveIndex is also the same allocation.
        assert!(Arc::ptr_eq(&base.index, &base_2.index));

        // Building views for both consumers must NOT clone the base files map.
        let _view_1 = IndexView::base_only(&base.index);
        let _view_2 = IndexView::base_only(&base_2.index);

        // The inner per-file Arc strong_count must NOT have doubled by adding a
        // second consumer: no second `files` map was cloned (only `&LiveIndex`
        // borrows). The only extra ref to `probe` is `probe` itself.
        let inner_count_after = Arc::strong_count(&probe);
        assert_eq!(
            inner_count_after, inner_count_baseline,
            "adding consumer #2 must not clone the base files map \
             (inner file Arc strong_count must not increase): {inner_count_baseline} -> {inner_count_after}"
        );
    }

    // ── Proof 3 — no forced reload (ArcSwap immutability) ────────────────────
    #[test]
    fn proof3_no_forced_reload() {
        let live = synthetic_index(3);
        let base_v1 = Arc::new(IndexBase::new(base_key("c0"), Arc::new(live), 1));

        // Consumer B holds a view over the v1 snapshot.
        let view_b = IndexView::base_only(&base_v1.index);
        assert_eq!(view_b.get_file("f0.rs").unwrap().content, b"fn f0() {}");

        // Consumer A reindexes -> a NEW IndexBase (new generation) with mutated
        // content. The old Arc<LiveIndex> is immutable and untouched.
        let mut live_v2 = synthetic_index(3);
        // Sibling access: mutate the v2 file map to simulate A's reindex.
        live_v2.files.insert(
            "f0.rs".to_string(),
            Arc::new(make_file("f0.rs", "REINDEXED")),
        );
        let _base_v2 = Arc::new(IndexBase::new(base_key("c1"), Arc::new(live_v2), 2));

        // B's existing view over the PRIOR snapshot still reads the old content:
        // ArcSwap immutability — no forced reload, no interruption.
        assert_eq!(
            view_b.get_file("f0.rs").unwrap().content,
            b"fn f0() {}",
            "B's view over the prior snapshot must be unaffected by A's reindex"
        );
    }

    use crate::domain::{SymbolKind, SymbolRecord};

    /// Build a synthetic indexed file carrying ONE symbol named `symbol_name`
    /// (so symbol search has something to match) and the given content.
    fn make_file_with_symbol(path: &str, symbol_name: &str, content: &str) -> IndexedFile {
        let mut file = make_file(path, content);
        file.symbols = vec![SymbolRecord {
            name: symbol_name.to_string(),
            kind: SymbolKind::Function,
            depth: 0,
            sort_order: 0,
            byte_range: (0, content.len() as u32),
            line_range: (0, 0),
            doc_byte_range: None,
            item_byte_range: None,
        }];
        file
    }

    /// Build a base `IndexBase` whose single file `f.rs` defines a function
    /// `symbol_name` and contains `content` (used for cross-project search).
    fn base_with_symbol(
        root: &str,
        commit: &str,
        symbol_name: &str,
        content: &str,
    ) -> Arc<IndexBase> {
        let mut idx = LiveIndex::empty_live_index();
        idx.is_empty = false;
        idx.loaded_at = Instant::now();
        let mut files: HashMap<String, Arc<IndexedFile>> = HashMap::new();
        files.insert(
            "f.rs".to_string(),
            Arc::new(make_file_with_symbol("f.rs", symbol_name, content)),
        );
        idx.trigram_index = crate::live_index::trigram::TrigramIndex::build_from_files(&files);
        idx.files = files;
        idx.rebuild_reverse_index();
        Arc::new(IndexBase::new(
            BaseKey::new(root, CommitId::Sha(commit.to_string())),
            Arc::new(idx),
            1,
        ))
    }

    #[test]
    fn working_set_add_remove_get() {
        let mut ws = WorkingSet::new();
        assert!(ws.is_empty());

        let base_a = base_with_symbol("/a", "c0", "alpha_fn", "fn alpha_fn() {}");
        let base_b = base_with_symbol("/b", "c0", "beta_fn", "fn beta_fn() {}");
        ws.add("A", Arc::clone(&base_a));
        ws.add("B", Arc::clone(&base_b));

        assert_eq!(ws.len(), 2);
        assert!(ws.get("A").is_some());
        assert!(ws.get("B").is_some());
        assert!(ws.get("missing").is_none());

        // Remove returns the entry; get then misses.
        let removed = ws.remove("A").expect("A present");
        assert_eq!(removed.project_id, "A");
        assert_eq!(
            std::mem::size_of_val(&removed),
            std::mem::size_of::<String>() + std::mem::size_of::<Arc<IndexBase>>(),
            "a working-set entry should store only its project ID and shared base handle"
        );
        assert!(ws.get("A").is_none());
        assert_eq!(ws.len(), 1);

        // Removing an absent id is a clean None.
        assert!(ws.remove("A").is_none());

        // iter yields the surviving entry.
        let ids: Vec<&str> = ws.iter().map(|e| e.project_id.as_str()).collect();
        assert_eq!(ids, vec!["B"]);
    }

    // ── SC-001: cross-project search returns source-attributed hits ───────────
    #[test]
    fn cross_project_search_is_source_attributed() {
        let mut ws = WorkingSet::new();
        // Three projects, each defining a function whose name contains "shared".
        ws.add(
            "A",
            base_with_symbol("/a", "c0", "shared_a", "fn shared_a() {}"),
        );
        ws.add(
            "B",
            base_with_symbol("/b", "c0", "shared_b", "fn shared_b() {}"),
        );
        ws.add(
            "C",
            base_with_symbol("/c", "c0", "shared_c", "fn shared_c() {}"),
        );

        let hits = ws.search_symbols(
            &Targets::All,
            "shared",
            None,
            &SymbolSearchOptions::for_current_code_search(usize::MAX),
        );
        assert_eq!(hits.len(), 3, "one hit per project");

        // Every hit is attributed to its source project, and the project's own
        // symbol is the one returned (no cross-leak).
        let mut by_project: HashMap<&str, &str> = HashMap::new();
        for h in &hits {
            by_project.insert(h.project_id.as_str(), h.hit.name.as_str());
        }
        assert_eq!(by_project.get("A"), Some(&"shared_a"));
        assert_eq!(by_project.get("B"), Some(&"shared_b"));
        assert_eq!(by_project.get("C"), Some(&"shared_c"));
    }

    // ── subset / single targeting ─────────────────────────────────────────────
    #[test]
    fn cross_project_search_respects_targets() {
        let mut ws = WorkingSet::new();
        ws.add(
            "A",
            base_with_symbol("/a", "c0", "shared_a", "fn shared_a() {}"),
        );
        ws.add(
            "B",
            base_with_symbol("/b", "c0", "shared_b", "fn shared_b() {}"),
        );
        ws.add(
            "C",
            base_with_symbol("/c", "c0", "shared_c", "fn shared_c() {}"),
        );

        // Single.
        let one = ws.search_symbols(
            &Targets::One("B".to_string()),
            "shared",
            None,
            &SymbolSearchOptions::for_current_code_search(usize::MAX),
        );
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].project_id, "B");
        assert_eq!(one[0].hit.name, "shared_b");

        // Subset.
        let subset = ws.search_symbols(
            &Targets::Subset(vec!["A".to_string(), "C".to_string()]),
            "shared",
            None,
            &SymbolSearchOptions::for_current_code_search(usize::MAX),
        );
        let projects: std::collections::BTreeSet<&str> =
            subset.iter().map(|h| h.project_id.as_str()).collect();
        assert_eq!(
            projects,
            ["A", "C"]
                .into_iter()
                .collect::<std::collections::BTreeSet<_>>()
        );

        // A target naming a project not in the set yields no hits (the caller
        // layer turns "project not open" into an explicit error; the primitive
        // simply does not match it).
        let none = ws.search_symbols(
            &Targets::One("Z".to_string()),
            "shared",
            None,
            &SymbolSearchOptions::for_current_code_search(usize::MAX),
        );
        assert!(none.is_empty());
    }

    // ── SC-002: two entries on the same base share ONE Arc (ptr_eq) ───────────
    #[test]
    fn working_set_shares_base_arc() {
        let mut ws = WorkingSet::new();
        // Caller shares the SAME Arc<IndexBase> for two projects (e.g. two
        // logical views of one canonical_root+commit).
        let shared = base_with_symbol("/repo", "c0", "f", "fn f() {}");
        ws.add("view1", Arc::clone(&shared));
        ws.add("view2", Arc::clone(&shared));

        let a = ws.get("view1").unwrap();
        let b = ws.get("view2").unwrap();
        assert!(
            Arc::ptr_eq(&a.base, &b.base),
            "two entries on the same shared Arc<IndexBase> must be one allocation (SC-002)"
        );
        assert!(Arc::ptr_eq(&a.base.index, &b.base.index));
        // The helper agrees.
        assert!(ws.shares_base_with("view1", "view2"));

        // A distinct base for a different project does NOT share.
        ws.add("other", base_with_symbol("/other", "c0", "g", "fn g() {}"));
        assert!(!ws.shares_base_with("view1", "other"));
    }

    // ── cross-project text query is source-attributed ────────────────────────
    #[test]
    fn cross_project_text_search_attribution() {
        let mut ws = WorkingSet::new();
        ws.add("A", base_with_symbol("/a", "c0", "f", "let NEEDLE = 1;"));
        ws.add("B", base_with_symbol("/b", "c0", "g", "let other = 2;"));
        ws.add("C", base_with_symbol("/c", "c0", "h", "let NEEDLE = 3;"));

        let results = ws
            .search_text(
                &Targets::All,
                Some("NEEDLE"),
                None,
                false,
                &TextSearchOptions::for_current_code_search(),
            )
            .expect("cross-project text search");
        // Only projects whose content has NEEDLE produce non-empty results, but
        // every targeted project yields a (possibly empty) attributed result.
        let with_matches: Vec<&str> = results
            .iter()
            .filter(|r| r.hit.total_matches > 0)
            .map(|r| r.project_id.as_str())
            .collect();
        assert_eq!(with_matches, vec!["A", "C"]);
    }

    fn base_with_files(
        root: &str,
        commit: &str,
        files: &[(&str, LanguageId, &str)],
    ) -> Arc<IndexBase> {
        let mut idx = LiveIndex::empty_live_index();
        idx.is_empty = false;
        idx.loaded_at = Instant::now();
        let mut map: HashMap<String, Arc<IndexedFile>> = HashMap::new();
        for (path, lang, sym) in files {
            let mut file = make_file_with_symbol(path, sym, &format!("fn {sym}() {{}}"));
            file.language = *lang;
            map.insert((*path).to_string(), Arc::new(file));
        }
        idx.trigram_index = crate::live_index::trigram::TrigramIndex::build_from_files(&map);
        idx.files = map;
        idx.rebuild_reverse_index();
        Arc::new(IndexBase::new(
            BaseKey::new(root, CommitId::Sha(commit.to_string())),
            Arc::new(idx),
            1,
        ))
    }

    // ── B1: cross-project search HONORS caller scoping + limit (D11 + D14) ─────
    // These options were previously LOUDLY REFUSED at the daemon guard; now they
    // are threaded through the engine's option-honoring search.
    #[test]
    fn cross_project_search_honors_scoping_options() {
        use crate::live_index::search::PathScope;

        let mut ws = WorkingSet::new();
        // One project; three files all defining `widget`: two Rust (src/, other/)
        // and one Python under src/.
        ws.add(
            "A",
            base_with_files(
                "/a",
                "c0",
                &[
                    ("src/keep.rs", LanguageId::Rust, "widget"),
                    ("other/skip.rs", LanguageId::Rust, "widget"),
                    ("src/also.py", LanguageId::Python, "widget"),
                ],
            ),
        );

        // path_scope = src/ -> the other/ file is EXCLUDED (D11 path scoping).
        let mut scoped = SymbolSearchOptions::for_current_code_search(usize::MAX);
        scoped.path_scope = PathScope::prefix("src");
        let hits = ws.search_symbols(&Targets::All, "widget", None, &scoped);
        let paths: std::collections::BTreeSet<&str> =
            hits.iter().map(|h| h.hit.path.as_str()).collect();
        assert!(
            paths.contains("src/keep.rs") && paths.contains("src/also.py"),
            "src/-scoped search must include the src/ hits: {paths:?}"
        );
        assert!(
            !paths.contains("other/skip.rs"),
            "src/-scoped search must EXCLUDE other/ hits (path scoping honored): {paths:?}"
        );

        // language = Rust -> the Python file is EXCLUDED (D11 language scoping).
        let mut rust_only = SymbolSearchOptions::for_current_code_search(usize::MAX);
        rust_only.language_filter = Some(LanguageId::Rust);
        let rust_hits = ws.search_symbols(&Targets::All, "widget", None, &rust_only);
        let rust_paths: std::collections::BTreeSet<&str> =
            rust_hits.iter().map(|h| h.hit.path.as_str()).collect();
        assert!(
            rust_paths.contains("src/keep.rs") && rust_paths.contains("other/skip.rs"),
            "Rust-filtered search keeps the Rust files: {rust_paths:?}"
        );
        assert!(
            !rust_paths.contains("src/also.py"),
            "Rust-filtered search must EXCLUDE the Python file (language scoping honored): {rust_paths:?}"
        );

        // result_limit = 1 -> the per-project hits are bounded + tier-ranked, not
        // an unbounded usize::MAX dump (D14).
        let bounded = SymbolSearchOptions::for_current_code_search(1);
        let bounded_hits = ws.search_symbols(&Targets::All, "widget", None, &bounded);
        assert_eq!(
            bounded_hits.len(),
            1,
            "result_limit=1 bounds the per-project hits (D14): got {}",
            bounded_hits.len()
        );
    }

    // ── Task 4 leftover — cross-project search_files fan-out ─────────────────
    #[test]
    fn cross_project_search_files_attributes_hits_per_target() {
        let mut index_a = synthetic_index(0);
        index_a.files.insert(
            "widget_alpha.rs".to_string(),
            Arc::new(make_file("widget_alpha.rs", "fn a() {}")),
        );
        let mut index_b = synthetic_index(0);
        index_b.files.insert(
            "widget_beta.rs".to_string(),
            Arc::new(make_file("widget_beta.rs", "fn b() {}")),
        );

        let mut set = WorkingSet::new();
        set.add(
            "proj-a",
            Arc::new(IndexBase::new(base_key("ca"), Arc::new(index_a), 1)),
        );
        set.add(
            "proj-b",
            Arc::new(IndexBase::new(base_key("cb"), Arc::new(index_b), 1)),
        );

        // All targets: hits from BOTH projects, each attributed to its source.
        let all = set.search_files(&Targets::All, "widget", 20, false, false, &PathScope::Any);
        let mut attributed: Vec<(&str, &str)> = all
            .iter()
            .map(|hit| (hit.project_id.as_str(), hit.hit.path.as_str()))
            .collect();
        attributed.sort_unstable();
        assert_eq!(
            attributed,
            vec![("proj-a", "widget_alpha.rs"), ("proj-b", "widget_beta.rs")],
            "fan-out must return each project's ranked hit with attribution"
        );

        // One target: only that project's hits.
        let only_b = set.search_files(
            &Targets::One("proj-b".to_string()),
            "widget",
            20,
            false,
            false,
            &PathScope::Any,
        );
        assert_eq!(only_b.len(), 1);
        assert_eq!(only_b[0].project_id, "proj-b");
        assert_eq!(only_b[0].hit.path, "widget_beta.rs");
    }
}

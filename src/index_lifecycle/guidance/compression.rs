//! Compress-Cache-Retrieve (CCR-lite) for bulk discovery tool output.
//!
//! ponytail: v1 in-memory per session only; disk spill under `.symforge/session-blobs/`
//! is the upgrade path when serve long-lived sessions need restart survival.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::time::Instant;

use crate::live_index::search::{TextLineMatch, TextSearchResult};

const SEARCH_LINES_PER_FILE: usize = 10;
const SEARCH_MAX_FILES: usize = 20;

/// Per-tool output shaping rules (011).
#[derive(Clone, Copy, Debug)]
pub struct ToolOutputProfile {
    pub tool_name: &'static str,
    pub ccr_eligible: bool,
    pub default_max_tokens: u64,
}

pub const TOOL_OUTPUT_PROFILES: &[ToolOutputProfile] = &[
    ToolOutputProfile {
        tool_name: "search_text",
        ccr_eligible: true,
        default_max_tokens: 8_000,
    },
    ToolOutputProfile {
        tool_name: "search_knowledge",
        ccr_eligible: true,
        default_max_tokens: 8_000,
    },
    ToolOutputProfile {
        tool_name: "review_knowledge",
        ccr_eligible: true,
        default_max_tokens: 8_000,
    },
    ToolOutputProfile {
        tool_name: "search_symbols",
        ccr_eligible: true,
        default_max_tokens: 8_000,
    },
    ToolOutputProfile {
        tool_name: "find_references",
        ccr_eligible: true,
        default_max_tokens: 8_000,
    },
    ToolOutputProfile {
        tool_name: "explore",
        ccr_eligible: true,
        default_max_tokens: 12_000,
    },
    ToolOutputProfile {
        tool_name: "get_repo_map",
        ccr_eligible: true,
        default_max_tokens: 16_000,
    },
];

pub fn profile_for_tool(tool_name: &str) -> Option<&'static ToolOutputProfile> {
    TOOL_OUTPUT_PROFILES
        .iter()
        .find(|p| p.tool_name == tool_name)
}

/// Resolve `max_tokens` from agent override or tool profile default.
pub fn resolve_tool_max_tokens(tool_name: &str, agent_max: Option<u64>) -> Option<u64> {
    agent_max.or_else(|| profile_for_tool(tool_name).map(|p| p.default_max_tokens))
}

/// The publication a CCR blob was rendered from (Feature 020 Slice 4, the
/// CCR half of the publication-identity fence; frozen `ccr` category:
/// "CCR handles encode the source publication identity"). The identity is an
/// INPUT to the handle hash, so identical rendered bytes produced under two
/// different publications mint two different handles; the blob keeps the
/// identity so retrieval can label a superseded rendering and refuse a
/// foreign one.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CcrPublicationIdentity {
    pub source_digest: String,
    pub content_generation: u64,
}

/// Stored formatted output for reversible compression.
#[derive(Clone, Debug)]
pub struct CcrBlob {
    pub handle: String,
    pub tool_name: String,
    pub formatted_bytes: String,
    pub created_at: Instant,
    pub secret_policy_version: Option<u32>,
    /// The rendering publication; `None` only for an unbound session, which
    /// has no publication identity to encode.
    pub publication: Option<CcrPublicationIdentity>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CcrRetrieveError {
    SecretPolicyMismatch,
    /// The handle was rendered from a DIFFERENT source than the session's
    /// current binding (frozen: "Evicted or foreign generations return typed
    /// unavailability").
    ForeignPublication,
    /// The handle carries a publication identity but the CURRENT identity is
    /// unavailable (unbound session, mid-bind, mid-retarget). Nothing
    /// observed a foreign source — what was observed is that currency cannot
    /// be verified, and "cannot verify" is not "verified current" (T038
    /// round-2: refuse with the honest cause, never fail open).
    PublicationUnverifiable,
}

/// A redeemed blob: the stored bytes plus the publication that rendered them,
/// so the caller can label a superseded rendering.
#[derive(Clone, Debug)]
pub struct CcrRetrieved {
    pub body: String,
    pub publication: Option<CcrPublicationIdentity>,
}

/// Per-session CCR economics counters (011 US5, heuristic).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Serialize)]
pub struct CcrEconomics {
    pub offloads: u32,
    pub bytes_stored: u64,
    pub retrieves: u32,
    pub bytes_retrieved: u64,
}

/// Combined session compression counters for economics surfaces (011 US5).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Serialize)]
pub struct SessionCompressionHeuristic {
    pub cache_hits: u32,
    pub ccr_offloads: u32,
    pub ccr_bytes_stored: u64,
    pub ccr_bytes_retrieved: u64,
}

impl SessionCompressionHeuristic {
    pub fn from_parts(cache_hits: u32, ccr: CcrEconomics) -> Self {
        Self {
            cache_hits,
            ccr_offloads: ccr.offloads,
            ccr_bytes_stored: ccr.bytes_stored,
            ccr_bytes_retrieved: ccr.bytes_retrieved,
        }
    }
}

/// Per-session CCR blob store.
#[derive(Debug, Default)]
pub struct CcrStore {
    blobs: HashMap<String, CcrBlob>,
    total_bytes: usize,
    max_bytes: usize,
    max_entries: usize,
    economics: CcrEconomics,
}

impl CcrStore {
    pub fn new() -> Self {
        Self::with_limits(32 * 1024 * 1024, 256)
    }

    pub(crate) fn with_limits(max_bytes: usize, max_entries: usize) -> Self {
        Self {
            blobs: HashMap::new(),
            total_bytes: 0,
            max_bytes,
            max_entries,
            economics: CcrEconomics::default(),
        }
    }

    #[cfg(feature = "embed")]
    pub(crate) fn resident_usage(&self) -> (usize, usize) {
        (self.total_bytes, self.blobs.len())
    }

    /// Refuse an oversize offload before evicting useful existing entries.
    #[cfg(feature = "embed")]
    pub(crate) fn try_insert(
        &mut self,
        tool_name: &str,
        formatted: String,
        publication: Option<CcrPublicationIdentity>,
    ) -> Option<String> {
        self.preview_insert(tool_name, &formatted, publication.as_ref())?;
        Some(self.insert(tool_name, formatted, publication))
    }

    /// Predict native offload admission without changing cache contents or metrics.
    #[cfg(feature = "embed")]
    pub(crate) fn preview_insert(
        &self,
        tool_name: &str,
        formatted: &str,
        publication: Option<&CcrPublicationIdentity>,
    ) -> Option<String> {
        if self.max_entries == 0 || self.max_bytes == 0 || formatted.len() > self.max_bytes {
            return None;
        }
        Some(mint_handle(tool_name, formatted, publication))
    }

    pub fn insert(
        &mut self,
        tool_name: &str,
        formatted: String,
        publication: Option<CcrPublicationIdentity>,
    ) -> String {
        let handle = mint_handle(tool_name, &formatted, publication.as_ref());
        let byte_len = formatted.len();
        // Content-addressed handle: re-inserting identical output refreshes the
        // stored blob's age and must not re-count bytes or offloads (recovered
        // finding #8 — the old unconditional add double-counted `total_bytes`
        // and the economics counters on every duplicate).
        if let Some(existing) = self.blobs.get_mut(&handle) {
            existing.created_at = Instant::now();
            return handle;
        }
        while self.total_bytes.saturating_add(byte_len) > self.max_bytes
            || self.blobs.len() >= self.max_entries
        {
            if !self.evict_oldest() {
                break;
            }
        }
        self.total_bytes = self.total_bytes.saturating_add(byte_len);
        self.blobs.insert(
            handle.clone(),
            CcrBlob {
                handle: handle.clone(),
                tool_name: tool_name.to_string(),
                formatted_bytes: formatted,
                created_at: Instant::now(),
                secret_policy_version: matches!(tool_name, "search_knowledge" | "review_knowledge")
                    .then_some(crate::knowledge::SECRET_POLICY_VERSION),
                publication,
            },
        );
        self.economics.offloads = self.economics.offloads.saturating_add(1);
        self.economics.bytes_stored = self.economics.bytes_stored.saturating_add(byte_len as u64);
        handle
    }

    pub fn economics(&self) -> CcrEconomics {
        self.economics
    }

    /// Fetch blob and record retrieve bytes (US5).
    pub fn retrieve(&mut self, handle: &str) -> Option<String> {
        let blob = self.blobs.get(handle)?;
        let bytes = blob.formatted_bytes.len() as u64;
        self.economics.retrieves = self.economics.retrieves.saturating_add(1);
        self.economics.bytes_retrieved = self.economics.bytes_retrieved.saturating_add(bytes);
        Some(blob.formatted_bytes.clone())
    }

    /// Retrieve already-safe formatted output only under the detector policy
    /// that admitted it and only within the source that rendered it. Generic
    /// CCR records carry no policy tag and keep their existing behavior;
    /// knowledge records fail closed on a version mismatch; a blob rendered
    /// from a DIFFERENT source than the current binding fails closed as
    /// foreign (frozen `ccr` category assertion 3).
    pub fn retrieve_checked(
        &mut self,
        handle: &str,
        current_secret_policy_version: u32,
        current_publication: Option<&CcrPublicationIdentity>,
    ) -> Result<Option<CcrRetrieved>, CcrRetrieveError> {
        let Some(blob) =
            self.get_checked(handle, current_secret_policy_version, current_publication)?
        else {
            return Ok(None);
        };
        let publication = blob.publication.clone();
        Ok(self
            .retrieve(handle)
            .map(|body| CcrRetrieved { body, publication }))
    }

    /// Validate a cached record without recording a completed retrieval.
    pub(crate) fn get_checked(
        &self,
        handle: &str,
        current_secret_policy_version: u32,
        current_publication: Option<&CcrPublicationIdentity>,
    ) -> Result<Option<&CcrBlob>, CcrRetrieveError> {
        let Some(blob) = self.blobs.get(handle) else {
            return Ok(None);
        };
        if blob
            .secret_policy_version
            .is_some_and(|stored| stored != current_secret_policy_version)
        {
            return Err(CcrRetrieveError::SecretPolicyMismatch);
        }
        // T038 round-1 repair (variant split in round-2): a blob minted
        // under a KNOWN publication must not fail open when the current
        // identity is unavailable (mid-bind, mid-retarget, or mid-reset).
        // "Cannot verify" is not "verified current" — but it is also not an
        // OBSERVED foreign source, so the two refusals carry distinct typed
        // causes. A blob minted with NO identity (`stored: None`) keeps its
        // prior generic behavior, matching the secret-policy precedent above.
        match (&blob.publication, current_publication) {
            (Some(stored), Some(current)) if stored.source_digest != current.source_digest => {
                return Err(CcrRetrieveError::ForeignPublication);
            }
            (Some(_), None) => {
                return Err(CcrRetrieveError::PublicationUnverifiable);
            }
            _ => {}
        }
        Ok(Some(blob))
    }

    #[cfg(feature = "embed")]
    pub(crate) fn record_page_retrieval(&mut self, bytes: usize) {
        self.economics.retrieves = self.economics.retrieves.saturating_add(1);
        self.economics.bytes_retrieved =
            self.economics.bytes_retrieved.saturating_add(bytes as u64);
    }

    pub fn get(&self, handle: &str) -> Option<&CcrBlob> {
        self.blobs.get(handle)
    }

    fn evict_oldest(&mut self) -> bool {
        let oldest = self
            .blobs
            .iter()
            .min_by_key(|(_, b)| b.created_at)
            .map(|(h, b)| (h.clone(), b.formatted_bytes.len()));
        let Some((handle, len)) = oldest else {
            return false;
        };
        self.blobs.remove(&handle);
        self.total_bytes = self.total_bytes.saturating_sub(len);
        true
    }

    pub(crate) fn remove_blob(&mut self, handle: &str) -> bool {
        let Some(blob) = self.blobs.remove(handle) else {
            return false;
        };
        self.total_bytes = self.total_bytes.saturating_sub(blob.formatted_bytes.len());
        true
    }
}

fn mint_handle(
    tool_name: &str,
    formatted: &str,
    publication: Option<&CcrPublicationIdentity>,
) -> String {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    tool_name.hash(&mut hasher);
    formatted.hash(&mut hasher);
    if let Some(publication) = publication {
        publication.source_digest.hash(&mut hasher);
        publication.content_generation.hash(&mut hasher);
    }
    format!("{:012x}", hasher.finish() & 0xFFFF_FFFF_FFFF)
}

/// If `summary` exceeds budget, store `full` and return summary + CCR footer.
pub fn apply_ccr_overflow(
    store: &mut CcrStore,
    tool_name: &str,
    summary: String,
    full: String,
    max_tokens: u64,
    publication: Option<CcrPublicationIdentity>,
) -> String {
    let max_bytes = (max_tokens as usize).saturating_mul(4);
    if full.len() <= max_bytes {
        return full;
    }
    // ponytail: `summary` carries enforce_token_budget's own budget footer, so on
    // a real truncation it always sits a hair over max_bytes — the old
    // `summary.len() > max_bytes` guard therefore fired every time and suppressed
    // the retrieve handle. Only skip CCR when the summary saved nothing.
    if summary.len() >= full.len() {
        return summary;
    }
    let handle = store.insert(tool_name, full, publication);
    let omitted_note = "full ranked output stored";
    format!(
        "{summary}\n---\nCCR: {omitted_note} · retrieve: symforge_retrieve with hash=\"{handle}\"\n"
    )
}

/// Rewrite an advertised CCR handle for the compact three-tool surface.
/// The stored blob and hash are unchanged; only the caller-visible redemption
/// instruction names the `symforge` facade that the client can actually call.
pub fn rewrite_footer_for_symforge_facade(result: String) -> String {
    result.replace(
        "retrieve: symforge_retrieve with hash=\"",
        "retrieve: symforge with query=\"retrieve CCR hash ",
    )
}

/// Enforce a token budget with CCR overflow — the single decision point for
/// "big response → truncate and offer retrieval".
///
/// Within budget the payload is returned unchanged (no footer, FR-008). Over
/// budget the complete payload is stored and the truncated summary gains a
/// `symforge_retrieve` footer whose hash fetches the full pre-truncation output
/// (SC-005). The CCR decision runs on the COMPLETE payload before the hard cut,
/// so the retrieve hash always resolves to the full result, never a
/// pre-truncated one.
pub fn enforce_token_budget_with_ccr(
    store: &mut CcrStore,
    tool_name: &str,
    result: String,
    max_tokens: Option<u64>,
    publication: Option<CcrPublicationIdentity>,
) -> String {
    let Some(tokens) = max_tokens.filter(|t| *t > 0) else {
        return result;
    };
    if result.len() <= (tokens as usize).saturating_mul(4) {
        return result;
    }
    let summary = super::source::enforce_token_budget(result.clone(), Some(tokens));
    apply_ccr_overflow(store, tool_name, summary, result, tokens, publication)
}

fn line_is_error_severity(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    ["error", "fatal", "panic", "exception", "failed"]
        .iter()
        .any(|term| lower.contains(term))
}

fn score_line_match(line_match: &TextLineMatch, query: &str) -> i32 {
    let query_lower = query.to_ascii_lowercase();
    let mut score = 0;
    if line_is_error_severity(&line_match.line) {
        score += 5;
    }
    if !query_lower.is_empty() && line_match.line.to_ascii_lowercase().contains(&query_lower) {
        score += 3;
    }
    if let Some(sym) = &line_match.enclosing_symbol
        && sym.name.to_ascii_lowercase().contains(&query_lower)
    {
        score += 2;
    }
    score
}

/// Rank and cap search_text matches: preserve error-severity lines (US3).
pub fn compact_text_search_result(
    result: &mut TextSearchResult,
    query: &str,
    explicit_max_per_file: Option<u32>,
    explicit_limit: Option<u32>,
) {
    let lines_per_file = explicit_max_per_file.map_or(SEARCH_LINES_PER_FILE, |cap| {
        (cap as usize).max(SEARCH_LINES_PER_FILE)
    });
    let max_files = explicit_limit.map_or(SEARCH_MAX_FILES, |_| usize::MAX);
    let mut omitted = 0usize;
    let mut file_scores: Vec<(usize, i32)> = result
        .files
        .iter()
        .enumerate()
        .map(|(index, file)| {
            let best = file
                .matches
                .iter()
                .map(|m| score_line_match(m, query))
                .max()
                .unwrap_or(0);
            (index, best)
        })
        .collect();
    file_scores.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let keep_file_indices: std::collections::HashSet<usize> = file_scores
        .iter()
        .take(max_files)
        .map(|(index, _)| *index)
        .collect();

    let mut kept_files = Vec::new();
    for (index, mut file) in result.files.drain(..).enumerate() {
        if !keep_file_indices.contains(&index) {
            omitted = omitted.saturating_add(file.matches.len());
            continue;
        }
        omitted =
            omitted.saturating_add(cap_file_matches(&mut file.matches, query, lines_per_file));
        if !file.matches.is_empty() {
            kept_files.push(file);
        } else {
            omitted = omitted.saturating_add(1);
        }
    }
    result.files = kept_files;
    result.overflow_count = result.overflow_count.saturating_add(omitted);
}

fn cap_file_matches(matches: &mut Vec<TextLineMatch>, query: &str, lines_per_file: usize) -> usize {
    if matches.is_empty() {
        return 0;
    }
    let before = matches.len();
    let mut ranked: Vec<(usize, i32, bool)> = matches
        .iter()
        .enumerate()
        .map(|(index, m)| {
            (
                index,
                score_line_match(m, query),
                line_is_error_severity(&m.line),
            )
        })
        .collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let mut keep = vec![false; matches.len()];
    for (index, _, is_error) in &ranked {
        if *is_error {
            keep[*index] = true;
        }
    }
    let mut non_error_kept = 0usize;
    for (index, _, is_error) in ranked {
        if is_error {
            continue;
        }
        if non_error_kept >= lines_per_file {
            break;
        }
        if !keep[index] {
            keep[index] = true;
            non_error_kept += 1;
        }
    }

    let capped: Vec<_> = matches
        .drain(..)
        .enumerate()
        .filter_map(|(index, m)| keep[index].then_some(m))
        .collect();
    let after = capped.len();
    *matches = capped;
    before.saturating_sub(after)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Recovered finding #8: a duplicate insert of identical content (same
    /// content-addressed handle) must not double-count `total_bytes` or the
    /// economics counters — it replaces/refreshes the same stored blob.
    #[test]
    fn ccr_insert_duplicate_does_not_double_count() {
        let mut store = CcrStore::new();
        let h1 = store.insert("search_text", "payload".to_string(), None);
        let before = store.economics();
        let total_before = store.total_bytes;
        let h2 = store.insert("search_text", "payload".to_string(), None);
        assert_eq!(h1, h2, "identical content mints the same handle");
        let after = store.economics();
        assert_eq!(
            after.bytes_stored, before.bytes_stored,
            "duplicate insert must not re-count stored bytes"
        );
        assert_eq!(
            after.offloads, before.offloads,
            "duplicate insert must not re-count offloads"
        );
        assert_eq!(
            store.total_bytes, total_before,
            "duplicate insert must not inflate total_bytes"
        );
    }

    #[test]
    fn ccr_round_trip() {
        let mut store = CcrStore::new();
        let full = "line\n".repeat(5000);
        let summary = "top hits".to_string();
        let out = apply_ccr_overflow(&mut store, "search_text", summary, full.clone(), 100, None);
        assert!(out.contains("symforge_retrieve"));
        let handle = out
            .split("hash=\"")
            .nth(1)
            .and_then(|s| s.split('"').next())
            .expect("handle");
        let blob = store.get(handle).expect("blob");
        assert_eq!(blob.formatted_bytes, full);
        let econ = store.economics();
        assert_eq!(econ.offloads, 1);
        assert!(econ.bytes_stored > 0);
        let retrieved = store.retrieve(handle).expect("retrieve");
        assert_eq!(retrieved, full);
        assert_eq!(store.economics().retrieves, 1);
        assert_eq!(store.economics().bytes_retrieved, econ.bytes_stored);
    }

    // T020 (SC-005): a builder response that truncates under a tight budget must
    // emit a `symforge_retrieve` footer whose hash resolves to the full payload.
    // Reproduces the production path: `enforce_token_budget` appends its own
    // budget footer, so the intermediate summary sits a hair over max_bytes —
    // which used to trip apply_ccr_overflow's guard and suppress the handle.
    #[test]
    fn ccr_footer_emitted_when_builder_truncates() {
        let mut store = CcrStore::new();
        let full = "outline symbol line of repo map text\n".repeat(2000);
        let out = enforce_token_budget_with_ccr(
            &mut store,
            "get_repo_map",
            full.clone(),
            Some(300),
            None,
        );
        assert!(
            out.contains("symforge_retrieve"),
            "truncated output must offer a retrieve handle; tail: {}",
            &out[out.len().saturating_sub(160)..]
        );
        let handle = out
            .split("hash=\"")
            .nth(1)
            .and_then(|s| s.split('"').next())
            .expect("retrieve hash present");
        assert_eq!(
            store.get(handle).expect("blob stored").formatted_bytes,
            full,
            "retrieve hash must resolve to the full pre-truncation payload"
        );
    }

    // T021 (FR-008): a within-budget response gains no footer and stores nothing.
    #[test]
    fn ccr_no_footer_within_budget() {
        let mut store = CcrStore::new();
        let small = "fits\n".repeat(10);
        let out = enforce_token_budget_with_ccr(
            &mut store,
            "get_repo_map",
            small.clone(),
            Some(1000),
            None,
        );
        assert_eq!(
            out, small,
            "within-budget output must be returned unchanged"
        );
        assert!(
            !out.contains("symforge_retrieve"),
            "no retrieve footer within budget"
        );
        assert_eq!(
            store.economics().offloads,
            0,
            "no blob stored for a within-budget response"
        );
    }

    #[test]
    fn knowledge_ccr_is_policy_tagged_and_mismatch_fails_closed() {
        let mut store = CcrStore::new();
        let handle = store.insert(
            "search_knowledge",
            "safe formatted evidence".to_string(),
            None,
        );
        assert_eq!(
            store
                .get(&handle)
                .expect("knowledge CCR blob")
                .secret_policy_version,
            Some(crate::knowledge::SECRET_POLICY_VERSION)
        );
        assert!(matches!(
            store.retrieve_checked(
                &handle,
                crate::knowledge::SECRET_POLICY_VERSION.saturating_add(1),
                None,
            ),
            Err(CcrRetrieveError::SecretPolicyMismatch)
        ));
        assert_eq!(
            store
                .retrieve_checked(&handle, crate::knowledge::SECRET_POLICY_VERSION, None)
                .expect("matching policy")
                .expect("knowledge body")
                .body,
            "safe formatted evidence"
        );
    }

    #[test]
    fn identical_bytes_under_two_publications_mint_two_handles_and_foreign_source_refuses() {
        let mut store = CcrStore::new();
        let publication_a = CcrPublicationIdentity {
            source_digest: "source-a".to_string(),
            content_generation: 1,
        };
        let publication_a2 = CcrPublicationIdentity {
            source_digest: "source-a".to_string(),
            content_generation: 2,
        };
        let publication_b = CcrPublicationIdentity {
            source_digest: "source-b".to_string(),
            content_generation: 1,
        };

        let h1 = store.insert(
            "search_text",
            "same bytes".to_string(),
            Some(publication_a.clone()),
        );
        let h2 = store.insert(
            "search_text",
            "same bytes".to_string(),
            Some(publication_a2.clone()),
        );
        assert_ne!(h1, h2, "the handle must encode the publication identity");

        // Same source, superseded generation: served with its own identity so
        // the caller can label the replay.
        let replay = store
            .retrieve_checked(
                &h1,
                crate::knowledge::SECRET_POLICY_VERSION,
                Some(&publication_a2),
            )
            .expect("same source")
            .expect("stored blob");
        assert_eq!(replay.body, "same bytes");
        assert_eq!(replay.publication, Some(publication_a));

        // Foreign source: typed refusal, never the bytes.
        assert!(matches!(
            store.retrieve_checked(
                &h1,
                crate::knowledge::SECRET_POLICY_VERSION,
                Some(&publication_b)
            ),
            Err(CcrRetrieveError::ForeignPublication)
        ));

        // T038 round-2 pin: an identity-bearing blob must not fail OPEN when
        // the CURRENT identity is unavailable (unbound/mid-retarget) — and
        // the refusal names unverifiability, not an unobserved foreign
        // source.
        assert!(matches!(
            store.retrieve_checked(&h1, crate::knowledge::SECRET_POLICY_VERSION, None),
            Err(CcrRetrieveError::PublicationUnverifiable)
        ));

        // Control: an identity-FREE blob keeps its generic behavior under an
        // unavailable current identity.
        let generic = store.insert("search_text", "generic bytes".to_string(), None);
        assert!(matches!(
            store.retrieve_checked(&generic, crate::knowledge::SECRET_POLICY_VERSION, None),
            Ok(Some(_))
        ));
    }

    #[test]
    fn compact_text_search_preserves_error_lines() {
        use crate::live_index::search::TextFileMatches;

        let mut result = TextSearchResult {
            label: "test".to_string(),
            total_matches: 52,
            files: vec![TextFileMatches {
                path: "src/log.rs".to_string(),
                matches: (0..50)
                    .map(|i| TextLineMatch {
                        line_number: i + 1,
                        matched_mask_key: false,
                        line: format!("info line {i}"),
                        enclosing_symbol: None,
                    })
                    .chain([
                        TextLineMatch {
                            line_number: 51,
                            matched_mask_key: false,
                            line: "ERROR: disk full".to_string(),
                            enclosing_symbol: None,
                        },
                        TextLineMatch {
                            line_number: 52,
                            matched_mask_key: false,
                            line: "ERROR: retry failed".to_string(),
                            enclosing_symbol: None,
                        },
                    ])
                    .collect(),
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
        };
        compact_text_search_result(&mut result, "disk", None, None);
        let lines: Vec<_> = result.files[0]
            .matches
            .iter()
            .map(|m| m.line.as_str())
            .collect();
        assert!(lines.iter().any(|l| l.contains("ERROR: disk")));
        assert!(lines.iter().any(|l| l.contains("ERROR: retry")));
        assert!(result.overflow_count > 0);
    }
}

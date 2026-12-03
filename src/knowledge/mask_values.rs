use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use aho_corasick::{AhoCorasick, MatchKind};

use super::mask_gate::{is_hunted_literal, value_looks_random};
use super::mask_report::names_credential;
use super::masking::{MaskSpan, is_quote};
use super::secret_dismissals::{self, DismissalRecord};
use super::{INDETERMINATE_RULE_ID, URI_CREDENTIALS_RULE_ID};

const MIN_SHARED_VALUE_BYTES: usize = 4;
pub(crate) const SAME_VALUE_PREFIX: &str = "same value as ";

#[derive(Clone, Debug)]
struct KnownValue {
    value: Box<[u8]>,
    rule_id: String,
    key_name: Option<String>,
    shape: String,
    whole_word: bool,
}

pub(crate) struct KnownValues {
    values: Vec<KnownValue>,
    matcher: AhoCorasick,
}

impl KnownValues {
    pub(crate) fn is_match(&self, bytes: &[u8]) -> bool {
        self.matcher.is_match(bytes)
    }
}

fn shareable(bytes: &[u8], mask: &MaskSpan) -> Option<(Range<usize>, bool)> {
    if mask.rule_id == INDETERMINATE_RULE_ID
        || (mask.plain_setting && mask.rule_id != URI_CREDENTIALS_RULE_ID)
    {
        return None;
    }
    let mut range = mask.start.min(bytes.len())..mask.end.min(bytes.len());
    super::masking::trim_range(bytes, &mut range);
    let raw = &bytes[range.clone()];
    let lead = raw.iter().take_while(|byte| is_quote(**byte)).count();
    let trail = raw[lead..]
        .iter()
        .rev()
        .take_while(|byte| is_quote(**byte))
        .count();
    let range = range.start + lead..range.end - trail;
    if range.len() < MIN_SHARED_VALUE_BYTES {
        return None;
    }
    let value = &bytes[range.clone()];
    let key = mask.key_name.as_deref();
    let structural =
        !mask.rule_id.starts_with("path.") || mask.rule_id == "path.private-key-material";
    if value_looks_random(value, key, true) {
        return Some((range, false));
    }
    (structural || (names_credential(key) && is_hunted_literal(value, key)))
        .then_some((range, true))
}

fn known_value(path: &str, bytes: &[u8], mask: &MaskSpan) -> Option<KnownValue> {
    let (range, whole_word) = shareable(bytes, mask)?;
    let shape = if mask.shape.starts_with(SAME_VALUE_PREFIX) {
        mask.shape.clone()
    } else {
        format!("{SAME_VALUE_PREFIX}{path}:{}, {}", mask.line, mask.shape)
    };
    Some(KnownValue {
        value: bytes[range].into(),
        rule_id: mask.rule_id.clone(),
        key_name: mask.key_name.clone(),
        shape,
        whole_word,
    })
}

fn matcher(values: &[KnownValue]) -> Option<AhoCorasick> {
    AhoCorasick::builder()
        .match_kind(MatchKind::LeftmostLongest)
        .build(values.iter().map(|value| &value.value))
        .map_err(|error| {
            tracing::warn!(%error, "masked-value matcher could not be built; repeats stay as before");
        })
        .ok()
}

fn line_of(bytes: &[u8], at: usize) -> u32 {
    let breaks = bytes[..at].iter().filter(|byte| **byte == b'\n').count();
    u32::try_from(breaks).unwrap_or(u32::MAX).saturating_add(1)
}

fn inside_word(bytes: &[u8], range: &Range<usize>) -> bool {
    let word = |byte: &u8| byte.is_ascii_alphanumeric() || *byte == b'_';
    range
        .start
        .checked_sub(1)
        .and_then(|at| bytes.get(at))
        .is_some_and(word)
        || bytes.get(range.end).is_some_and(word)
}

fn occurrences(
    relative_path: &str,
    bytes: &[u8],
    masks: &[MaskSpan],
    values: &[KnownValue],
    matcher: &AhoCorasick,
    records: &[DismissalRecord],
    out: &mut Vec<MaskSpan>,
) {
    for found in matcher.find_iter(bytes) {
        let (start, end) = (found.start(), found.end());
        if masks
            .iter()
            .chain(out.iter())
            .any(|mask| mask.start <= start && end <= mask.end)
        {
            continue;
        }
        let known = &values[found.pattern().as_usize()];
        if known.whole_word && inside_word(bytes, &(start..end)) {
            continue;
        }
        let line = line_of(bytes, start);
        let dismissed = secret_dismissals::rule_is_dismissable(&known.rule_id)
            && secret_dismissals::line_bytes_at(bytes, line).is_some_and(|text| {
                secret_dismissals::is_dismissed(
                    records,
                    relative_path,
                    &known.rule_id,
                    &secret_dismissals::line_content_digest(text),
                )
            });
        if dismissed {
            continue;
        }
        out.push(MaskSpan {
            start,
            end,
            rule_id: known.rule_id.clone(),
            line,
            key_name: known.key_name.clone(),
            shape: known.shape.clone(),
            finding_id: None,
            plain_setting: false,
        });
    }
}

pub(crate) fn shared_value_masks(
    relative_path: &str,
    bytes: &[u8],
    masks: &[MaskSpan],
    known: Option<&KnownValues>,
    records: &[DismissalRecord],
) -> Vec<MaskSpan> {
    let mut out = Vec::new();
    let own: Vec<KnownValue> = masks
        .iter()
        .filter_map(|mask| known_value(relative_path, bytes, mask))
        .collect();
    if let Some(own_matcher) = (!own.is_empty()).then(|| matcher(&own)).flatten() {
        occurrences(
            relative_path,
            bytes,
            masks,
            &own,
            &own_matcher,
            records,
            &mut out,
        );
    }
    if let Some(known) = known {
        occurrences(
            relative_path,
            bytes,
            masks,
            &known.values,
            &known.matcher,
            records,
            &mut out,
        );
    }
    out
}

fn merged<'a>(
    base: Option<&KnownValues>,
    files: impl IntoIterator<Item = (&'a str, &'a [u8], &'a [MaskSpan])>,
) -> (Vec<KnownValue>, Vec<Box<[u8]>>) {
    let mut found: Vec<(bool, &str, u32, KnownValue)> = files
        .into_iter()
        .flat_map(|(path, bytes, masks)| {
            masks.iter().filter_map(move |mask| {
                known_value(path, bytes, mask).map(|value| {
                    (
                        mask.shape.starts_with(SAME_VALUE_PREFIX),
                        path,
                        mask.line,
                        value,
                    )
                })
            })
        })
        .collect();
    found.sort_by(|left, right| (left.0, left.1, left.2).cmp(&(right.0, right.1, right.2)));
    let mut values = base.map(|known| known.values.clone()).unwrap_or_default();
    let mut seen: HashSet<Box<[u8]>> = values.iter().map(|known| known.value.clone()).collect();
    let mut fresh = Vec::new();
    for (_, _, _, value) in found {
        if seen.insert(value.value.clone()) {
            fresh.push(value.value.clone());
            values.push(value);
        }
    }
    (values, fresh)
}

pub(crate) fn collect_known_values<'a>(
    base: Option<&KnownValues>,
    files: impl IntoIterator<Item = (&'a str, &'a [u8], &'a [MaskSpan])>,
) -> Option<KnownValues> {
    let (values, _) = merged(base, files);
    if values.is_empty() {
        return None;
    }
    let matcher = matcher(&values)?;
    Some(KnownValues { values, matcher })
}

fn registry() -> &'static Mutex<HashMap<PathBuf, Arc<KnownValues>>> {
    static KNOWN: OnceLock<Mutex<HashMap<PathBuf, Arc<KnownValues>>>> = OnceLock::new();
    KNOWN.get_or_init(Default::default)
}

fn registry_key(root: &Path) -> PathBuf {
    dunce::canonicalize(root).unwrap_or_else(|_| root.to_path_buf())
}

pub(crate) fn known_values(root: &Path) -> Option<Arc<KnownValues>> {
    if registry()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .is_empty()
    {
        return None;
    }
    let key = registry_key(root);
    registry()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&key)
        .cloned()
}

pub(crate) fn register_masked_values<'a>(
    root: &Path,
    files: impl IntoIterator<Item = (&'a str, &'a [u8], &'a [MaskSpan])>,
) -> Vec<Box<[u8]>> {
    let key = registry_key(root);
    let mut registry = registry().lock().unwrap_or_else(PoisonError::into_inner);
    let (values, fresh) = merged(registry.get(&key).map(Arc::as_ref), files);
    if fresh.is_empty() {
        return fresh;
    }
    let Some(matcher) = matcher(&values) else {
        return Vec::new();
    };
    registry.insert(key, Arc::new(KnownValues { values, matcher }));
    fresh
}

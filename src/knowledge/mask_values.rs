use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use aho_corasick::AhoCorasick;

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

struct KnownMatcher {
    values: Vec<KnownValue>,
    matcher: AhoCorasick,
}

pub(crate) struct KnownValues {
    raw: KnownMatcher,
    decoded: Option<KnownMatcher>,
}

impl KnownValues {
    fn build([raw, decoded]: [Vec<KnownValue>; 2]) -> Option<Self> {
        Some(Self {
            raw: KnownMatcher::build(raw)?,
            decoded: KnownMatcher::build(decoded),
        })
    }

    pub(crate) fn is_match(&self, bytes: &[u8]) -> bool {
        self.raw.matcher.is_match(bytes)
            || self
                .decoded
                .as_ref()
                .is_some_and(|group| group.matcher.is_match(bytes))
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

fn decoded_json_value(path: &str, bytes: &[u8], mask: &MaskSpan) -> Option<String> {
    let encoded = bytes.get(mask.start..mask.end)?;
    if !encoded.contains(&b'\\') {
        return None;
    }
    let extension = Path::new(path).extension()?.to_str()?;
    if !["json", "jsonc", "json5", "jsonl", "ndjson"]
        .iter()
        .any(|json| extension.eq_ignore_ascii_case(json))
    {
        return None;
    }

    if let Ok(decoded) = serde_json::from_slice::<String>(encoded) {
        return Some(decoded);
    }

    let mut quoted = Vec::with_capacity(encoded.len() + 2);
    quoted.push(b'"');
    quoted.extend_from_slice(encoded);
    quoted.push(b'"');
    serde_json::from_slice(&quoted).ok()
}

fn known_value_patterns(path: &str, bytes: &[u8], mask: &MaskSpan) -> [Option<KnownValue>; 2] {
    let Some((range, whole_word)) = shareable(bytes, mask) else {
        return [None, None];
    };
    let raw = &bytes[range];
    let repeated = mask.shape.starts_with(SAME_VALUE_PREFIX);
    let shape = if repeated {
        mask.shape.clone()
    } else {
        format!("{SAME_VALUE_PREFIX}{path}:{}, {}", mask.line, mask.shape)
    };
    let known = |value, shape, whole_word| KnownValue {
        value,
        rule_id: mask.rule_id.clone(),
        key_name: mask.key_name.clone(),
        shape,
        whole_word,
    };
    let decoded_alias = (!repeated)
        .then(|| decoded_json_value(path, bytes, mask))
        .flatten()
        .filter(|decoded| decoded.as_bytes() != raw && decoded.len() >= MIN_SHARED_VALUE_BYTES)
        .map(|decoded| {
            let whole_word =
                !value_looks_random(decoded.as_bytes(), mask.key_name.as_deref(), true);
            known(
                decoded.into_bytes().into_boxed_slice(),
                shape.clone(),
                whole_word,
            )
        });
    [Some(known(raw.into(), shape, whole_word)), decoded_alias]
}

impl KnownMatcher {
    fn build(values: Vec<KnownValue>) -> Option<Self> {
        if values.is_empty() {
            return None;
        }
        let matcher = AhoCorasick::builder()
            .build(values.iter().map(|value| &value.value))
            .map_err(|error| {
                tracing::warn!(%error, "masked-value matcher could not be built; repeats stay as before");
            })
            .ok()?;
        Some(Self { values, matcher })
    }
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
    group: &KnownMatcher,
    records: &[DismissalRecord],
    out: &mut Vec<MaskSpan>,
) {
    let mut accepted = BTreeMap::<usize, (usize, u32, usize)>::new();
    for found in group.matcher.find_overlapping_iter(bytes) {
        let (start, end) = (found.start(), found.end());
        if masks
            .iter()
            .chain(out.iter())
            .any(|mask| mask.start <= start && end <= mask.end)
        {
            continue;
        }
        let known = &group.values[found.pattern().as_usize()];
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
        if accepted
            .get(&start)
            .is_none_or(|(accepted_end, _, _)| end > *accepted_end)
        {
            accepted.insert(start, (end, line, found.pattern().as_usize()));
        }
    }
    for (start, (end, line, pattern_id)) in accepted {
        let known = &group.values[pattern_id];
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
    let mut own_patterns: [Vec<KnownValue>; 2] = Default::default();
    for mask in masks {
        for (group, value) in
            own_patterns
                .iter_mut()
                .zip(known_value_patterns(relative_path, bytes, mask))
        {
            group.extend(value);
        }
    }
    let own = KnownValues::build(own_patterns);
    let sets = [own.as_ref(), known];
    let raw = sets.into_iter().flatten().map(|group| &group.raw);
    let decoded = sets
        .into_iter()
        .flatten()
        .filter_map(|group| group.decoded.as_ref());
    for group in raw.chain(decoded) {
        occurrences(relative_path, bytes, masks, group, records, &mut out);
    }
    out
}

fn merged<'a>(
    base: Option<&KnownValues>,
    files: impl IntoIterator<Item = (&'a str, &'a [u8], &'a [MaskSpan])>,
) -> ([Vec<KnownValue>; 2], Vec<Box<[u8]>>) {
    let mut found: Vec<_> = files
        .into_iter()
        .flat_map(|(path, bytes, masks)| {
            masks.iter().map(move |mask| {
                (
                    mask.shape.starts_with(SAME_VALUE_PREFIX),
                    path,
                    mask.line,
                    known_value_patterns(path, bytes, mask),
                )
            })
        })
        .collect();
    found.sort_by(|left, right| (left.0, left.1, left.2).cmp(&(right.0, right.1, right.2)));
    let mut values = [
        base.map(|known| &known.raw),
        base.and_then(|known| known.decoded.as_ref()),
    ]
    .map(|group| {
        group
            .map(|matcher| matcher.values.clone())
            .unwrap_or_default()
    });
    let mut seen = values.each_ref().map(|group| {
        group
            .iter()
            .map(|known| known.value.clone())
            .collect::<HashSet<_>>()
    });
    let mut fresh = Vec::new();
    for (_, _, _, patterns) in found {
        for ((group, seen), value) in values.iter_mut().zip(&mut seen).zip(patterns) {
            if let Some(value) = value
                && seen.insert(value.value.clone())
            {
                fresh.push(value.value.clone());
                group.push(value);
            }
        }
    }
    (values, fresh)
}

pub(crate) fn collect_known_values<'a>(
    base: Option<&KnownValues>,
    files: impl IntoIterator<Item = (&'a str, &'a [u8], &'a [MaskSpan])>,
) -> Option<KnownValues> {
    let (values, _) = merged(base, files);
    KnownValues::build(values)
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
    let Some(known) = KnownValues::build(values) else {
        return Vec::new();
    };
    registry.insert(key, Arc::new(known));
    fresh
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_assignment(end: usize) -> MaskSpan {
        MaskSpan {
            start: 0,
            end,
            rule_id: "secret.context-assignment".to_owned(),
            line: 1,
            key_name: None,
            shape: "synthetic value".to_owned(),
            finding_id: None,
            plain_setting: false,
        }
    }

    #[test]
    fn decoded_alias_uses_the_complete_json_credential_span() {
        let value = ["Qz7XkR2vTm", "\"\\", "9WbN4pLs8H", "\""].concat();
        let encoded = serde_json::to_string(&value).unwrap();
        let key = ["API", "_KEY"].concat();
        let prefix = format!("{{\"{key}\": ");
        let source = format!("{prefix}{encoded}}}");
        let masks =
            super::super::masking::compute_detected_masks(None, "origin.json", source.as_bytes());
        let assignment = masks
            .iter()
            .find(|mask| mask.key_name.as_deref() == Some(key.as_str()))
            .unwrap();
        assert_eq!(assignment.start, prefix.len() + 1);
        assert_eq!(assignment.end, prefix.len() + encoded.len() - 1);
    }

    #[test]
    fn decoded_alias_uses_its_own_word_boundary() {
        let encoded = br#""\u0063\u006f\u0070\u0070\u0065\u0072""#;
        let known = collect_known_values(
            None,
            [(
                "origin.json",
                encoded.as_slice(),
                [synthetic_assignment(encoded.len())].as_slice(),
            )],
        )
        .unwrap();
        let text = b"copper copperware";
        let masks = shared_value_masks("target.txt", text, &[], Some(&known), &[]);
        assert_eq!(masks.len(), 1);
        assert_eq!(masks[0].start..masks[0].end, 0..6);
    }

    #[test]
    fn decoded_alias_rejected_at_a_word_boundary_keeps_the_accepted_overlap() {
        let encoded = [
            br#""copper\\plate""#.as_slice(),
            br#""copper\\plate:brick""#,
        ];
        let masks = encoded.map(|value| [synthetic_assignment(value.len())]);
        let known = collect_known_values(
            None,
            [
                ("a.json", encoded[0], masks[0].as_slice()),
                ("b.json", encoded[1], masks[1].as_slice()),
            ],
        )
        .unwrap();
        let text = br"copper\plate:brickx";
        let masks = shared_value_masks("target.txt", text, &[], Some(&known), &[]);
        assert_eq!(masks.len(), 1);
        assert_eq!(masks[0].start..masks[0].end, 0..12);
    }

    #[test]
    fn a_rejected_decoded_alias_cannot_displace_a_whole_word_raw_match() {
        let raw = "copper";
        let decoded = format!("\"{raw}:pipe\"");
        let encoded = serde_json::to_string(&decoded).unwrap();
        let mask = |end| MaskSpan {
            start: 0,
            end,
            rule_id: "secret.context-assignment".to_owned(),
            line: 1,
            key_name: None,
            shape: "synthetic value".to_owned(),
            finding_id: None,
            plain_setting: false,
        };
        let known = collect_known_values(
            None,
            [
                ("a.txt", raw.as_bytes(), [mask(raw.len())].as_slice()),
                (
                    "b.json",
                    encoded.as_bytes(),
                    [mask(encoded.len())].as_slice(),
                ),
            ],
        )
        .unwrap();
        let accepted = format!("marker {decoded}");
        assert!(
            shared_value_masks("c.txt", accepted.as_bytes(), &[], Some(&known), &[])
                .iter()
                .any(|mask| mask.start == "marker ".len() && mask.end == accepted.len())
        );
        let text = format!("marker {decoded}x");
        let result = shared_value_masks("c.txt", text.as_bytes(), &[], Some(&known), &[]);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].start, "marker \"".len());
        assert_eq!(result[0].end - result[0].start, raw.len());
    }

    #[test]
    fn rejected_longer_raw_match_keeps_shorter_same_file_match() {
        let short = "copper";
        let long = format!("{short}:pipe");
        let text = format!("{short}\n{long}\n{long}x");
        let first = synthetic_assignment(short.len());
        let mut second = synthetic_assignment(text.len());
        second.start = short.len() + 1;
        second.end = short.len() + 1 + long.len();
        let masks = [first, second];
        let result = shared_value_masks("target.txt", text.as_bytes(), &masks, None, &[]);
        assert_eq!(result.len(), 1);
        let target_start = short.len() + 1 + long.len() + 1;
        assert_eq!(
            result[0].start..result[0].end,
            target_start..target_start + short.len()
        );
    }

    #[test]
    fn rejected_longer_raw_match_keeps_shorter_cross_file_match() {
        let short = "copper";
        let long = format!("{short}:pipe");
        let short_mask = [synthetic_assignment(short.len())];
        let long_mask = [synthetic_assignment(long.len())];
        let known = collect_known_values(
            None,
            [
                ("a.txt", short.as_bytes(), short_mask.as_slice()),
                ("b.txt", long.as_bytes(), long_mask.as_slice()),
            ],
        )
        .unwrap();
        let text = format!("{long}x");
        let result = shared_value_masks("target.txt", text.as_bytes(), &[], Some(&known), &[]);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].start..result[0].end, 0..short.len());
    }

    #[test]
    fn same_start_matches_keep_longest_candidate_metadata_once() {
        let value = |text: &[u8], key_name: &str| KnownValue {
            value: text.into(),
            rule_id: "secret.context-assignment".to_owned(),
            key_name: Some(key_name.to_owned()),
            shape: "synthetic value".to_owned(),
            whole_word: false,
        };
        let known = KnownValues::build([
            vec![
                value(b"copper", "short_key"),
                value(b"copper:pipe", "long_key"),
            ],
            Vec::new(),
        ])
        .unwrap();
        let text = b"copper:pipe";
        let result = shared_value_masks("target.txt", text, &[], Some(&known), &[]);
        assert_eq!(
            result.len(),
            1,
            "same-start candidates should emit one span"
        );
        assert_eq!(result[0].start..result[0].end, 0..text.len());
        assert_eq!(result[0].key_name.as_deref(), Some("long_key"));
    }

    #[test]
    fn distinct_start_matches_preserve_overlapping_coverage() {
        let value = |text: &[u8], key_name: &str| KnownValue {
            value: text.into(),
            rule_id: "secret.context-assignment".to_owned(),
            key_name: Some(key_name.to_owned()),
            shape: "synthetic value".to_owned(),
            whole_word: false,
        };
        let known = KnownValues::build([
            vec![
                value(b"copper:pipe", "first_key"),
                value(b"pipe:valve", "second_key"),
            ],
            Vec::new(),
        ])
        .unwrap();
        let text = b"copper:pipe:valve";
        let result = shared_value_masks("target.txt", text, &[], Some(&known), &[]);
        assert_eq!(result.len(), 2, "distinct-start spans should remain");
        assert_eq!(result[0].start..result[0].end, 0..11);
        assert_eq!(result[1].start..result[1].end, 7..17);
    }
}

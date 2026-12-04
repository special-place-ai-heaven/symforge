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

    pub(crate) fn is_match(&self, path: &str, bytes: &[u8]) -> bool {
        if self.raw.matcher.is_match(bytes)
            || self
                .decoded
                .as_ref()
                .is_some_and(|group| group.matcher.is_match(bytes))
        {
            return true;
        }
        if !may_contain_escaped_json(path, bytes) {
            return false;
        }
        for_each_escaped_json_string(path, bytes, |_, _, decoded, _| {
            self.raw.matcher.is_match(decoded.as_bytes())
                || self
                    .decoded
                    .as_ref()
                    .is_some_and(|group| group.matcher.is_match(decoded.as_bytes()))
        })
    }
}

fn is_json_path(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            ["json", "jsonc", "json5", "jsonl", "ndjson"]
                .iter()
                .any(|candidate| extension.eq_ignore_ascii_case(candidate))
        })
}

pub(crate) fn may_contain_escaped_json(path: &str, bytes: &[u8]) -> bool {
    is_json_path(path) && bytes.contains(&b'\\')
}

fn is_json5_path(path: &str) -> bool {
    Path::new(path)
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("json5"))
}

fn for_each_escaped_json_string(
    path: &str,
    bytes: &[u8],
    mut visit: impl FnMut(Range<usize>, &[u8], &str, Option<&[JsonEscape]>) -> bool,
) -> bool {
    let json5 = is_json5_path(path);
    let mut cursor = 0;
    while cursor < bytes.len() {
        if bytes[cursor..].starts_with(b"//") {
            cursor += 2;
            while cursor < bytes.len() {
                let newline = matches!(bytes[cursor], b'\r' | b'\n');
                let separator = json5 && matches!(&bytes[cursor..], [0xe2, 0x80, 0xa8 | 0xa9, ..]);
                if newline || separator {
                    break;
                }
                cursor += 1;
            }
            continue;
        }
        if bytes[cursor..].starts_with(b"/*") {
            cursor += 2;
            while cursor + 1 < bytes.len() && !bytes[cursor..].starts_with(b"*/") {
                cursor += 1;
            }
            cursor = (cursor + 2).min(bytes.len());
            continue;
        }
        let quote = bytes[cursor];
        if quote != b'"' && !(json5 && quote == b'\'') {
            cursor += 1;
            continue;
        }
        let start = cursor;
        let mut index = start + 1;
        let mut escaped = false;
        let mut close = None;
        let mut line_end = None;
        while let Some(&byte) = bytes.get(index) {
            if matches!(byte, b'\r' | b'\n') {
                if !json5 || !escaped {
                    line_end = Some(index + 1);
                    break;
                }
                if byte == b'\r' && bytes.get(index + 1) == Some(&b'\n') {
                    index += 1;
                }
            }
            if byte == quote && !escaped {
                close = Some(index);
                break;
            }
            escaped = byte == b'\\' && !escaped;
            index += 1;
        }
        let Some(end) = close else {
            let Some(line_end) = line_end else {
                break;
            };
            cursor =
                if bytes.get(line_end) == Some(&b'\n') && bytes.get(line_end - 1) == Some(&b'\r') {
                    line_end + 1
                } else {
                    line_end
                };
            continue;
        };
        let quoted = &bytes[start..=end];
        let body = &quoted[1..quoted.len() - 1];
        if body.contains(&b'\\') {
            let matched = if json5 {
                decode_json5_body(body).is_some_and(|(decoded, escapes)| {
                    visit(start..end + 1, quoted, &decoded, Some(&escapes))
                })
            } else {
                serde_json::from_slice::<String>(quoted)
                    .is_ok_and(|decoded| visit(start..end + 1, quoted, &decoded, None))
            };
            if matched {
                return true;
            }
        }
        cursor = end + 1;
    }
    false
}

struct JsonEscape {
    decoded: Range<usize>,
    encoded: Range<usize>,
    extra_after: usize,
}

fn decode_json5_body(body: &[u8]) -> Option<(String, Vec<JsonEscape>)> {
    let mut remaining = std::str::from_utf8(body).ok()?;
    let mut decoded = String::with_capacity(body.len());
    let mut escapes = Vec::new();
    while let Some((before, after)) = remaining.split_once('\\') {
        decoded.push_str(before);
        let decoded_start = decoded.len();
        let encoded_start = body.len() - after.len();
        let (value, width) = decode_json5_escape(after)?;
        if let Some(value) = value {
            decoded.push(value);
        }
        let encoded_end = encoded_start + 1 + width;
        escapes.push(JsonEscape {
            decoded: decoded_start..decoded.len(),
            encoded: encoded_start..encoded_end,
            extra_after: encoded_end - 1 - decoded.len(),
        });
        remaining = after.get(width..)?;
    }
    decoded.push_str(remaining);
    Some((decoded, escapes))
}

fn decode_json5_escape(text: &str) -> Option<(Option<char>, usize)> {
    let marker = text.chars().next()?;
    let width = marker.len_utf8();
    let rest = &text[width..];
    let value = match marker {
        '\r' | '\n' | '\u{2028}' | '\u{2029}' => {
            return Some((None, json5_continuation_width(text)?));
        }
        'b' => '\x08',
        'f' => '\x0c',
        'n' => '\n',
        'r' => '\r',
        't' => '\t',
        'v' => '\x0b',
        '0' if !rest.as_bytes().first().is_some_and(u8::is_ascii_digit) => '\0',
        '0'..='9' => return None,
        'x' => return Some((char::from_u32(u32::from(hex_digits(rest, 2)?)), 3)),
        'u' => {
            let first = hex_digits(rest, 4)?;
            if (0xd800..=0xdbff).contains(&first) {
                let mut tail = &rest[4..];
                while let Some(continuation) = tail.strip_prefix('\\')
                    && let Some(width) = json5_continuation_width(continuation)
                {
                    tail = &continuation[width..];
                }
                if let Some(low) = tail.strip_prefix("\\u")
                    && let Some(second) = hex_digits(low, 4)
                    && (0xdc00..=0xdfff).contains(&second)
                {
                    let value = char::decode_utf16([first, second]).next()?.ok()?;
                    return Some((Some(value), text.len() - tail.len() + 6));
                }
            }
            return Some((
                Some(char::from_u32(u32::from(first)).unwrap_or(char::REPLACEMENT_CHARACTER)),
                5,
            ));
        }
        value => value,
    };
    Some((Some(value), width))
}

fn json5_continuation_width(text: &str) -> Option<usize> {
    let marker = text.chars().next()?;
    match marker {
        '\r' => Some(1 + usize::from(text.starts_with("\r\n"))),
        '\n' | '\u{2028}' | '\u{2029}' => Some(marker.len_utf8()),
        _ => None,
    }
}

fn hex_digits(text: &str, width: usize) -> Option<u16> {
    let digits = text.get(..width)?;
    if digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        u16::from_str_radix(digits, 16).ok()
    } else {
        None
    }
}

fn json_escape_map(raw: &[u8], decoded: &str) -> Option<Vec<JsonEscape>> {
    let mut raw_at = 1;
    let mut extra = 0;
    let mut escapes = Vec::new();
    for (decoded_start, character) in decoded.char_indices() {
        let decoded_end = decoded_start + character.len_utf8();
        if raw.get(raw_at) == Some(&b'\\') {
            let encoded_width = if raw.get(raw_at + 1) == Some(&b'u') {
                6 * character.len_utf16()
            } else {
                2
            };
            let encoded = raw_at..raw_at + encoded_width;
            extra += encoded_width - character.len_utf8();
            escapes.push(JsonEscape {
                decoded: decoded_start..decoded_end,
                encoded,
                extra_after: extra,
            });
            raw_at += encoded_width;
        } else {
            raw_at += character.len_utf8();
        }
    }
    (raw_at == raw.len().checked_sub(1)?).then_some(escapes)
}

fn json_encoded_offset(
    escapes: &[JsonEscape],
    decoded_offset: usize,
    is_start: bool,
) -> Option<usize> {
    let index = escapes.partition_point(|escape| {
        escape.decoded.end < decoded_offset || (is_start && escape.decoded.end == decoded_offset)
    });
    if let Some(escape) = escapes.get(index) {
        if decoded_offset == escape.decoded.start {
            return Some(escape.encoded.start);
        }
        if decoded_offset == escape.decoded.end {
            return Some(escape.encoded.end);
        }
        if escape.decoded.start < decoded_offset && decoded_offset < escape.decoded.end {
            return None;
        }
    }
    let extra = index
        .checked_sub(1)
        .and_then(|previous| escapes.get(previous))
        .map_or(0, |escape| escape.extra_after);
    Some(1 + decoded_offset + extra)
}

fn json_encoded_range(escapes: &[JsonEscape], range: Range<usize>) -> Option<Range<usize>> {
    Some(
        json_encoded_offset(escapes, range.start, true)?
            ..json_encoded_offset(escapes, range.end, false)?,
    )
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
    if !is_json_path(path) {
        return None;
    }

    if is_json5_path(path) {
        let body = match encoded {
            [quote @ (b'\'' | b'"'), body @ .., close] if quote == close => body,
            _ => encoded,
        };
        return decode_json5_body(body).map(|(decoded, _)| decoded);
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

#[cfg(test)]
thread_local! {
    static LINE_LOOKUP_WORK: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
}

#[cfg(test)]
fn add_line_lookup_work(bytes: usize, hashes: usize) {
    LINE_LOOKUP_WORK.with(|work| {
        let (old_bytes, old_hashes) = work.get();
        work.set((old_bytes + bytes, old_hashes + hashes));
    });
}

struct SharedValueLines<'a> {
    bytes: &'a [u8],
    newline_offsets: Option<Vec<usize>>,
    digests: HashMap<usize, String>,
}

impl SharedValueLines<'_> {
    fn locate(&mut self, offset: usize, needs_digest: bool) -> (u32, Option<&str>) {
        let bytes = self.bytes;
        let ends = self.newline_offsets.get_or_insert_with(|| {
            #[cfg(test)]
            add_line_lookup_work(bytes.len(), 0);
            bytes
                .iter()
                .enumerate()
                .filter_map(|(offset, byte)| (*byte == b'\n').then_some(offset))
                .collect()
        });
        let index = ends.partition_point(|end| *end < offset);
        let line = u32::try_from(index).unwrap_or(u32::MAX).saturating_add(1);
        let digest = if needs_digest {
            let digest = self.digests.entry(index).or_insert_with(|| {
                #[cfg(test)]
                add_line_lookup_work(0, 1);
                let start = index
                    .checked_sub(1)
                    .map_or(0, |previous| ends[previous] + 1);
                let end = ends.get(index).copied().unwrap_or(bytes.len());
                let line = &bytes[start..end];
                secret_dismissals::line_content_digest(line.strip_suffix(b"\r").unwrap_or(line))
            });
            Some(digest.as_str())
        } else {
            None
        };
        (line, digest)
    }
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

fn occurrences_mapped(
    relative_path: &str,
    (lines, match_bytes): (&mut SharedValueLines<'_>, &[u8]),
    masks: (&[MaskSpan], &[MaskSpan]),
    group: &KnownMatcher,
    records: &[DismissalRecord],
    out: &mut Vec<MaskSpan>,
    mut map_range: impl FnMut(Range<usize>) -> Option<Range<usize>>,
) {
    let mut accepted = BTreeMap::<usize, (usize, u32, usize, Range<usize>)>::new();
    for found in group.matcher.find_overlapping_iter(match_bytes) {
        let (start, end) = (found.start(), found.end());
        let matched_range = start..end;
        let known = &group.values[found.pattern().as_usize()];
        if known.whole_word && inside_word(match_bytes, &matched_range) {
            continue;
        }
        let Some(source_range) = map_range(matched_range) else {
            continue;
        };
        if masks
            .0
            .iter()
            .chain(masks.1.iter())
            .chain(out.iter())
            .any(|mask| mask.start <= source_range.start && source_range.end <= mask.end)
        {
            continue;
        }
        let (line, digest) = lines.locate(
            source_range.start,
            !records.is_empty() && secret_dismissals::rule_is_dismissable(&known.rule_id),
        );
        if digest.is_some_and(|digest| {
            secret_dismissals::is_dismissed(records, relative_path, &known.rule_id, digest)
        }) {
            continue;
        }
        if accepted
            .get(&start)
            .is_none_or(|(accepted_end, _, _, _)| end > *accepted_end)
        {
            accepted.insert(start, (end, line, found.pattern().as_usize(), source_range));
        }
    }
    for (_, (_, line, pattern_id, source_range)) in accepted {
        let known = &group.values[pattern_id];
        out.push(MaskSpan {
            start: source_range.start,
            end: source_range.end,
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
    let raw = sets.iter().copied().flatten().map(|group| &group.raw);
    let decoded = sets
        .iter()
        .copied()
        .flatten()
        .filter_map(|group| group.decoded.as_ref());
    let matchers: Vec<&KnownMatcher> = raw.chain(decoded).collect();
    let mut lines = SharedValueLines {
        bytes,
        newline_offsets: None,
        digests: HashMap::new(),
    };
    for group in &matchers {
        occurrences_mapped(
            relative_path,
            (&mut lines, bytes),
            (masks, &[]),
            group,
            records,
            &mut out,
            Some,
        );
    }
    if !matchers.is_empty() && may_contain_escaped_json(relative_path, bytes) {
        let mut decoded_out = Vec::new();
        for_each_escaped_json_string(relative_path, bytes, |literal, quoted, decoded, mapped| {
            let decoded_bytes = decoded.as_bytes();
            if !matchers
                .iter()
                .any(|group| group.matcher.is_match(decoded_bytes))
            {
                return false;
            }
            let strict_escapes;
            let escapes = if let Some(mapped) = mapped {
                mapped
            } else {
                let Some(escapes) = json_escape_map(quoted, decoded) else {
                    return false;
                };
                strict_escapes = escapes;
                &strict_escapes
            };
            let mut literal_out = Vec::new();
            for group in &matchers {
                if group.matcher.is_match(decoded_bytes) {
                    occurrences_mapped(
                        relative_path,
                        (&mut lines, decoded_bytes),
                        (masks, &out),
                        group,
                        records,
                        &mut literal_out,
                        |range| {
                            json_encoded_range(escapes, range).map(|mapped| {
                                (literal.start + mapped.start)..(literal.start + mapped.end)
                            })
                        },
                    );
                }
            }
            decoded_out.extend(literal_out);
            false
        });
        out.extend(decoded_out);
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

    #[test]
    fn escaped_json5_repeats_keep_exact_source_bytes() {
        let label = format!("sample_{:x}", std::process::id());
        let encoded = format!("{label}\\'\\x2f\\\r\n\\u0061\\uD83D\\\r\n\\\u{2028}\\uDE00");
        let value = format!("{label}'/a\u{1f600}");
        let origin = format!("'{encoded}'");
        let origin_mask = [synthetic_assignment(origin.len())];
        let known = collect_known_values(
            None,
            [("origin.json5", origin.as_bytes(), origin_mask.as_slice())],
        )
        .unwrap();
        let known_raw = KnownValues::build([
            vec![KnownValue {
                value: value.as_bytes().into(),
                rule_id: "secret.context-assignment".to_owned(),
                key_name: None,
                shape: "synthetic value".to_owned(),
                whole_word: false,
            }],
            Vec::new(),
        ])
        .unwrap();

        assert!(known.is_match("target.txt", value.as_bytes()));
        for separator in ['\u{2028}', '\u{2029}'] {
            let document =
                format!("{{\r\n // fixture{separator} note: 'before:{encoded}:after',\r\n}}");
            let start = document.find(&encoded).unwrap();
            let bytes = document.as_bytes();
            let masks = shared_value_masks("target.json5", bytes, &[], Some(&known_raw), &[]);
            assert!(known_raw.is_match("target.json5", bytes));
            assert!(!known_raw.is_match("target.jsonc", bytes));
            assert_eq!(masks.len(), 1);
            assert_eq!(masks[0].start..masks[0].end, start..start + encoded.len());
            assert_eq!(masks[0].line, 2);
        }
    }

    #[test]
    fn shared_value_array_masks_use_one_line_scan_and_hash_once_per_line() {
        let value = format!("sample_{:x}", std::process::id());
        let rule_id = "secret.context-assignment";
        let known = KnownValues::build([
            vec![KnownValue {
                value: value.as_bytes().into(),
                rule_id: rule_id.to_owned(),
                key_name: None,
                shape: "synthetic value".to_owned(),
                whole_word: false,
            }],
            Vec::new(),
        ])
        .unwrap();
        let row = format!("  [{value:?}, {value:?}],\r\n");
        let dismissed_row = format!(" {row}");
        let rows = 512;
        let input = format!("[\r\n{}{dismissed_row}]\r\n", row.repeat(rows));
        let path = "target.json";
        let records = [DismissalRecord {
            path: path.to_owned(),
            line_digest: secret_dismissals::line_content_digest(
                dismissed_row.trim_end_matches(['\r', '\n']).as_bytes(),
            ),
            rule_id: rule_id.to_owned(),
            created_at: None,
            note: None,
        }];

        LINE_LOOKUP_WORK.with(|work| work.set((0, 0)));
        assert!(shared_value_masks(path, b"[]", &[], Some(&known), &records).is_empty());
        assert_eq!(LINE_LOOKUP_WORK.with(std::cell::Cell::get), (0, 0));
        let masks = shared_value_masks(path, input.as_bytes(), &[], Some(&known), &records);
        assert_eq!(masks.len(), 2 * rows);
        let (pairs, _) = masks.as_chunks::<2>();
        for (index, pair) in pairs.iter().enumerate() {
            let line = u32::try_from(index + 2).unwrap();
            assert_eq!([pair[0].line, pair[1].line], [line, line]);
        }
        let (bytes, hashes) = LINE_LOOKUP_WORK.with(std::cell::Cell::get);
        assert!(bytes <= input.len(), "line lookup scanned {bytes} bytes");
        assert!(hashes <= rows + 1, "computed {hashes} line digests");
    }

    #[test]
    fn escaped_json_strings_after_block_comments_keep_their_source_span() {
        let known = KnownValues::build([
            vec![KnownValue {
                value: b"copper/pipe".to_vec().into_boxed_slice(),
                rule_id: "secret.context-assignment".to_owned(),
                key_name: None,
                shape: "synthetic value".to_owned(),
                whole_word: false,
            }],
            Vec::new(),
        ])
        .unwrap();
        let text = br#"{"note": /* "ignored" */ "copy":"copper\u002fpipe"}"#;
        let target = br"copper\u002fpipe";
        let start = text
            .windows(target.len())
            .position(|window| window == target)
            .unwrap();
        assert!(known.is_match("target.jsonc", text));
        let masks = shared_value_masks("target.jsonc", text, &[], Some(&known), &[]);
        assert_eq!(masks.len(), 1);
        assert_eq!(masks[0].start..masks[0].end, start..start + target.len());
    }
}

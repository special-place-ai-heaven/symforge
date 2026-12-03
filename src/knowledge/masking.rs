use std::ops::Range;
use std::path::Path;

use super::secret_dismissals;
use super::{
    INDETERMINATE_RULE_ID, SecretSpansScan, describe_secret_shape, scan_secret_spans,
    sensitive_path_rule, sensitive_path_rule_at,
};

pub const MASK_BYTE: u8 = b'*';

pub use super::mask_gate::{PathClass, classify_finding_path};
use super::mask_gate::{is_plain_setting, is_repetitive, kept_values, line_breaks};
pub(crate) use super::mask_report::line_span;
pub use super::mask_report::{
    MaskTier, line_span_note, mask_tier, masked_values_header, masked_values_header_for_lines,
    secrets_headline, with_masked_values_header, with_secrets_headline,
};
pub use super::mask_restore::{
    MaskedRunRefusal, holds_mask_run, masked_image_eq, restore_masked_runs, undetected_restore,
};

const PRIVATE_KEY_RULE_ID: &str = "secret.private-key-envelope";
pub(super) const URI_CREDENTIALS_RULE_ID: &str = "secret.uri-credentials";
const KEY_NAME_MAX_BYTES: usize = 64;
pub const DETECTOR_UNAVAILABLE_NOTE: &str = "secret detector unavailable; whole file masked";

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MaskSpan {
    pub start: usize,
    pub end: usize,
    pub rule_id: String,
    pub line: u32,
    pub key_name: Option<String>,
    pub shape: String,
    #[serde(default)]
    pub finding_id: Option<String>,
    #[serde(default)]
    pub plain_setting: bool,
}

fn name_rule_for(root: Option<&Path>, relative_path: &str) -> Option<&'static str> {
    match root {
        Some(root) => sensitive_path_rule_at(relative_path, &root.join(relative_path)),
        None => sensitive_path_rule(relative_path),
    }
}

pub fn compute_masks(root: Option<&Path>, relative_path: &str, bytes: &[u8]) -> Vec<MaskSpan> {
    let known = root.and_then(super::mask_values::known_values);
    compute_masks_known(root, relative_path, bytes, known.as_deref())
}

pub(crate) fn compute_masks_known(
    root: Option<&Path>,
    relative_path: &str,
    bytes: &[u8],
    known: Option<&super::mask_values::KnownValues>,
) -> Vec<MaskSpan> {
    let records = match root.map(secret_dismissals::load_dismissals) {
        Some(Ok(records)) => records,
        _ => Vec::new(),
    };
    masks_with(
        name_rule_for(root, relative_path),
        relative_path,
        bytes,
        &records,
        known,
    )
}

pub fn compute_restore_masks(
    root: Option<&Path>,
    relative_path: &str,
    bytes: &[u8],
) -> Vec<MaskSpan> {
    let known = root.and_then(super::mask_values::known_values);
    masks_with(
        name_rule_for(root, relative_path),
        relative_path,
        bytes,
        &[],
        known.as_deref(),
    )
}

pub(crate) fn compute_detected_masks(
    root: Option<&Path>,
    relative_path: &str,
    bytes: &[u8],
) -> Vec<MaskSpan> {
    masks_with(
        name_rule_for(root, relative_path),
        relative_path,
        bytes,
        &[],
        None,
    )
}

fn masks_with(
    name_rule: Option<&'static str>,
    relative_path: &str,
    bytes: &[u8],
    records: &[secret_dismissals::DismissalRecord],
    known: Option<&super::mask_values::KnownValues>,
) -> Vec<MaskSpan> {
    let mut masks = name_rule.map_or_else(Vec::new, |rule_id| name_rule_masks(rule_id, bytes));
    let class = classify_finding_path(relative_path);
    let dotenv_template = class == PathClass::Example
        && relative_path
            .rsplit(['/', '\\'])
            .next()
            .is_some_and(|basename| {
                let basename = basename.to_ascii_lowercase();
                super::is_safe_template_basename(&basename)
                    && (basename.starts_with(".env.") || basename.ends_with(".env"))
            });
    let spans = match scan_secret_spans(relative_path, bytes) {
        SecretSpansScan::Spans(spans) => spans,
        SecretSpansScan::Indeterminate { .. } if name_rule.is_some() => Vec::new(),
        SecretSpansScan::Indeterminate { .. } => return whole_file_mask(bytes),
    };
    masks.extend(
        spans
            .into_iter()
            .filter(|span| {
                !secret_dismissals::rule_is_dismissable(span.rule_id)
                    || !secret_dismissals::line_bytes_at(bytes, span.line_start).is_some_and(
                        |line| {
                            secret_dismissals::is_dismissed(
                                records,
                                relative_path,
                                span.rule_id,
                                &secret_dismissals::line_content_digest(line),
                            )
                        },
                    )
            })
            .flat_map(|span| {
                let range =
                    widen_to_value_bounds(bytes, span.value_start..span.value_end, span.rule_id);
                let mask = value_mask(bytes, range.clone(), span.rule_id, span.line_start);
                let finding_id = super::secret_remediation::mint_finding_id(
                    relative_path,
                    span.rule_id,
                    span.line_start,
                    span.line_end,
                    &span.shape,
                );
                kept_values(
                    class,
                    dotenv_template,
                    span.rule_id,
                    bytes,
                    range.clone(),
                    mask.key_name.as_deref(),
                )
                .into_iter()
                .map(move |value| {
                    let line = span.line_start.saturating_add(line_breaks(
                        bytes.get(span.value_start..value.start).unwrap_or_default(),
                    ));
                    MaskSpan {
                        finding_id: (value == range).then(|| finding_id.clone()),
                        key_name: mask.key_name.clone(),
                        ..value_mask(bytes, value, span.rule_id, line)
                    }
                })
            }),
    );
    let masks = merge(bytes, masks);
    let repeats =
        super::mask_values::shared_value_masks(relative_path, bytes, &masks, known, records);
    if repeats.is_empty() {
        masks
    } else {
        merge(bytes, masks.into_iter().chain(repeats).collect())
    }
}

pub fn apply_masks(bytes: &[u8], masks: &[MaskSpan]) -> Vec<u8> {
    let mut out = bytes.to_vec();
    for mask in masks {
        let end = mask.end.min(out.len());
        for byte in &mut out[mask.start.min(end)..end] {
            if !matches!(*byte, b'\n' | b'\r') {
                *byte = MASK_BYTE;
            }
        }
    }
    out
}

pub fn mask_text(root: Option<&Path>, relative_path: &str, bytes: Vec<u8>) -> Vec<u8> {
    let masks = compute_masks(root, relative_path, &bytes);
    if masks.is_empty() {
        bytes
    } else {
        apply_masks(&bytes, &masks)
    }
}

pub fn mask_strict(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let masks: Vec<MaskSpan> = super::strict_secret_matches(bytes)
        .into_iter()
        .map(|(rule_id, found)| {
            let range = widen_to_value_bounds(bytes, found, rule_id);
            MaskSpan {
                start: range.start,
                end: range.end,
                rule_id: rule_id.to_string(),
                line: 0,
                key_name: None,
                shape: String::new(),
                finding_id: None,
                plain_setting: false,
            }
        })
        .collect();
    if masks.is_empty() {
        return None;
    }
    String::from_utf8(apply_masks(bytes, &merge(bytes, masks))).ok()
}

pub fn widen_to_value_bounds(bytes: &[u8], capture: Range<usize>, rule_id: &str) -> Range<usize> {
    if rule_id == PRIVATE_KEY_RULE_ID {
        let end = find(bytes, b"-----END", capture.end).unwrap_or(bytes.len());
        return capture.end..end;
    }
    if rule_id == URI_CREDENTIALS_RULE_ID {
        return capture;
    }
    let line_start = bytes[..capture.start]
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |at| at + 1);
    let line_end = bytes[capture.end..]
        .iter()
        .position(|byte| matches!(byte, b'\n' | b'\r'))
        .map_or(bytes.len(), |at| capture.end + at);
    let mut start = capture.start;
    while start > line_start && !is_left_delimiter(bytes[start - 1]) {
        start -= 1;
    }
    let opener = (start > line_start).then(|| bytes[start - 1]);
    if opener.is_none_or(|byte| !is_quote(byte))
        && bytes[start..line_end].starts_with(b"${")
        && let Some(close) = bytes[start..line_end].iter().position(|byte| *byte == b'}')
    {
        return start..(start + close + 1).max(capture.end);
    }
    let end = match opener {
        Some(quote @ (b'"' | b'\'' | b'`')) => {
            let captured_end = capture.end.max(start);
            let trailing_escapes = bytes[start..captured_end]
                .iter()
                .rev()
                .take_while(|byte| **byte == b'\\')
                .count();
            unescaped(bytes, captured_end + trailing_escapes % 2, line_end, quote)
                .unwrap_or(line_end)
        }
        _ => {
            let mut end = capture.end;
            while end < line_end && !bytes[end].is_ascii_whitespace() && !is_quote(bytes[end]) {
                end += 1;
            }
            end
        }
    };
    start..end.max(capture.end)
}

pub(super) fn is_quote(byte: u8) -> bool {
    matches!(byte, b'"' | b'\'' | b'`')
}

fn is_left_delimiter(byte: u8) -> bool {
    byte.is_ascii_whitespace()
        || is_quote(byte)
        || matches!(byte, b'=' | b':' | b',' | b'(' | b'[' | b'{' | b'<' | b'>')
}

pub(super) fn unescaped(bytes: &[u8], from: usize, to: usize, quote: u8) -> Option<usize> {
    let mut at = from;
    while at < to {
        match bytes[at] {
            b'\\' => at += 2,
            byte if byte == quote => return Some(at),
            _ => at += 1,
        }
    }
    None
}

fn find(bytes: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    bytes
        .get(from..)?
        .windows(needle.len())
        .position(|window| window == needle)
        .map(|at| from + at)
}

fn value_mask(bytes: &[u8], range: Range<usize>, rule_id: &str, line: u32) -> MaskSpan {
    let shape = describe_secret_shape(&bytes[range.clone()], rule_id);
    let (start, key_name) = match key_before(bytes, range.start) {
        Some(key) if !looks_like_name(&bytes[key.clone()]) => (
            if rule_id == URI_CREDENTIALS_RULE_ID {
                range.start
            } else {
                key.start
            },
            key_before(bytes, key.start).and_then(|outer| name_of(&bytes[outer])),
        ),
        Some(key) => (range.start, name_of(&bytes[key])),
        None => (range.start, None),
    };
    MaskSpan {
        start,
        end: range.end,
        rule_id: rule_id.to_string(),
        line,
        key_name,
        shape,
        finding_id: None,
        plain_setting: is_plain_setting(&bytes[range]),
    }
}

pub(super) fn key_before(bytes: &[u8], value_start: usize) -> Option<Range<usize>> {
    let line_start = bytes[..value_start]
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |at| at + 1);
    let mut at = value_start;
    let skip = |at: &mut usize, pred: &dyn Fn(u8) -> bool| {
        while *at > line_start && pred(bytes[*at - 1]) {
            *at -= 1;
        }
    };
    skip(&mut at, &|byte| {
        byte == b' ' || byte == b'\t' || is_quote(byte)
    });
    let before_separator = at;
    skip(&mut at, &|byte| matches!(byte, b'=' | b':' | b'>'));
    if at == before_separator {
        return None;
    }
    skip(&mut at, &|byte| {
        byte == b' ' || byte == b'\t' || is_quote(byte)
    });
    let key_end = at;
    skip(&mut at, &|byte| {
        !byte.is_ascii_whitespace()
            && !is_quote(byte)
            && !matches!(byte, b'{' | b',' | b'(' | b'[' | b';' | b'=')
    });
    (at < key_end).then_some(at..key_end)
}

fn name_of(key: &[u8]) -> Option<String> {
    (!key.is_empty()
        && key.len() <= KEY_NAME_MAX_BYTES
        && key
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_'))
    .then(|| String::from_utf8_lossy(key).into_owned())
}

fn looks_like_name(key: &[u8]) -> bool {
    key.len() <= KEY_NAME_MAX_BYTES
        && key
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

fn rule_strength(rule_id: &str) -> u8 {
    if super::STRICT_RULE_IDS.contains(&rule_id) {
        3
    } else if rule_id == "path.cloud-credential-store" {
        2
    } else {
        u8::from(!rule_id.starts_with("path."))
    }
}

fn merge(bytes: &[u8], mut masks: Vec<MaskSpan>) -> Vec<MaskSpan> {
    masks.sort_by_key(|mask| (mask.start, mask.end));
    let mut merged: Vec<MaskSpan> = Vec::with_capacity(masks.len());
    for mask in masks {
        match merged.last_mut() {
            Some(last) if mask.start <= last.end => {
                last.end = last.end.max(mask.end);
                last.plain_setting &= mask.plain_setting;
                if rule_strength(&mask.rule_id) > rule_strength(&last.rule_id) {
                    last.key_name = last.key_name.take().or(mask.key_name);
                    if super::STRICT_RULE_IDS.contains(&mask.rule_id.as_str()) {
                        last.finding_id = mask.finding_id.or(last.finding_id.take());
                    } else if mask.rule_id.starts_with("path.") {
                        last.finding_id = None;
                    }
                    last.rule_id = mask.rule_id;
                }
                last.shape = bytes
                    .get(last.start..last.end)
                    .map_or_else(String::new, |run| describe_secret_shape(run, &last.rule_id));
            }
            _ => merged.push(mask),
        }
    }
    merged
}

pub(super) fn whole_file_mask(bytes: &[u8]) -> Vec<MaskSpan> {
    if bytes.is_empty() {
        return Vec::new();
    }
    vec![MaskSpan {
        start: 0,
        end: bytes.len(),
        rule_id: INDETERMINATE_RULE_ID.to_string(),
        line: 1,
        key_name: None,
        shape: DETECTOR_UNAVAILABLE_NOTE.to_string(),
        finding_id: None,
        plain_setting: false,
    }]
}

fn lines(bytes: &[u8]) -> impl Iterator<Item = (u32, Range<usize>)> + '_ {
    let mut start = 0;
    let mut number = 0_u32;
    std::iter::from_fn(move || {
        if start >= bytes.len() {
            return None;
        }
        let end = bytes[start..]
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(bytes.len(), |at| start + at);
        let mut content_end = end;
        if content_end > start && bytes[content_end - 1] == b'\r' {
            content_end -= 1;
        }
        let line = start..content_end;
        start = end + 1;
        number = number.saturating_add(1);
        Some((number, line))
    })
}

fn name_rule_masks(rule_id: &str, bytes: &[u8]) -> Vec<MaskSpan> {
    if rule_id == "path.private-key-material" {
        return key_material_masks(rule_id, bytes);
    }
    let netrc = rule_id == "path.network-credential-store";
    let all: Vec<(u32, Range<usize>)> = lines(bytes).collect();
    let mut masks = Vec::new();
    let mut consumed_to = 0;
    for (index, (number, line)) in all.iter().cloned().enumerate() {
        if line.start < consumed_to {
            continue;
        }
        let (body, commented) = uncommented(bytes, line.clone());
        if body.is_empty() {
            continue;
        }
        if netrc && netrc_masks(rule_id, bytes, body.clone(), number, &mut masks) {
            continue;
        }
        let Some(separator) = bytes[body.clone()]
            .iter()
            .position(|byte| matches!(byte, b'=' | b':'))
        else {
            if let Some(value) = bare_value(bytes, body).filter(|_| !commented) {
                masks.push(value_mask(bytes, value, rule_id, number));
            }
            continue;
        };
        let key = body.start..body.start + separator;
        let mut value = body.start + separator + 1..body.end;
        trim_range(bytes, &mut value);
        if commented && !commented_assignment(bytes, key.clone(), &value) {
            continue;
        }
        if let Some(close) = open_quote_close(bytes, &value) {
            value.end = close;
            consumed_to = close;
        }
        if bytes[value.clone()].ends_with(b",") {
            value.end -= 1;
            trim_range(bytes, &mut value);
        }
        if is_block_scalar(&bytes[value.clone()]) {
            if let Some(block) = block_scalar(bytes, &all[index + 1..], indent(bytes, &line)) {
                consumed_to = block.0.end;
                let mut mask = value_mask(bytes, block.0, rule_id, block.1);
                let mut key = key;
                trim_range(bytes, &mut key);
                mask.key_name = name_of(trim_quotes(&bytes[key]));
                masks.push(mask);
            }
            continue;
        }
        if value_is_visible(&bytes[value.clone()]) || value_repeats_key(bytes, &value) {
            continue;
        }
        let mut mask = value_mask(bytes, value.clone(), rule_id, number);
        if commented {
            let mut key = key;
            trim_range(bytes, &mut key);
            mask.start = value.start;
            mask.key_name = name_of(trim_quotes(&bytes[key]));
        }
        masks.push(mask);
    }
    merge(bytes, masks)
}

fn uncommented(bytes: &[u8], line: Range<usize>) -> (Range<usize>, bool) {
    let mut body = line;
    trim_range(bytes, &mut body);
    let commented = !body.is_empty() && matches!(bytes[body.start], b'#' | b';');
    if commented {
        while body.start < body.end && matches!(bytes[body.start], b'#' | b';') {
            body.start += 1;
        }
        trim_range(bytes, &mut body);
    }
    (body, commented)
}

fn commented_assignment(bytes: &[u8], mut key: Range<usize>, value: &Range<usize>) -> bool {
    trim_range(bytes, &mut key);
    let key = trim_quotes(&bytes[key]);
    !key.is_empty()
        && looks_like_name(key)
        && !trim_quotes(&bytes[value.clone()])
            .iter()
            .any(u8::is_ascii_whitespace)
}

fn bare_value(bytes: &[u8], body: Range<usize>) -> Option<Range<usize>> {
    let mut value = body;
    if bytes[value.clone()].starts_with(b"- ") {
        value.start += 2;
        trim_range(bytes, &mut value);
    }
    if bytes[value.clone()].ends_with(b",") {
        value.end -= 1;
        trim_range(bytes, &mut value);
    }
    let text = &bytes[value.clone()];
    let quoted = text.len() >= 2 && is_quote(text[0]) && text[text.len() - 1] == text[0];
    if quoted {
        value = value.start + 1..value.end - 1;
    }
    let text = &bytes[value.clone()];
    let section = text.starts_with(b"[") && text.ends_with(b"]");
    (!section && (quoted || !text.iter().any(u8::is_ascii_whitespace)) && !value_is_visible(text))
        .then_some(value)
}

fn is_block_scalar(value: &[u8]) -> bool {
    matches!(value.first(), Some(b'|' | b'>'))
        && value[1..]
            .iter()
            .all(|byte| matches!(byte, b'-' | b'+') || byte.is_ascii_digit())
}

fn indent(bytes: &[u8], line: &Range<usize>) -> usize {
    bytes[line.clone()]
        .iter()
        .take_while(|byte| matches!(byte, b' ' | b'\t'))
        .count()
}

fn block_scalar(
    bytes: &[u8],
    following: &[(u32, Range<usize>)],
    key_indent: usize,
) -> Option<(Range<usize>, u32)> {
    let mut block: Option<(Range<usize>, u32)> = None;
    for (number, line) in following {
        let mut content = line.clone();
        trim_range(bytes, &mut content);
        if content.is_empty() {
            continue;
        }
        if indent(bytes, line) <= key_indent {
            break;
        }
        match block.as_mut() {
            Some((range, _)) => range.end = content.end,
            None => block = Some((content, *number)),
        }
    }
    block
}

fn open_quote_close(bytes: &[u8], value: &Range<usize>) -> Option<usize> {
    let quote = *bytes
        .get(value.start)
        .filter(|byte| matches!(byte, b'"' | b'\''))?;
    if unescaped(bytes, value.start + 1, value.end, quote).is_some() {
        return None;
    }
    Some(unescaped(bytes, value.end, bytes.len(), quote).map_or(bytes.len(), |at| at + 1))
}

fn netrc_masks(
    rule_id: &str,
    bytes: &[u8],
    line: Range<usize>,
    number: u32,
    masks: &mut Vec<MaskSpan>,
) -> bool {
    let mut words = Vec::new();
    let mut at = line.start;
    while at < line.end {
        while at < line.end && bytes[at].is_ascii_whitespace() {
            at += 1;
        }
        let start = at;
        while at < line.end && !bytes[at].is_ascii_whitespace() {
            at += 1;
        }
        if start < at {
            words.push(start..at);
        }
    }
    let is_netrc = words.first().is_some_and(|first| {
        matches!(
            &bytes[first.clone()],
            b"machine" | b"default" | b"login" | b"password" | b"account"
        )
    });
    if !is_netrc {
        return false;
    }
    for pair in words.windows(2) {
        if matches!(&bytes[pair[0].clone()], b"login" | b"password" | b"account")
            && !value_is_visible(&bytes[pair[1].clone()])
        {
            let mut mask = value_mask(bytes, pair[1].clone(), rule_id, number);
            mask.key_name = name_of(&bytes[pair[0].clone()]);
            masks.push(mask);
        }
    }
    true
}

pub(super) fn trim_quotes(bytes: &[u8]) -> &[u8] {
    let start = bytes.iter().position(|byte| !is_quote(*byte)).unwrap_or(0);
    let end = bytes
        .iter()
        .rposition(|byte| !is_quote(*byte))
        .map_or(start, |at| at + 1);
    &bytes[start..end]
}

pub(super) fn trim_range(bytes: &[u8], range: &mut Range<usize>) {
    while range.start < range.end && bytes[range.start].is_ascii_whitespace() {
        range.start += 1;
    }
    while range.end > range.start && bytes[range.end - 1].is_ascii_whitespace() {
        range.end -= 1;
    }
}

fn key_material_masks(rule_id: &str, bytes: &[u8]) -> Vec<MaskSpan> {
    let mut masks: Vec<MaskSpan> = Vec::new();
    for (number, line) in lines(bytes) {
        let text = &bytes[line.clone()];
        if text.trim_ascii().is_empty() || text.trim_ascii_start().starts_with(b"-----") {
            continue;
        }
        match masks.last_mut() {
            Some(last)
                if bytes[last.end..line.start]
                    .iter()
                    .all(|b| b.is_ascii_whitespace()) =>
            {
                last.end = line.end;
            }
            _ => masks.push(MaskSpan {
                start: line.start,
                end: line.end,
                rule_id: rule_id.to_string(),
                line: number,
                key_name: None,
                shape: String::new(),
                finding_id: None,
                plain_setting: false,
            }),
        }
    }
    for mask in &mut masks {
        mask.shape = describe_secret_shape(&bytes[mask.start..mask.end], rule_id);
    }
    masks
}

pub(super) fn value_is_visible(value: &[u8]) -> bool {
    let unquoted = trim_quotes(value);
    unquoted.is_empty()
        || unquoted
            .iter()
            .all(|byte| matches!(byte, b'{' | b'}' | b'[' | b']' | b'|' | b'>' | b'-'))
        || matches!(unquoted, b"true" | b"false" | b"null" | b"~")
        || super::is_placeholder(unquoted)
        || is_template_or_reference(unquoted)
        || is_angle_fill_in(unquoted)
        || is_repetitive(unquoted)
}

fn is_angle_fill_in(value: &[u8]) -> bool {
    if !value.starts_with(b"<") || !value.ends_with(b">") {
        return false;
    }
    let interior = value
        .iter()
        .position(|byte| *byte != b'<')
        .zip(value.iter().rposition(|byte| *byte != b'>'))
        .map_or(&value[..0], |(start, end)| {
            value.get(start..=end).unwrap_or(&value[..0])
        });
    !interior.is_empty()
        && (interior.iter().any(u8::is_ascii_whitespace)
            || !interior.iter().any(u8::is_ascii_digit)
            || super::is_placeholder(interior))
}

fn value_repeats_key(bytes: &[u8], value: &Range<usize>) -> bool {
    key_before(bytes, value.start)
        .is_some_and(|key| bytes[key].eq_ignore_ascii_case(trim_quotes(&bytes[value.clone()])))
}

fn is_template_or_reference(value: &[u8]) -> bool {
    let name = |bytes: &[u8]| {
        !bytes.is_empty()
            && bytes
                .iter()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b' '))
    };
    let single = |open: &[u8], close: &[u8]| {
        value.len() > open.len() + close.len()
            && value.starts_with(open)
            && value.ends_with(close)
            && name(&value[open.len()..value.len() - close.len()])
    };
    single(b"${", b"}")
        || single(b"{{", b"}}")
        || single(b"%(", b")s")
        || (value.starts_with(b"$") && name(&value[1..]))
}

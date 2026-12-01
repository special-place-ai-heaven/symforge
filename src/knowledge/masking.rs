use std::ops::Range;
use std::path::Path;

use super::secret_dismissals;
use super::{
    INDETERMINATE_RULE_ID, SecretSpansScan, describe_secret_shape, scan_secret_spans,
    sensitive_path_rule, sensitive_path_rule_at,
};

pub const MASK_BYTE: u8 = b'*';

const PRIVATE_KEY_RULE_ID: &str = "secret.private-key-envelope";
const URI_CREDENTIALS_RULE_ID: &str = "secret.uri-credentials";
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
}

pub fn compute_masks(root: Option<&Path>, relative_path: &str, bytes: &[u8]) -> Vec<MaskSpan> {
    let name_rule = match root {
        Some(root) => sensitive_path_rule_at(relative_path, &root.join(relative_path)),
        None => sensitive_path_rule(relative_path),
    };
    if let Some(rule_id) = name_rule {
        return name_rule_masks(rule_id, bytes);
    }
    let spans = match scan_secret_spans(relative_path, bytes) {
        SecretSpansScan::Spans(spans) => spans,
        SecretSpansScan::Indeterminate { .. } => return whole_file_mask(bytes),
    };
    if spans.is_empty() {
        return Vec::new();
    }
    let records = match root.map(secret_dismissals::load_dismissals) {
        Some(Ok(records)) => records,
        _ => Vec::new(),
    };
    let masks = spans
        .into_iter()
        .filter(|span| {
            !secret_dismissals::rule_is_dismissable(span.rule_id)
                || !secret_dismissals::line_bytes_at(bytes, span.line_start).is_some_and(|line| {
                    secret_dismissals::is_dismissed(
                        &records,
                        relative_path,
                        span.rule_id,
                        &secret_dismissals::line_content_digest(line),
                    )
                })
        })
        .map(|span| {
            let range =
                widen_to_value_bounds(bytes, span.value_start..span.value_end, span.rule_id);
            MaskSpan {
                finding_id: Some(super::secret_remediation::mint_finding_id(
                    relative_path,
                    span.rule_id,
                    span.line_start,
                    span.line_end,
                    &span.shape,
                )),
                ..value_mask(bytes, range, span.rule_id, span.line_start)
            }
        })
        .collect();
    merge(masks)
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
            }
        })
        .collect();
    if masks.is_empty() {
        return None;
    }
    String::from_utf8(apply_masks(bytes, &merge(masks))).ok()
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
    let end = match opener {
        Some(quote @ (b'"' | b'\'' | b'`')) => {
            unescaped(bytes, capture.end.max(start), line_end, quote).unwrap_or(line_end)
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

fn is_quote(byte: u8) -> bool {
    matches!(byte, b'"' | b'\'' | b'`')
}

fn is_left_delimiter(byte: u8) -> bool {
    byte.is_ascii_whitespace()
        || is_quote(byte)
        || matches!(byte, b'=' | b':' | b',' | b'(' | b'[' | b'{' | b'<' | b'>')
}

fn unescaped(bytes: &[u8], from: usize, to: usize, quote: u8) -> Option<usize> {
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
    let key = key_before(bytes, range.start);
    let key_name = key.clone().and_then(|key| name_of(&bytes[key]));
    let start = match key {
        Some(key) if key_name.is_none() && !looks_like_name(&bytes[key.clone()]) => key.start,
        _ => range.start,
    };
    MaskSpan {
        start,
        end: range.end,
        rule_id: rule_id.to_string(),
        line,
        key_name,
        shape,
        finding_id: None,
    }
}

fn key_before(bytes: &[u8], value_start: usize) -> Option<Range<usize>> {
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
            && !matches!(byte, b'{' | b',' | b'(' | b'[' | b';')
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

fn merge(mut masks: Vec<MaskSpan>) -> Vec<MaskSpan> {
    masks.sort_by_key(|mask| (mask.start, mask.end));
    let mut merged: Vec<MaskSpan> = Vec::with_capacity(masks.len());
    for mask in masks {
        match merged.last_mut() {
            Some(last) if mask.start <= last.end => last.end = last.end.max(mask.end),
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
    let mut masks = Vec::new();
    for (number, line) in lines(bytes) {
        let text = &bytes[line.clone()];
        let trimmed = text.trim_ascii_start();
        if trimmed.is_empty() || trimmed.starts_with(b"#") || trimmed.starts_with(b";") {
            continue;
        }
        if netrc && netrc_masks(rule_id, bytes, line.clone(), number, &mut masks) {
            continue;
        }
        let Some(separator) = text.iter().position(|byte| matches!(byte, b'=' | b':')) else {
            continue;
        };
        let mut value = line.start + separator + 1..line.end;
        trim_range(bytes, &mut value);
        if bytes[value.clone()].ends_with(b",") {
            value.end -= 1;
            trim_range(bytes, &mut value);
        }
        if value_is_visible(&bytes[value.clone()]) {
            continue;
        }
        masks.push(value_mask(bytes, value, rule_id, number));
    }
    merge(masks)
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

fn trim_quotes(bytes: &[u8]) -> &[u8] {
    let start = bytes.iter().position(|byte| !is_quote(*byte)).unwrap_or(0);
    let end = bytes
        .iter()
        .rposition(|byte| !is_quote(*byte))
        .map_or(start, |at| at + 1);
    &bytes[start..end]
}

fn trim_range(bytes: &[u8], range: &mut Range<usize>) {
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
            }),
        }
    }
    for mask in &mut masks {
        mask.shape = describe_secret_shape(&bytes[mask.start..mask.end], rule_id);
    }
    masks
}

fn value_is_visible(value: &[u8]) -> bool {
    let unquoted = trim_quotes(value);
    unquoted.is_empty()
        || unquoted
            .iter()
            .all(|byte| matches!(byte, b'{' | b'}' | b'[' | b']' | b'|' | b'>' | b'-'))
        || matches!(unquoted, b"true" | b"false" | b"null" | b"~")
        || super::is_placeholder(unquoted)
        || is_template_or_reference(unquoted)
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

const MASK_CONTEXT_BYTES: usize = 16;
const LOOSE_RUN_MIN_BYTES: usize = 4;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MaskedRunRefusal {
    pub new_line: u32,
    pub mask_line: u32,
    pub key_name: Option<String>,
    pub shape: String,
    pub copied: bool,
}

impl MaskedRunRefusal {
    pub fn render(&self, relative_path: &str) -> String {
        let key = self
            .key_name
            .as_deref()
            .map_or(String::new(), |key| format!(" {key}"));
        let what = if self.copied {
            "copies the masked secret value"
        } else {
            "holds part of a masked secret value, or a masked value away from the text that came before it"
        };
        format!(
            "{relative_path}:{}: the new text {what}{key} from line {} ({}). A run of '*' that \
             masks a secret is written back as the real value only when the whole run and the \
             {MASK_CONTEXT_BYTES} characters before it are kept unchanged, once. Keep that run \
             and the text before it exactly as served, or replace the whole run with new text, \
             for example an environment variable lookup. Nothing was written.",
            self.new_line, self.mask_line, self.shape
        )
    }
}

pub fn masked_image_eq(
    root: Option<&Path>,
    relative_path: &str,
    real: &[u8],
    candidate: &[u8],
) -> bool {
    real.len() == candidate.len()
        && mask_text(root, relative_path, real.to_vec()).as_slice() == candidate
}

pub fn restore_masked_runs(
    current: &[u8],
    masks: &[MaskSpan],
    new: &[u8],
) -> Result<Option<Vec<u8>>, MaskedRunRefusal> {
    let masked = apply_masks(current, masks);
    let mut out = new.to_vec();
    let mut restored = false;
    let mut ordered: Vec<&MaskSpan> = masks.iter().collect();
    ordered.sort_by_key(|mask| std::cmp::Reverse(mask.start));
    for mask in ordered {
        let context_start = mask.start.saturating_sub(MASK_CONTEXT_BYTES);
        let needle = &masked[context_start..mask.end];
        let real = &current[mask.start..mask.end];
        let offset = mask.start - context_start;
        let found = occurrences(&out, needle);
        if found.len() > occurrences(&masked, needle).len() {
            return Err(refusal(&out, found[found.len() - 1] + offset, mask, true));
        }
        for at in found {
            out[at + offset..at + needle.len()].copy_from_slice(real);
            restored = true;
        }
    }
    if let Some(at) = loose_run(current, &out)
        && let Some(mask) = masks.iter().min_by_key(|mask| mask.start.abs_diff(at))
    {
        return Err(refusal(&out, at, mask, false));
    }
    Ok(restored.then_some(out))
}

fn refusal(text: &[u8], at: usize, mask: &MaskSpan, copied: bool) -> MaskedRunRefusal {
    let line = text[..at.min(text.len())]
        .iter()
        .filter(|byte| **byte == b'\n')
        .count()
        .saturating_add(1);
    MaskedRunRefusal {
        new_line: u32::try_from(line).unwrap_or(u32::MAX),
        mask_line: mask.line,
        key_name: mask.key_name.clone(),
        shape: mask.shape.clone(),
        copied,
    }
}

fn occurrences(haystack: &[u8], needle: &[u8]) -> Vec<usize> {
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(at) = find(haystack, needle, from) {
        found.push(at);
        from = at + needle.len().max(1);
    }
    found
}

fn star_runs(bytes: &[u8]) -> Vec<(usize, usize)> {
    let mut runs = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] != MASK_BYTE {
            at += 1;
            continue;
        }
        let start = at;
        while at < bytes.len() && bytes[at] == MASK_BYTE {
            at += 1;
        }
        if at - start >= LOOSE_RUN_MIN_BYTES {
            runs.push((start, at - start));
        }
    }
    runs
}

fn loose_run(current: &[u8], out: &[u8]) -> Option<usize> {
    let mut before: std::collections::HashMap<usize, usize> = std::collections::HashMap::new();
    for (_, len) in star_runs(current) {
        *before.entry(len).or_default() += 1;
    }
    star_runs(out)
        .into_iter()
        .find_map(|(start, len)| match before.get_mut(&len) {
            Some(left) if *left > 0 => {
                *left -= 1;
                None
            }
            _ => Some(start),
        })
}

fn counted(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

pub fn secrets_headline<'a>(files: impl Iterator<Item = &'a [MaskSpan]>) -> Option<String> {
    let (mut with_values, mut values, mut unscanned) = (0_usize, 0_usize, 0_usize);
    for masks in files {
        if masks
            .iter()
            .any(|mask| mask.rule_id == INDETERMINATE_RULE_ID)
        {
            unscanned += 1;
        } else if !masks.is_empty() {
            with_values += 1;
            values += masks.len();
        }
    }
    let mut lines = Vec::new();
    if with_values > 0 {
        lines.push(format!(
            "WARNING: hardcoded secret values in {} ({}). Every answer shows each value as '*' \
             of the same length and edits write the real value back. List them with \
             secret_findings() and move them out of the code.",
            counted(with_values, "file", "files"),
            counted(values, "value", "values"),
        ));
    }
    if unscanned > 0 {
        lines.push(format!(
            "WARNING: the secret detector failed on {}; their whole content is shown as '*'. \
             List them with secret_findings().",
            counted(unscanned, "file", "files"),
        ));
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

pub fn with_secrets_headline(headline: Option<String>, body: String) -> String {
    match headline {
        Some(headline) => format!("{headline}\n{body}"),
        None => body,
    }
}

pub fn line_span_note(masks: &[MaskSpan], line: u32) -> Option<String> {
    masks
        .iter()
        .find(|mask| mask.line == line)
        .map(|mask| match &mask.key_name {
            Some(key) => format!("[masked secret {key}: {}]", mask.shape),
            None => format!("[masked secret: {}]", mask.shape),
        })
}

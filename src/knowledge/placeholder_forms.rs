use super::{ANGLE_PLACEHOLDER_LINE_BOUND, is_placeholder_only_expression};

const REDACTION_WORDS: [&str; 11] = [
    "hidden",
    "redacted",
    "removed",
    "masked",
    "withheld",
    "omitted",
    "filtered",
    "scrubbed",
    "elided",
    "censored",
    "sanitized",
];
const REDACTION_MARKER_MAX_WORDS: usize = 12;
const REDACTION_MARKER_MAX_WORD_LEN: usize = 16;
const FILL_IN_PREFIX_MAX_SEGMENTS: usize = 2;
const FILL_IN_PREFIX_MAX_SEGMENT_LEN: usize = 8;
const FILL_IN_MAX_WORDS: usize = 6;

pub(super) fn is_redaction_marker(value: &str) -> bool {
    let interior = match value
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
    {
        Some(interior) => interior,
        None if value.len() > 1 && value.starts_with('*') && value.ends_with('*') => {
            value.trim_matches('*')
        }
        None => return false,
    };
    if !interior.bytes().all(|byte| {
        byte.is_ascii_alphabetic() || matches!(byte, b' ' | b'_' | b'-' | b':' | b',' | b'.')
    }) {
        return false;
    }
    let words = || {
        interior
            .split(|character: char| !character.is_ascii_alphabetic())
            .filter(|word| !word.is_empty())
    };
    (1..=REDACTION_MARKER_MAX_WORDS).contains(&words().count())
        && words().all(|word| word.len() <= REDACTION_MARKER_MAX_WORD_LEN && is_one_case_word(word))
        && words().any(|word| {
            REDACTION_WORDS
                .iter()
                .any(|redaction| word.eq_ignore_ascii_case(redaction))
        })
}

pub(super) fn is_prefixed_fill_in(value: &str) -> bool {
    let segments: Vec<&str> = value.split(['_', '-']).collect();
    let Some(marker) = segments
        .iter()
        .position(|segment| segment.eq_ignore_ascii_case("your"))
    else {
        return false;
    };
    let (prefix, words) = (&segments[..marker], &segments[marker + 1..]);
    (1..=FILL_IN_PREFIX_MAX_SEGMENTS).contains(&prefix.len())
        && prefix.iter().all(|segment| {
            (1..=FILL_IN_PREFIX_MAX_SEGMENT_LEN).contains(&segment.len())
                && segment.bytes().all(|byte| byte.is_ascii_alphanumeric())
        })
        && (1..=FILL_IN_MAX_WORDS).contains(&words.len())
        && words.iter().all(|word| {
            (1..=REDACTION_MARKER_MAX_WORD_LEN).contains(&word.len())
                && word.bytes().all(|byte| byte.is_ascii_alphabetic())
                && is_one_case_word(word)
        })
}

pub(super) fn is_name_reference(value: &str) -> bool {
    if let Some(name) = value
        .strip_prefix("$(")
        .and_then(|rest| rest.strip_suffix(')'))
    {
        return is_one_case_identifier(name);
    }
    value.strip_prefix('$').is_some_and(|name| {
        name.len() >= 2
            && name.starts_with(|character: char| character.is_ascii_uppercase())
            && is_one_case_identifier(name)
    })
}

pub(super) fn cut_expansion_is_placeholder(bytes: &[u8], value: std::ops::Range<usize>) -> bool {
    let Some(interior) = bytes[value.clone()].strip_prefix(b"${") else {
        return false;
    };
    let name = interior
        .iter()
        .take_while(|byte| byte.is_ascii_alphanumeric() || **byte == b'_')
        .count();
    let operator = &interior[name..];
    if name == 0
        || !(operator.starts_with(b":?") || operator.starts_with(b"?"))
        || operator.contains(&b'}')
    {
        return false;
    }
    let bound = bytes
        .len()
        .min(value.start.saturating_add(ANGLE_PLACEHOLDER_LINE_BOUND));
    let Some(close) = bytes.get(value.end..bound).and_then(|tail| {
        tail.iter()
            .position(|byte| matches!(byte, b'}' | b'{' | b'\n' | b'"' | b'\'' | b'`'))
    }) else {
        return false;
    };
    let close = value.end + close;
    if bytes[close] != b'}' {
        return false;
    }
    let mut rest = bytes[close + 1..]
        .iter()
        .take_while(|byte| **byte != b'\n')
        .peekable();
    if rest
        .peek()
        .is_some_and(|byte| matches!(byte, b'"' | b'\'' | b'`'))
    {
        rest.next();
    }
    rest.all(|byte| matches!(byte, b' ' | b'\t' | b'\r' | b';' | b',' | b')'))
        && std::str::from_utf8(&bytes[value.start..=close])
            .is_ok_and(|group| is_placeholder_only_expression(&group.to_ascii_lowercase()))
}

pub(super) fn uri_password_is_reference(userinfo: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(userinfo) else {
        return false;
    };
    if let Some(interior) = text
        .strip_prefix('<')
        .and_then(|rest| rest.strip_suffix('>'))
    {
        return interior.split(['_', '-']).all(|word| {
            !word.is_empty()
                && word.bytes().all(|byte| byte.is_ascii_alphabetic())
                && is_one_case_word(word)
        });
    }
    text.strip_prefix("${")
        .and_then(|rest| rest.strip_suffix('}'))
        .is_some_and(is_identifier)
        || is_name_reference(text)
}

fn is_one_case_word(word: &str) -> bool {
    let bytes = word.as_bytes();
    bytes.iter().all(u8::is_ascii_lowercase)
        || bytes.iter().all(u8::is_ascii_uppercase)
        || bytes.split_first().is_some_and(|(first, rest)| {
            first.is_ascii_uppercase() && rest.iter().all(u8::is_ascii_lowercase)
        })
}

fn is_identifier(name: &str) -> bool {
    name.starts_with(|character: char| character.is_ascii_alphabetic() || character == '_')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn is_one_case_identifier(name: &str) -> bool {
    is_identifier(name)
        && !(name.bytes().any(|byte| byte.is_ascii_uppercase())
            && name.bytes().any(|byte| byte.is_ascii_lowercase()))
}

use std::ops::Range;

use super::masking::{
    URI_CREDENTIALS_RULE_ID, is_quote, trim_quotes, trim_range, unescaped, value_is_visible,
};
use super::{AUTHORIZATION_RULE_ID, CONTEXT_ASSIGNMENT_RULE_ID};

const RANDOM_MIN_LEN: usize = 12;
const RANDOM_MIN_CLASSES: usize = 3;
const SHORT_RANDOM_MIN_LEN: usize = 8;
const ALL_CLASSES: usize = 4;
const ALTERNATING_MIN_LEN: usize = 8;
const ENTROPY_MIN_LEN: usize = 20;
const ENTROPY_MIN_BITS: f64 = 3.5;
const SEQUENCE_RUN: usize = 6;
const SWITCH_WORDS: &[&[u8]] = &[b"yes", b"no", b"on", b"off", b"enabled", b"disabled"];
const DICTIONARY_PASSWORDS: &[&[u8]] = &[b"pass", b"password", b"passwd", b"pw", b"pwd", b"secret"];
const SELF_NAMING_WORDS: &[&str] = &[
    "token",
    "secret",
    "password",
    "passwd",
    "pass",
    "pwd",
    "key",
    "apikey",
    "credential",
    "credentials",
    "auth",
];
const CODE_REFERENCE_PREFIXES: &[&str] = &[
    "os.environ",
    "os.getenv",
    "process.env",
    "import.meta.env",
    "Deno.env",
    "env(",
    "env::var",
    "std::env",
    "getenv(",
    "ENV[",
    "ENV.fetch",
    "System.getenv",
    "System.get_env",
    "Environment.GetEnvironmentVariable",
    "secrets.",
    "vars.",
    "config(",
    "settings.",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathClass {
    Source,
    Config,
    Test,
    Fixture,
    Example,
    Docs,
    I18n,
}

impl PathClass {
    pub fn holds_real_values(self) -> bool {
        matches!(self, Self::Source | Self::Config)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Source => "source",
            Self::Config => "config",
            Self::Test => "test",
            Self::Fixture => "fixture",
            Self::Example => "example",
            Self::Docs => "docs",
            Self::I18n => "i18n",
        }
    }
}

pub fn classify_finding_path(relative_path: &str) -> PathClass {
    let normalized = relative_path.replace('\\', "/").to_ascii_lowercase();
    let (dirs, basename) = normalized
        .rsplit_once('/')
        .unwrap_or(("", normalized.as_str()));
    let under = |names: &[&str]| dirs.split('/').any(|segment| names.contains(&segment));
    let stem = basename
        .split('.')
        .find(|part| !part.is_empty())
        .unwrap_or("");
    let extension = basename
        .rsplit_once('.')
        .map_or("", |(_, extension)| extension);
    if under(&[
        "fixture",
        "fixtures",
        "testdata",
        "__fixtures__",
        "__mocks__",
    ]) {
        PathClass::Fixture
    } else if super::is_test_path(&normalized)
        || under(&["spec", "bench", "benches", "benchmark", "benchmarks"])
        || runner_discovers_test(stem, extension)
    {
        PathClass::Test
    } else if under(&["example", "examples", "sample", "samples", "demo", "demos"])
        || basename.contains(".example")
        || basename.contains(".sample")
        || super::is_safe_template_basename(basename)
    {
        PathClass::Example
    } else if under(&["i18n", "l10n", "locale", "locales", "translations"])
        || (under(&["lang", "langs"])
            && matches!(
                extension,
                "json" | "yaml" | "yml" | "po" | "properties" | "strings"
            ))
        || matches!(extension, "po" | "pot")
    {
        PathClass::I18n
    } else if under(&["doc", "docs", "documentation"]) {
        PathClass::Docs
    } else if super::is_config_like_path(&normalized) {
        PathClass::Config
    } else if matches!(extension, "md" | "markdown" | "rst" | "adoc") {
        PathClass::Docs
    } else if matches!(
        extension,
        "toml" | "yaml" | "yml" | "json" | "ini" | "cfg" | "conf" | "env" | "properties" | "xml"
    ) {
        PathClass::Config
    } else {
        PathClass::Source
    }
}

fn runner_discovers_test(stem: &str, extension: &str) -> bool {
    let suffix = |suffixes: &[&str]| suffixes.iter().any(|suffix| stem.ends_with(suffix));
    match extension {
        "py" => stem.starts_with("test_") || suffix(&["_test"]),
        "go" | "exs" | "dart" => suffix(&["_test"]),
        "rs" => suffix(&["_test", "_tests"]),
        "rb" => suffix(&["_test", "_spec"]),
        "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" => suffix(&["_test", "_spec"]),
        _ => false,
    }
}

pub(super) fn kept_values(
    class: PathClass,
    dotenv_template: bool,
    rule_id: &str,
    bytes: &[u8],
    value: Range<usize>,
    key: Option<&str>,
) -> Vec<Range<usize>> {
    let value = shell_default(bytes, &value).unwrap_or(value);
    match rule_id {
        URI_CREDENTIALS_RULE_ID if !uri_credentials_are_real(bytes, value.clone()) => Vec::new(),
        CONTEXT_ASSIGNMENT_RULE_ID
            if dotenv_template
                && super::mask_report::names_credential(key)
                && !is_plain_setting(&bytes[value.clone()])
                && is_hunted_literal(trim_quotes(&bytes[value.clone()]), key) =>
        {
            vec![value]
        }
        _ if !class.holds_real_values() && is_generic_rule(rule_id) => Vec::new(),
        CONTEXT_ASSIGNMENT_RULE_ID | AUTHORIZATION_RULE_ID
            if value_looks_random(&bytes[value.clone()], key, is_string_literal(bytes, &value)) =>
        {
            vec![value]
        }
        CONTEXT_ASSIGNMENT_RULE_ID | AUTHORIZATION_RULE_ID => trailing_values(bytes, value)
            .into_iter()
            .filter(|later| value_looks_random(&bytes[later.clone()], key, true))
            .collect(),
        _ => vec![value],
    }
}

fn is_string_literal(bytes: &[u8], value: &Range<usize>) -> bool {
    let Some(open) = value.start.checked_sub(1) else {
        return false;
    };
    let quote = bytes[open];
    if !matches!(quote, b'"' | b'\'') || bytes.get(value.end) != Some(&quote) {
        return false;
    }
    let line_start = bytes[..open]
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |at| at + 1);
    let mut quotes_before = 0_usize;
    let mut at = line_start;
    while at < open {
        match bytes[at] {
            b'\\' => at += 1,
            byte if byte == quote => quotes_before += 1,
            _ => {}
        }
        at += 1;
    }
    quotes_before.is_multiple_of(2)
}

fn shell_default(bytes: &[u8], value: &Range<usize>) -> Option<Range<usize>> {
    let text = &bytes[value.clone()];
    let interior = text.strip_prefix(b"${")?.strip_suffix(b"}")?;
    let name = interior
        .iter()
        .position(|byte| !(byte.is_ascii_alphanumeric() || *byte == b'_'))?;
    let operator = match interior.get(name..name + 2)? {
        b":-" | b":=" => 2,
        [b'-' | b'=', _] => 1,
        _ => return None,
    };
    let mut default = value.start + 2 + name + operator..value.end - 1;
    trim_range(bytes, &mut default);
    (name > 0 && !default.is_empty()).then_some(default)
}

fn is_generic_rule(rule_id: &str) -> bool {
    matches!(rule_id, CONTEXT_ASSIGNMENT_RULE_ID | AUTHORIZATION_RULE_ID)
}

fn trailing_values(bytes: &[u8], value: Range<usize>) -> Vec<Range<usize>> {
    let from = value.end + usize::from(is_string_literal(bytes, &value));
    let end = from
        .saturating_add(super::CONTEXT_ASSIGNMENT_SCAN_BOUND)
        .min(bytes.len());
    let window = &bytes[from..end];
    let mut values = Vec::new();
    let mut depth = bytes[value]
        .iter()
        .map(|byte| match byte {
            b'(' | b'[' | b'{' => 1,
            b')' | b']' | b'}' => -1,
            _ => 0,
        })
        .sum::<i32>()
        .max(0);
    let mut at = 0;
    while at < window.len() {
        match window[at] {
            quote if is_quote(quote) => {
                let line_end = window[at..]
                    .iter()
                    .position(|byte| *byte == b'\n')
                    .map_or(window.len(), |offset| at + offset);
                if let Some(close) = unescaped(window, at + 1, line_end, quote) {
                    let literal = at + 1..close;
                    if !literal.is_empty()
                        && !window[literal.clone()]
                            .windows(3)
                            .any(|part| part == b"://")
                    {
                        values.push(from + literal.start..from + literal.end);
                    }
                    at = close;
                }
            }
            b';' => break,
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => {
                depth -= 1;
                if depth < 0 {
                    break;
                }
            }
            b'\n' if depth <= 0 && !super::line_break_continues_expression(window, at, true) => {
                break;
            }
            b'=' | b':' if is_assignment_separator(window, at) => break,
            _ => {}
        }
        at += 1;
    }
    values
}

fn is_assignment_separator(window: &[u8], at: usize) -> bool {
    let before = at.checked_sub(1).map(|index| window[index]);
    let after = window.get(at + 1).copied();
    match window[at] {
        b'=' => {
            !matches!(before, Some(b'=' | b'!' | b'<' | b'>' | b'?'))
                && !matches!(after, Some(b'=' | b'>'))
        }
        _ => before != Some(b':') && !matches!(after, Some(b':' | b'/')),
    }
}

pub(super) fn is_plain_setting(value: &[u8]) -> bool {
    let value = trim_quotes(value);
    let numeric = value.iter().any(u8::is_ascii_digit)
        && value
            .iter()
            .all(|byte| byte.is_ascii_digit() || *byte == b'.');
    let switch = SWITCH_WORDS
        .iter()
        .any(|word| value.eq_ignore_ascii_case(word));
    let plain_url = value
        .windows(3)
        .position(|part| part == b"://")
        .is_some_and(|at| {
            let rest = &value[at + 3..];
            let authority = rest.split(|byte| *byte == b'/').next().unwrap_or_default();
            !authority.contains(&b'@') && !rest.contains(&b'?')
        });
    numeric || switch || plain_url
}

pub(super) fn line_breaks(bytes: &[u8]) -> u32 {
    u32::try_from(bytes.iter().filter(|byte| **byte == b'\n').count()).unwrap_or(u32::MAX)
}

pub(super) fn is_hunted_literal(value: &[u8], key: Option<&str>) -> bool {
    !value_is_visible(value)
        && !DICTIONARY_PASSWORDS
            .iter()
            .any(|word| value.eq_ignore_ascii_case(word))
        && !has_sequence(value)
        && !names_itself(value)
        && !is_code_reference(value)
        && !key.is_some_and(|key| key.as_bytes().eq_ignore_ascii_case(value))
}

pub(super) fn value_looks_random(value: &[u8], key: Option<&str>, string_literal: bool) -> bool {
    let value = trim_quotes(value);
    if value_is_visible(value) {
        return false;
    }
    let literal = without_interpolations(value);
    let value = literal.as_slice();
    if value.len() < SHORT_RANDOM_MIN_LEN
        || is_code_reference(value)
        || has_sequence(value)
        || (!string_literal && is_code_call(value))
        || names_itself(value)
        || key.is_some_and(|key| key.as_bytes().eq_ignore_ascii_case(value))
    {
        return false;
    }
    let classes = [
        value.iter().any(u8::is_ascii_uppercase),
        value.iter().any(u8::is_ascii_lowercase),
        value.iter().any(u8::is_ascii_digit),
        value.iter().any(|byte| !byte.is_ascii_alphanumeric()),
    ]
    .into_iter()
    .filter(|present| *present)
    .count();
    let entropic = value.len() >= ENTROPY_MIN_LEN && shannon_bits(value) >= ENTROPY_MIN_BITS;
    if words(value).all(|word| word.iter().all(u8::is_ascii_alphabetic)) {
        return entropic;
    }
    classes == ALL_CLASSES
        || (value.len() >= RANDOM_MIN_LEN && classes >= RANDOM_MIN_CLASSES)
        || entropic
}

fn without_interpolations(value: &[u8]) -> Vec<u8> {
    let mut literal = Vec::with_capacity(value.len());
    let mut at = 0;
    while at < value.len() {
        let opener = [&b"${"[..], b"{{", b"#{"]
            .into_iter()
            .find(|opener| value[at..].starts_with(opener));
        let close = opener.and_then(|_| value[at..].iter().position(|byte| *byte == b'}'));
        match close {
            Some(close) => {
                at += close + 1;
                while value.get(at) == Some(&b'}') {
                    at += 1;
                }
            }
            None => {
                literal.push(value[at]);
                at += 1;
            }
        }
    }
    literal
}

pub(super) fn words(value: &[u8]) -> impl Iterator<Item = &[u8]> {
    value
        .split(|byte| !byte.is_ascii_alphanumeric())
        .filter(|segment| !segment.is_empty())
        .flat_map(|segment| {
            let mut start = 0;
            let mut parts = Vec::new();
            for at in 1..segment.len() {
                if segment[at - 1].is_ascii_lowercase() && segment[at].is_ascii_uppercase() {
                    parts.push(&segment[start..at]);
                    start = at;
                }
            }
            parts.push(&segment[start..]);
            parts
        })
}

fn shannon_bits(value: &[u8]) -> f64 {
    let mut counts = [0_u32; 256];
    for byte in value {
        counts[usize::from(*byte)] += 1;
    }
    let len = value.len() as f64;
    counts
        .iter()
        .filter(|count| **count > 0)
        .map(|count| {
            let share = f64::from(*count) / len;
            -share * share.log2()
        })
        .sum()
}

pub(super) fn is_patterned(value: &[u8]) -> bool {
    is_repetitive(value) || has_sequence(value)
}

pub(super) fn is_repetitive(value: &[u8]) -> bool {
    value.len() >= ALTERNATING_MIN_LEN
        && value
            .iter()
            .enumerate()
            .all(|(at, byte)| *byte == value[at % 2])
}

fn has_sequence(value: &[u8]) -> bool {
    let mut run = 1_usize;
    let mut step = 0_i16;
    let mut longest = usize::from(!value.is_empty());
    for pair in value.windows(2) {
        let delta = i16::from(pair[1]) - i16::from(pair[0]);
        run = match delta {
            1 | -1 if delta == step => run + 1,
            1 | -1 => 2,
            _ => 1,
        };
        step = delta;
        longest = longest.max(run);
    }
    longest >= SEQUENCE_RUN
}

fn names_itself(value: &[u8]) -> bool {
    words(value)
        .all(|word| word.iter().all(u8::is_ascii_alphabetic) || word.iter().all(u8::is_ascii_digit))
        && words(value).any(|word| {
            SELF_NAMING_WORDS
                .iter()
                .any(|name| word.eq_ignore_ascii_case(name.as_bytes()))
        })
}

fn is_code_call(value: &[u8]) -> bool {
    value.windows(2).any(|pair| {
        pair == b"::"
            || (pair[1] == b'('
                && (pair[0].is_ascii_alphanumeric() || matches!(pair[0], b'_' | b'>')))
            || (pair[1] == b'<' && pair[0].is_ascii_alphanumeric())
    })
}

fn is_code_reference(value: &[u8]) -> bool {
    CODE_REFERENCE_PREFIXES
        .iter()
        .any(|prefix| value.starts_with(prefix.as_bytes()))
}

fn uri_credentials_are_real(bytes: &[u8], password: Range<usize>) -> bool {
    let rest = bytes.get(password.end + 1..).unwrap_or_default();
    let host_len = if rest.starts_with(b"[") {
        rest.iter()
            .position(|byte| *byte == b']')
            .map_or(rest.len(), |at| at + 1)
    } else {
        rest.iter()
            .position(|byte| {
                byte.is_ascii_whitespace()
                    || matches!(
                        byte,
                        b'/' | b':' | b'?' | b'#' | b'"' | b'\'' | b'`' | b')' | b']' | b',' | b';'
                    )
            })
            .unwrap_or(rest.len())
    };
    let host = String::from_utf8_lossy(&rest[..host_len]).to_ascii_lowercase();
    let password = &bytes[password];
    !value_is_visible(password)
        && !DICTIONARY_PASSWORDS
            .iter()
            .any(|word| password.eq_ignore_ascii_case(word))
        && !host_is_local_or_reserved(&host)
}

fn host_is_local_or_reserved(host: &str) -> bool {
    let host = host.trim_end_matches('.');
    host.is_empty()
        || matches!(host, "localhost" | "[::1]" | "0.0.0.0")
        || host.starts_with("127.")
        || value_is_visible(host.as_bytes())
        || ["example.com", "example.org", "example.net"]
            .iter()
            .any(|domain| host == *domain || host.ends_with(&format!(".{domain}")))
        || (host.ends_with(".local") && !host.ends_with(".cluster.local"))
        || [".localhost", ".example", ".test", ".invalid"]
            .iter()
            .any(|suffix| host.ends_with(suffix))
}

use super::INDETERMINATE_RULE_ID;
use super::mask_gate::words;
use super::masking::{MaskSpan, classify_finding_path};

const HEADLINE_EXAMPLES: usize = 3;
const HEADER_ROWS: usize = 5;
const FINDINGS_ROUTE: &str = "Full list: the secret_findings tool, secret_findings() through \
                              code_execute, or `symforge code run -c \"secret_findings()\"` in a \
                              shell.";
const CREDENTIAL_WORDS: &[&str] = &[
    "PASS",
    "PASSWORD",
    "PASSWD",
    "PASSPHRASE",
    "PWD",
    "SECRET",
    "SECRETS",
    "TOKEN",
    "TOKENS",
    "KEY",
    "KEYS",
    "APIKEY",
    "CREDENTIAL",
    "CREDENTIALS",
    "PRIVATE",
    "SALT",
    "SIGNATURE",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum MaskTier {
    Provider,
    Likely,
    Low,
}

impl MaskTier {
    pub const ALL: [Self; 3] = [Self::Provider, Self::Likely, Self::Low];

    pub fn label(self) -> &'static str {
        match self {
            Self::Provider => "provider",
            Self::Likely => "likely",
            Self::Low => "low",
        }
    }

    pub fn from_label(label: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|tier| tier.label() == label)
    }
}

pub(super) fn names_credential(key: Option<&str>) -> bool {
    key.is_some_and(|key| {
        words(key.as_bytes()).any(|part| {
            CREDENTIAL_WORDS
                .iter()
                .any(|word| part.eq_ignore_ascii_case(word.as_bytes()))
        })
    })
}

pub fn mask_tier(relative_path: &str, mask: &MaskSpan) -> MaskTier {
    if mask.rule_id == "secret.provider-token" {
        return MaskTier::Provider;
    }
    if mask.rule_id == super::provider_tokens::WEAK_AWS_RULE_ID
        || !classify_finding_path(relative_path).holds_real_values()
    {
        return MaskTier::Low;
    }
    if matches!(
        mask.rule_id.as_str(),
        "secret.private-key-envelope" | "path.private-key-material"
    ) {
        return MaskTier::Provider;
    }
    let names_credential = !mask.plain_setting && names_credential(mask.key_name.as_deref());
    if !mask.rule_id.starts_with("path.") || names_credential {
        MaskTier::Likely
    } else {
        MaskTier::Low
    }
}

fn counted(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

fn describe(path: &str, mask: &MaskSpan, line: u32) -> String {
    match &mask.key_name {
        Some(key) => format!("{path}:{line} {key} ({})", mask.shape),
        None => format!("{path}:{line} ({})", mask.shape),
    }
}

pub fn secrets_headline<'a>(
    files: impl Iterator<Item = (&'a str, &'a [MaskSpan])>,
) -> Option<String> {
    let mut unscanned = 0_usize;
    let mut tiers = [0_usize; 3];
    let mut top_files = std::collections::BTreeSet::new();
    let mut top: Vec<(MaskTier, &str, &MaskSpan)> = Vec::new();
    let mut aws_ids_outside_key_fields = Vec::new();
    for (path, masks) in files {
        if masks
            .iter()
            .any(|mask| mask.rule_id == INDETERMINATE_RULE_ID)
        {
            unscanned += 1;
            continue;
        }
        for mask in masks {
            if mask.rule_id == super::provider_tokens::WEAK_AWS_RULE_ID {
                aws_ids_outside_key_fields.push((path, mask));
                continue;
            }
            let tier = mask_tier(path, mask);
            tiers[tier as usize] += 1;
            if tier <= MaskTier::Likely {
                top_files.insert(path);
                top.push((tier, path, mask));
            }
        }
    }
    top.sort_by(|left, right| {
        (left.0, left.1, left.2.start).cmp(&(right.0, right.1, right.2.start))
    });
    let mut lines = Vec::new();
    if !top.is_empty() {
        let kinds = [
            (
                tiers[0],
                "provider token or private key",
                "provider tokens or private keys",
            ),
            (
                tiers[1],
                "password, token or key value",
                "password, token or key values",
            ),
        ]
        .into_iter()
        .filter(|(count, _, _)| *count > 0)
        .map(|(count, one, many)| counted(count, one, many))
        .collect::<Vec<_>>()
        .join(", ");
        let examples = top
            .iter()
            .take(HEADLINE_EXAMPLES)
            .map(|(_, path, mask)| describe(path, mask, mask.line))
            .collect::<Vec<_>>()
            .join("; ");
        lines.push(format!(
            "WARNING: hardcoded secret values in {} ({}): {kinds}. Every answer shows each value \
             as '*' of the same length and edits write the real value back. Most likely real \
             first: {examples}. {FINDINGS_ROUTE} Move them out of the code.",
            counted(top_files.len(), "file", "files"),
            counted(top.len(), "value", "values"),
        ));
    }
    if unscanned > 0 {
        lines.push(format!(
            "WARNING: the secret detector failed on {}; their whole content is shown as '*'. \
             {FINDINGS_ROUTE}",
            counted(unscanned, "file", "files"),
        ));
    }
    if !aws_ids_outside_key_fields.is_empty() {
        aws_ids_outside_key_fields.sort_unstable_by_key(|(path, mask)| (*path, mask.start));
        let examples = aws_ids_outside_key_fields
            .iter()
            .take(HEADLINE_EXAMPLES)
            .map(|(path, mask)| format!("{path}:{}", mask.line))
            .collect::<Vec<_>>()
            .join("; ");
        lines.push(format!(
            "WARNING: masked {} outside AWS access-key fields. Locations include {examples}. \
             {FINDINGS_ROUTE}",
            counted(
                aws_ids_outside_key_fields.len(),
                "AWS access key ID",
                "AWS access key IDs"
            ),
        ));
    }
    if tiers[2] > 0 && !lines.is_empty() {
        lines.push(format!(
            "Also shown as '*': {} less likely to be real (values on test, fixture, example, \
             docs or i18n paths, and values of files secret by name whose key names no password, \
             token or key or whose value is a number, a switch or a URL without a password). \
             secret_findings() lists them.",
            counted(tiers[2], "value", "values"),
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

pub(crate) fn line_span(content: &[u8], mask: &MaskSpan) -> (u32, u32) {
    let end = mask.end.min(content.len());
    let breaks = content[mask.start.min(end)..end]
        .iter()
        .filter(|byte| **byte == b'\n')
        .count();
    let breaks = u32::try_from(breaks).unwrap_or(u32::MAX);
    (mask.line, mask.line.saturating_add(breaks))
}

fn overlapping<'a>(
    content: &'a [u8],
    masks: &'a [MaskSpan],
    first: u32,
    last: u32,
) -> impl Iterator<Item = (&'a MaskSpan, u32)> + 'a {
    masks.iter().filter_map(move |mask| {
        let (start, end) = line_span(content, mask);
        (start <= last && end >= first).then_some((mask, start.max(first)))
    })
}

pub fn line_span_note(content: &[u8], masks: &[MaskSpan], line: u32) -> Option<String> {
    let notes: Vec<String> = overlapping(content, masks, line, line)
        .map(|(mask, _)| match &mask.key_name {
            Some(key) => format!("[masked secret {key}: {}]", mask.shape),
            None => format!("[masked secret: {}]", mask.shape),
        })
        .collect();
    (!notes.is_empty()).then(|| notes.join(" "))
}

pub fn masked_values_header(
    path: &str,
    content: &[u8],
    masks: &[MaskSpan],
    lines: Option<(u32, u32)>,
) -> Option<String> {
    let (first, last) = lines.unwrap_or((1, u32::MAX));
    header_listing(
        overlapping(content, masks, first, last)
            .map(|(mask, line)| describe(path, mask, line))
            .collect(),
    )
}

pub fn masked_values_header_for_lines<'a>(
    files: impl IntoIterator<Item = (&'a str, &'a [u8], &'a [MaskSpan], Vec<u32>)>,
) -> Option<String> {
    let mut seen = std::collections::HashSet::new();
    let mut shown: Vec<String> = Vec::new();
    for (path, content, masks, mut lines) in files {
        lines.sort_unstable();
        for line in lines {
            for (mask, line) in overlapping(content, masks, line, line) {
                if seen.insert((path, mask.start)) {
                    shown.push(describe(path, mask, line));
                }
            }
        }
    }
    header_listing(shown)
}

fn header_listing(shown: Vec<String>) -> Option<String> {
    if shown.is_empty() {
        return None;
    }
    let more = shown.len().saturating_sub(HEADER_ROWS);
    let mut listed = shown
        .into_iter()
        .take(HEADER_ROWS)
        .collect::<Vec<_>>()
        .join("; ");
    if more > 0 {
        listed.push_str(&format!("; {more} more (secret_findings lists them all)"));
    }
    Some(format!(
        "── masked secret values, shown as '*' of the same length; edits keep them: {listed} ──"
    ))
}

pub fn with_masked_values_header(header: Option<String>, body: String) -> String {
    match header {
        Some(header) => format!("{header}\n{body}"),
        None => body,
    }
}

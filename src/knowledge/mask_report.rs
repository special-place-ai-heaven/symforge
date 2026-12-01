use super::INDETERMINATE_RULE_ID;
use super::masking::{MaskSpan, is_example_or_docs_path};

const HEADLINE_EXAMPLES: usize = 3;
const HEADER_ROWS: usize = 5;
const CREDENTIAL_WORDS: &[&str] = &[
    "PASS",
    "PWD",
    "SECRET",
    "TOKEN",
    "KEY",
    "AUTH",
    "CREDENTIAL",
    "PRIVATE",
    "SALT",
    "SIGNATURE",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum MaskTier {
    ProviderOrPrivateKey,
    Credential,
    SecretByName,
    TestOrDocs,
}

impl MaskTier {
    pub const ALL: [Self; 4] = [
        Self::ProviderOrPrivateKey,
        Self::Credential,
        Self::SecretByName,
        Self::TestOrDocs,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::ProviderOrPrivateKey => "provider_or_private_key",
            Self::Credential => "credential",
            Self::SecretByName => "secret_by_name",
            Self::TestOrDocs => "test_or_docs",
        }
    }

    pub fn from_label(label: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|tier| tier.label() == label)
    }
}

pub fn mask_tier(relative_path: &str, mask: &MaskSpan) -> MaskTier {
    if matches!(
        mask.rule_id.as_str(),
        "secret.provider-token" | "secret.private-key-envelope" | "path.private-key-material"
    ) {
        return MaskTier::ProviderOrPrivateKey;
    }
    if is_example_or_docs_path(relative_path) {
        return MaskTier::TestOrDocs;
    }
    if !mask.rule_id.starts_with("path.") {
        return MaskTier::Credential;
    }
    let names_credential = mask.key_name.as_deref().is_some_and(|key| {
        let key = key.to_ascii_uppercase();
        CREDENTIAL_WORDS.iter().any(|word| key.contains(word))
    });
    if names_credential {
        MaskTier::Credential
    } else {
        MaskTier::SecretByName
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
    let mut tiers = [0_usize; 4];
    let mut top_files = std::collections::BTreeSet::new();
    let mut top: Vec<(MaskTier, &str, &MaskSpan)> = Vec::new();
    for (path, masks) in files {
        if masks
            .iter()
            .any(|mask| mask.rule_id == INDETERMINATE_RULE_ID)
        {
            unscanned += 1;
            continue;
        }
        for mask in masks {
            let tier = mask_tier(path, mask);
            tiers[tier as usize] += 1;
            if tier <= MaskTier::Credential {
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
             first: {examples}. Full list in code mode: secret_findings(). Move them out of the \
             code.",
            counted(top_files.len(), "file", "files"),
            counted(top.len(), "value", "values"),
        ));
    }
    let quiet = [
        (
            tiers[2],
            "other value in files secret by name",
            "other values in files secret by name",
        ),
        (
            tiers[3],
            "value in test, example or docs paths",
            "values in test, example or docs paths",
        ),
    ]
    .into_iter()
    .filter(|(count, _, _)| *count > 0)
    .map(|(count, one, many)| counted(count, one, many))
    .collect::<Vec<_>>();
    if !quiet.is_empty() {
        lines.push(format!("Also shown as '*': {}.", quiet.join(", ")));
    }
    if unscanned > 0 {
        lines.push(format!(
            "WARNING: the secret detector failed on {}; their whole content is shown as '*'. \
             Full list in code mode: secret_findings().",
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

fn line_span(content: &[u8], mask: &MaskSpan) -> (u32, u32) {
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
    let shown: Vec<String> = overlapping(content, masks, first, last)
        .map(|(mask, line)| describe(path, mask, line))
        .collect();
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
        listed.push_str(&format!("; {more} more"));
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

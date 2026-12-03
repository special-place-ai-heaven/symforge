const BASE62: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
const CHECKSUM_LEN: usize = 6;
pub(super) const WEAK_AWS_RULE_ID: &str = "secret.aws-access-key-id";
const GITHUB_CLASSIC_PREFIXES: [&[u8]; 5] = [b"ghp_", b"gho_", b"ghu_", b"ghs_", b"ghr_"];
const STRUCTURE_PREFIXES: [&[u8]; 9] = [
    b"github_pat_",
    b"sk_live_",
    b"rk_live_",
    b"AIza",
    b"xoxa-",
    b"xoxb-",
    b"xoxp-",
    b"xoxr-",
    b"xoxs-",
];

pub(super) const DEFINITIONS: &[(&[&[u8]], &str, usize)] = &[
    (&[b"gh"], r"gh[pousr]_[A-Za-z0-9]{36,}", 0),
    (
        &[b"github_pat_"],
        r"github_pat_[A-Za-z0-9]{22}_[A-Za-z0-9]{59}",
        0,
    ),
    (&[b"npm_"], r"\bnpm_[A-Za-z0-9]{36}\b", 0),
    (
        &[b"xox"],
        r"\bxox[abprs]-[0-9]{8,}-[0-9]{8,}(?:-[0-9]{8,})?-[A-Za-z0-9]{16,}",
        0,
    ),
    (&[b"_live_"], r"\b[rs]k_live_[A-Za-z0-9]{24,}", 0),
    (&[b"AIza"], r"AIza[0-9A-Za-z_-]{35}", 0),
    (
        &[b"AKIA", b"ASIA"],
        r#"[:=][ \t]*["']?((?:AKIA|ASIA)[A-Z2-7]{16})\b"#,
        1,
    ),
];

pub(super) fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFF_u32;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

pub(super) fn base62_checksum(body: &[u8]) -> [u8; CHECKSUM_LEN] {
    let mut value = crc32(body);
    let mut out = [b'0'; CHECKSUM_LEN];
    for slot in out.iter_mut().rev() {
        *slot = BASE62[(value % 62) as usize];
        value /= 62;
    }
    out
}

fn checksum_matches(body: &[u8]) -> bool {
    body.len() > CHECKSUM_LEN && {
        let (head, sum) = body.split_at(body.len() - CHECKSUM_LEN);
        base62_checksum(head) == sum
    }
}

fn aws_key_id(token: &[u8]) -> bool {
    token.starts_with(b"AKIA") || token.starts_with(b"ASIA")
}

pub(super) fn is_issued_shape(token: &[u8]) -> bool {
    if let Some(prefix) = GITHUB_CLASSIC_PREFIXES
        .iter()
        .find(|prefix| token.starts_with(prefix))
    {
        return checksum_matches(&token[prefix.len()..]);
    }
    if let Some(body) = token.strip_prefix(b"npm_") {
        return checksum_matches(body);
    }
    if aws_key_id(token) {
        return !super::contains_ascii_case_insensitive(token, b"EXAMPLE");
    }
    STRUCTURE_PREFIXES
        .iter()
        .find(|prefix| token.starts_with(prefix))
        .is_none_or(|prefix| !super::mask_gate::is_patterned(&token[prefix.len()..]))
}

pub(super) fn issued_rule_id(token: &[u8], context: &[u8]) -> Option<&'static str> {
    if !is_issued_shape(token) {
        return None;
    }
    if aws_key_id(token) && !names_aws_access_key(context) {
        return Some(WEAK_AWS_RULE_ID);
    }
    Some(super::PROVIDER_TOKEN_RULE_ID)
}

fn names_aws_access_key(context: &[u8]) -> bool {
    let context = context.trim_ascii_end();
    let context = context
        .strip_suffix(b"\"")
        .or_else(|| context.strip_suffix(b"'"))
        .unwrap_or(context);
    let key = context
        .rsplit(|byte| !byte.is_ascii_alphanumeric() && !matches!(*byte, b'-' | b'_'))
        .next()
        .unwrap_or_default();
    [
        "AWS_ACCESS_KEY_ID",
        "AWS-ACCESS-KEY-ID",
        "AWSAccessKeyId",
        "ACCESS_KEY_ID",
        "ACCESS-KEY-ID",
        "AccessKeyId",
    ]
    .iter()
    .any(|expected| key.eq_ignore_ascii_case(expected.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masking_provider_checksum_matches_an_independent_vector() {
        let body = b"000000000000000000000000000000";
        assert_eq!(crc32(body), 2_011_552_642);
        assert_eq!(base62_checksum(body), *b"2C8GjS");
        for prefix in [b"ghp_", b"npm_"] {
            let token = [prefix.as_slice(), body, b"2C8GjS"].concat();
            assert!(is_issued_shape(&token));
        }
    }

    #[test]
    fn masking_provider_aws_key_ids_without_key_context_stay_masked_at_low_tier() {
        use super::super::masking::{
            MaskTier, compute_masks, mask_strict, mask_tier, secrets_headline,
        };

        for prefix in ["AKIA", "ASIA"] {
            let id = format!("{prefix}{}", "Z".repeat(16));
            for (name, expected) in [
                ("request_id", MaskTier::Low),
                ("OTHER_AWS_ACCESS_KEY_ID", MaskTier::Low),
                ("aws_access_key_id", MaskTier::Provider),
                ("\"AccessKeyId\"", MaskTier::Provider),
            ] {
                let text = format!("{name}: \"{id}\"");
                let masks = compute_masks(None, "src/settings.yaml", text.as_bytes());
                assert_eq!(masks.len(), 1);
                assert_eq!(mask_tier("src/settings.yaml", &masks[0]), expected);
                assert!(!mask_strict(&text).unwrap().contains(&id));
                let warning =
                    secrets_headline([("src/settings.yaml", masks.as_slice())].into_iter())
                        .expect("recognized provider keys must produce a secret warning");
                assert!(warning.contains("src/settings.yaml:1"));
                assert!(!warning.contains(&id));
                if expected == MaskTier::Low {
                    assert!(warning.contains("1 AWS access key ID"));
                }
            }
        }
    }

    #[test]
    fn weak_provider_warning_omits_secret_values_in_key_metadata() {
        use super::super::masking::{compute_masks, mask_strict, secrets_headline};

        let weak_id = format!("{}{}", "AKIA", "Z".repeat(16));
        let known_id = format!("{}{}", "ASIA", "Y".repeat(16));
        let text = format!("request_id: {weak_id}\nAccessKeyId: {known_id}\n");
        let path = "src/settings.yaml";
        let mut masks = compute_masks(None, path, text.as_bytes());
        assert_eq!(masks.len(), 2);
        assert_eq!(masks[0].rule_id, WEAK_AWS_RULE_ID);
        let masked = mask_strict(&text).unwrap();
        assert!(!masked.contains(&weak_id) && !masked.contains(&known_id));
        masks[0].key_name = Some(known_id.clone());

        let warning = secrets_headline([(path, masks.as_slice())].into_iter()).unwrap();
        assert!(warning.contains("src/settings.yaml:1"));
        assert!(
            !warning.contains(&weak_id) && !warning.contains(&known_id),
            "secret warning must omit credential values even when key metadata repeats one"
        );
    }
}

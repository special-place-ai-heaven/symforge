const BASE62: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
const CHECKSUM_LEN: usize = 6;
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
    if token.starts_with(b"AKIA") || token.starts_with(b"ASIA") {
        return !super::contains_ascii_case_insensitive(token, b"EXAMPLE");
    }
    STRUCTURE_PREFIXES
        .iter()
        .find(|prefix| token.starts_with(prefix))
        .is_none_or(|prefix| !super::mask_gate::is_patterned(&token[prefix.len()..]))
}

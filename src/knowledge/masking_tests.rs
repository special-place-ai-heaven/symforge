use super::masking::*;
use super::{INDETERMINATE_RULE_ID, secret_dismissals};

fn synthetic(seed: u64, len: usize) -> String {
    const ALPHABET: &[u8] = b"Qm7XkR2vTz9WbN4pLs8HdJ3cYf6GhK5t";
    let mut state = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
    (0..len)
        .map(|index| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            ALPHABET[((state >> 33) as usize + index * 7) % ALPHABET.len()] as char
        })
        .collect()
}

fn crc32(bytes: &[u8]) -> u32 {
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

fn checksummed(prefix: &str, seed: u64) -> String {
    const DIGITS: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    let body = synthetic(seed, 30);
    let mut value = crc32(body.as_bytes());
    let mut sum = [b'0'; 6];
    for slot in sum.iter_mut().rev() {
        *slot = DIGITS[(value % 62) as usize];
        value /= 62;
    }
    format!("{prefix}{body}{}", String::from_utf8(sum.to_vec()).unwrap())
}

pub(crate) fn github_token(seed: u64) -> String {
    checksummed(&["g", "hp_"].concat(), seed)
}

fn broken_checksum(token: &str) -> String {
    let (head, last) = token.split_at(token.len() - 1);
    format!("{head}{}", if last == "0" { "1" } else { "0" })
}

fn tier(path: &str, text: &str) -> Vec<&'static str> {
    compute_masks(None, path, text.as_bytes())
        .iter()
        .map(|mask| mask_tier(path, mask).label())
        .collect()
}

fn pk() -> String {
    ["PRIVATE", " KEY"].concat()
}

fn pw() -> String {
    ["pass", "word"].concat()
}

fn masked(path: &str, text: &str) -> String {
    String::from_utf8(mask_text(None, path, text.as_bytes().to_vec())).unwrap()
}

fn assert_no_window(output: &str, value: &str) {
    for window in value.as_bytes().windows(4) {
        let window = std::str::from_utf8(window).unwrap();
        assert!(
            !output.contains(window),
            "window {window:?} leaked in {output}"
        );
    }
}

#[test]
fn value_past_the_rule_match_is_masked_whole() {
    let generic = format!("{}#{}", synthetic(1, 14), synthetic(2, 9));
    let text = format!("{}={generic} trailing\n", ["to", "ken"].concat());
    let out = masked("config/app.conf", &text);
    assert_eq!(
        out,
        format!(
            "{}={} trailing\n",
            ["to", "ken"].concat(),
            "*".repeat(generic.len())
        )
    );

    let tok = format!("{}-extra{}", github_token(3), synthetic(4, 4));
    let text = format!("value = \"{tok}\"\n");
    let out = masked("src/a.py", &text);
    assert_eq!(out, format!("value = \"{}\"\n", "*".repeat(tok.len())));

    let spaced = format!(
        "{} {} {}",
        synthetic(5, 8),
        synthetic(6, 8),
        synthetic(7, 8)
    );
    let text = format!("{} = \"{spaced}\"\n", pw());
    let out = masked("src/a.py", &text);
    assert_eq!(
        out,
        format!("{} = \"{}\"\n", pw(), "*".repeat(spaced.len()))
    );
}

#[test]
fn private_key_without_end_is_masked_to_end_of_file() {
    let body = synthetic(8, 64);
    let text = format!("-----BEGIN EC {}-----\n{body}\n{body}\n", pk());
    let out = masked("notes/k.txt", &text);
    assert_eq!(out.len(), text.len());
    assert_no_window(&out, &body);
    assert!(out.starts_with(&format!("-----BEGIN EC {}-----\n", pk())));
    assert_eq!(out.matches('\n').count(), text.matches('\n').count());
}

#[test]
fn key_file_masks_body_and_keeps_armor() {
    let body = synthetic(9, 48);
    let text = format!(
        "-----BEGIN OPENSSH {k}-----\n{body}\n{body}\n-----END OPENSSH {k}-----\n",
        k = pk()
    );
    let out = masked("home/id_ed25519", &text);
    assert_no_window(&out, &body);
    assert!(out.contains(&format!("-----END OPENSSH {}-----", pk())));
    assert_eq!(out.len(), text.len());
}

#[test]
fn secret_by_name_file_masks_values_and_keeps_placeholders() {
    let value = synthetic(10, 20);
    let text = format!(
        "# header\nREAL={value}\nEMPTY=\nTEMPLATE=${{OTHER}}\nPLACE=changeme\nQUOTED=\"{value}\"\n"
    );
    let out = masked("deploy/.env.production", &text);
    assert_no_window(&out, &value);
    assert!(out.contains("# header\n"));
    assert!(out.contains(&format!("REAL={}\n", "*".repeat(20))), "{out}");
    assert!(out.contains("EMPTY=\n"));
    assert!(out.contains("TEMPLATE=${OTHER}\n"));
    assert!(out.contains("PLACE=changeme\n"));
    let masks = compute_masks(None, "deploy/.env.production", text.as_bytes());
    assert_eq!(masks.len(), 2, "{masks:?}");
    assert_eq!(masks[0].key_name.as_deref(), Some("REAL"));
    assert_eq!(masks[0].line, 2);
    assert_eq!(masks[0].rule_id, "path.environment-credentials");
}

#[test]
fn netrc_masks_login_and_password_tokens() {
    let secret = synthetic(11, 18);
    let text = format!("machine host.internal login deploy password {secret}\n");
    let out = masked(".netrc", &text);
    assert_no_window(&out, &secret);
    assert!(
        out.starts_with("machine host.internal login ****** password "),
        "{out}"
    );
}

#[test]
fn value_shaped_key_side_is_masked_with_no_name() {
    let tok = github_token(12);
    let text = format!("{{\"{tok}\": \"x\"}}\n");
    let out = masked("data/k.json", &text);
    assert_no_window(&out, &tok);
    let masks = compute_masks(None, "data/k.json", text.as_bytes());
    assert!(
        masks.iter().all(|mask| mask.key_name.is_none()),
        "{masks:?}"
    );
}

#[test]
fn apply_keeps_length_and_line_breaks() {
    let bytes = b"ab\r\ncd\nef";
    let masks = [MaskSpan {
        start: 1,
        end: 8,
        rule_id: "r".into(),
        line: 1,
        key_name: None,
        shape: String::new(),
        finding_id: None,
        plain_setting: false,
    }];
    assert_eq!(apply_masks(bytes, &masks), b"a*\r\n**\n*f".to_vec());
}

#[test]
fn detector_failure_masks_whole_file_and_says_so() {
    let masks = whole_file_mask(b"line one\nline two\n");
    assert_eq!(masks.len(), 1);
    assert_eq!(masks[0].shape, DETECTOR_UNAVAILABLE_NOTE);
    assert_eq!(masks[0].rule_id, INDETERMINATE_RULE_ID);
    assert_eq!(
        apply_masks(b"line one\nline two\n", &masks),
        b"********\n********\n".to_vec()
    );
}

#[test]
fn dismissed_finding_is_not_masked_but_private_key_never_dismissable() {
    let root = tempfile::tempdir().unwrap();
    let value = synthetic(13, 26);
    let body = synthetic(14, 40);
    let text = format!(
        "{p} = \"{value}\"\n-----BEGIN RSA {k}-----\n{body}\n-----END RSA {k}-----\n",
        p = pw(),
        k = pk()
    );
    let line_digest = |line: u32| {
        secret_dismissals::line_content_digest(
            secret_dismissals::line_bytes_at(text.as_bytes(), line).unwrap(),
        )
    };
    let mut store = Vec::new();
    for (line, rule_id) in [
        (1, "secret.context-assignment"),
        (2, "secret.private-key-envelope"),
    ] {
        let bytes = secret_dismissals::upsert_dismissal_bytes(
            &store,
            secret_dismissals::DismissalRecord {
                path: "src/d.py".into(),
                line_digest: line_digest(line),
                rule_id: rule_id.into(),
                created_at: None,
                note: None,
            },
        )
        .unwrap();
        store = secret_dismissals::parse_dismissals_bytes(&bytes).unwrap();
        std::fs::create_dir_all(root.path().join(".symforge")).unwrap();
        std::fs::write(secret_dismissals::store_abs(root.path()), bytes).unwrap();
    }
    let out = String::from_utf8(mask_text(
        Some(root.path()),
        "src/d.py",
        text.as_bytes().to_vec(),
    ))
    .unwrap();
    assert!(
        out.contains(&value),
        "a dismissed finding stays visible: {out}"
    );
    assert_no_window(&out, &body);
}

#[test]
fn admitted_file_keeps_real_hash_and_serves_masked_bytes() {
    let value = synthetic(15, 30);
    let text = format!(
        "def f():\n    {k} = \"{value}\"\n    return {k}\n",
        k = ["api", "_key"].concat()
    );
    let file = crate::live_index::IndexedFile::from_admitted_bytes(
        None,
        "src/f.py",
        text.as_bytes().to_vec(),
        |bytes| crate::parsing::process_file("src/f.py", bytes, crate::domain::LanguageId::Python),
    );
    assert_eq!(file.content_hash, crate::hash::digest_hex(text.as_bytes()));
    assert_eq!(file.real_bytes(), text.as_bytes());
    assert_eq!(file.content.len(), text.len());
    assert_no_window(&String::from_utf8_lossy(&file.content), &value);
    let plain = crate::live_index::IndexedFile::from_admitted_bytes(
        None,
        "src/g.py",
        b"def g():\n    return 1\n".to_vec(),
        |bytes| crate::parsing::process_file("src/g.py", bytes, crate::domain::LanguageId::Python),
    );
    assert!(plain.secrets.is_none());
}

#[test]
fn strict_backstop_masks_provider_values_in_free_text() {
    let tok = github_token(16);
    let text = format!("Search for '{tok}' found 1 hit");
    let out = mask_strict(&text).expect("provider value masked");
    assert_eq!(out.len(), text.len());
    assert_no_window(&out, &tok);
    assert!(mask_strict("plain words with password = hunter").is_none());
}

fn write_fixture(seed: u64) -> (tempfile::TempDir, std::path::PathBuf, String, String) {
    let root = tempfile::tempdir().unwrap();
    let value = synthetic(seed, 28);
    let path = root.path().join("app.py");
    let key = ["api", "_key"].concat();
    std::fs::write(&path, format!("{key} = \"{value}\"\nx = 1\n")).unwrap();
    (root, path, key, value)
}

fn write(root: &std::path::Path, path: &std::path::Path, text: &str) -> std::io::Result<()> {
    crate::edit_safety::atomic_write::atomic_write_file(root, None, path, text.as_bytes())
        .map(|_| ())
}

#[test]
fn kept_masked_run_is_written_back_as_the_real_value() {
    let (root, path, key, value) = write_fixture(17);
    let stars = "*".repeat(28);
    write(root.path(), &path, &format!("{key} = \"{stars}\"\nx = 2\n"))
        .expect("a kept masked run is written back");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        format!("{key} = \"{value}\"\nx = 2\n")
    );
}

#[test]
fn kept_masked_run_moves_with_its_key_line() {
    let (root, path, key, value) = write_fixture(18);
    let stars = "*".repeat(28);
    write(root.path(), &path, &format!("x = 2\n{key} = \"{stars}\"\n"))
        .expect("a masked line moved whole keeps its value");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        format!("x = 2\n{key} = \"{value}\"\n")
    );
}

#[test]
fn partial_masked_run_is_refused_and_disk_is_unchanged() {
    let (root, path, key, value) = write_fixture(19);
    let original = std::fs::read_to_string(&path).unwrap();
    let cut = "*".repeat(20);
    let error = write(root.path(), &path, &format!("{key} = \"{cut}\"\nx = 2\n"))
        .expect_err("a cut masked run must never reach disk");
    let message = error.to_string();
    assert!(message.contains("app.py:1"), "{message}");
    assert!(message.contains(&key), "{message}");
    assert_no_window(&message, &value);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
}

#[test]
fn copied_masked_run_is_refused() {
    let (root, path, key, _value) = write_fixture(20);
    let original = std::fs::read_to_string(&path).unwrap();
    let line = format!("{key} = \"{}\"\n", "*".repeat(28));
    let error = write(root.path(), &path, &format!("{line}{line}x = 1\n"))
        .expect_err("a masked value is kept, never copied");
    assert!(error.to_string().contains("app.py:2"), "{error}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
}

#[test]
fn replaced_masked_value_is_written_as_given() {
    let (root, path, key, _value) = write_fixture(21);
    let text = format!("import os\n{key} = os.environ[\"X\"]\nx = 2\n");
    write(root.path(), &path, &text).expect("replacing the value is written as given");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
}

#[test]
fn guarded_write_accepts_the_masked_image_as_its_base() {
    use crate::edit_safety::atomic_write::{GuardedWriteOutcome, guarded_atomic_write_file};
    let (root, path, key, value) = write_fixture(22);
    let stars = "*".repeat(28);
    let image = |x: u32| format!("{key} = \"{stars}\"\nx = {x}\n");
    let outcome = guarded_atomic_write_file(
        root.path(),
        None,
        &path,
        image(1).as_bytes(),
        image(2).as_bytes(),
    )
    .unwrap();
    assert!(
        matches!(outcome, GuardedWriteOutcome::Written(_)),
        "the served masked image is the caller's real base"
    );
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        format!("{key} = \"{value}\"\nx = 2\n")
    );
    let outcome = guarded_atomic_write_file(
        root.path(),
        None,
        &path,
        image(1).as_bytes(),
        image(3).as_bytes(),
    )
    .unwrap();
    assert!(matches!(outcome, GuardedWriteOutcome::Rejected));
}

fn env_fixture(text: &str) -> (tempfile::TempDir, std::path::PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("deploy.env");
    std::fs::write(&path, text).unwrap();
    (root, path)
}

fn served(root: &std::path::Path, path: &std::path::Path) -> String {
    let relative = path
        .strip_prefix(root)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    String::from_utf8(mask_text(
        Some(root),
        &relative,
        std::fs::read(path).unwrap(),
    ))
    .unwrap()
}

#[test]
fn same_key_values_behind_the_same_text_each_keep_their_own_value() {
    let (first, second) = (synthetic(30, 20), synthetic(31, 20));
    let key = ["DB_PASS", "WORD"].concat();
    let text = format!("# services\n    {key}={first}\n# worker\n    {key}={second}\n");
    let (root, path) = env_fixture(&text);
    let image = served(root.path(), &path);
    assert_no_window(&image, &first);
    write(
        root.path(),
        &path,
        &image.replace("# worker", "# worker pool"),
    )
    .expect("an unrelated edit is written");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        text.replace("# worker", "# worker pool")
    );
}

#[test]
fn an_edit_beside_a_token_on_the_same_line_is_written() {
    let token = github_token(91);
    let text = format!("fn login() -> &'static str {{ \"{token}\" }}\n");
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("login.rs");
    std::fs::write(&path, &text).unwrap();
    let image = served(root.path(), &path);
    assert_no_window(&image, &token);

    let edited = image.replace("fn login", "pub fn login");
    let error = write(root.path(), &path, &edited.replacen("**", "*", 1))
        .expect_err("a cut value is still refused");
    assert_no_window(&error.to_string(), &token);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), text);

    write(root.path(), &path, &edited).expect("the token is whole on its line");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        text.replace("fn login", "pub fn login")
    );
}

#[test]
fn short_value_after_an_edited_line_is_kept() {
    let value = synthetic(32, 20);
    let text = format!("A={value}\nB=dev\n");
    let (root, path) = env_fixture(&text);
    let image = served(root.path(), &path);
    assert_eq!(image, format!("A={}\nB=***\n", "*".repeat(20)));
    write(root.path(), &path, "A=fresh-value-1\nB=***\n").expect("the edit is written");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "A=fresh-value-1\nB=dev\n"
    );
}

#[test]
fn renamed_key_keeps_its_masked_value() {
    let value = synthetic(33, 24);
    let key = ["API", "_KEY"].concat();
    let renamed = ["API", "_TOKEN"].concat();
    let text = format!("{key}={value}\nMODE=prod\n");
    let (root, path) = env_fixture(&text);
    let image = served(root.path(), &path);
    write(
        root.path(),
        &path,
        &image.replace("API_KEY=", "export API_TOKEN="),
    )
    .expect("a renamed key keeps its value");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        format!("export {renamed}={value}\nMODE=prod\n")
    );
}

#[test]
fn edit_on_the_previous_line_keeps_the_masked_value() {
    let value = synthetic(34, 24);
    let text = format!("# a\nK={value}\n");
    let (root, path) = env_fixture(&text);
    let image = served(root.path(), &path);
    write(root.path(), &path, &image.replace("# a", "# b"))
        .expect("an edit above a masked value is written");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        format!("# b\nK={value}\n")
    );
}

#[test]
fn dismissed_value_served_masked_survives_an_unrelated_edit() {
    use crate::edit_safety::atomic_write::{GuardedWriteOutcome, guarded_atomic_write_file};
    let (root, path, key, value) = write_fixture(35);
    let original = std::fs::read_to_string(&path).unwrap();
    let image = served(root.path(), &path);
    assert_no_window(&image, &value);
    let masks = compute_masks(Some(root.path()), "app.py", original.as_bytes());
    let bytes = secret_dismissals::upsert_dismissal_bytes(
        &[],
        secret_dismissals::DismissalRecord {
            path: "app.py".into(),
            line_digest: secret_dismissals::line_content_digest(
                secret_dismissals::line_bytes_at(original.as_bytes(), 1).unwrap(),
            ),
            rule_id: masks[0].rule_id.clone(),
            created_at: None,
            note: None,
        },
    )
    .unwrap();
    std::fs::create_dir_all(root.path().join(".symforge")).unwrap();
    std::fs::write(secret_dismissals::store_abs(root.path()), bytes).unwrap();
    assert!(compute_masks(Some(root.path()), "app.py", original.as_bytes()).is_empty());
    write(root.path(), &path, &image.replace("x = 1", "x = 2"))
        .expect("an edit away from the dismissed value is written");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        format!("{key} = \"{value}\"\nx = 2\n")
    );
    let outcome = guarded_atomic_write_file(
        root.path(),
        None,
        &path,
        image.replace("x = 1", "x = 2").as_bytes(),
        image.replace("x = 1", "x = 3").as_bytes(),
    )
    .unwrap();
    assert!(matches!(outcome, GuardedWriteOutcome::Written(_)));
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        format!("{key} = \"{value}\"\nx = 3\n")
    );
}

#[test]
fn multi_line_quoted_key_in_a_secret_by_name_file_is_masked_whole() {
    let (first, second) = (synthetic(36, 64), synthetic(37, 40));
    let text = format!(
        "PRIVATE_KEY=\"-----BEGIN RSA {k}-----\n{first}\n{second}\n-----END RSA {k}-----\"\nPORT=8080\n",
        k = pk()
    );
    let out = masked("deploy/.env", &text);
    assert_no_window(&out, &first);
    assert_no_window(&out, &second);
    assert_eq!(out.len(), text.len());
}

#[test]
fn cut_short_value_is_refused_with_line_and_column() {
    let (root, path) = env_fixture("A=first-value-12\nB=devx\n");
    let original = std::fs::read_to_string(&path).unwrap();
    let error = write(root.path(), &path, "A=**************\nB=**\n")
        .expect_err("a cut masked run never reaches disk");
    let message = error.to_string();
    assert!(message.contains("deploy.env:2:3:"), "{message}");
    assert!(message.contains(" B "), "{message}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
}

#[test]
fn new_literal_stars_away_from_masked_values_are_written() {
    let (root, path, key, value) = write_fixture(38);
    let image = served(root.path(), &path);
    let edited = image.replace("x = 1", "x = 1\n# ****** banner ******");
    write(root.path(), &path, &edited).expect("literal stars are ordinary text");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        format!("{key} = \"{value}\"\nx = 1\n# ****** banner ******\n")
    );
}

#[test]
fn generic_findings_ignored_in_test_fixture_example_docs_i18n_paths() {
    let value = synthetic(39, 24);
    let text = format!("{} = \"{value}\"\n", pw());
    assert_eq!(tier("src/settings.py", &text), ["likely"]);
    assert_eq!(tier("config/app.yaml", &text), ["likely"]);
    let bearer = format!(
        "{}: Bearer {}\n",
        ["Author", "ization"].concat(),
        synthetic(44, 32)
    );
    let uri = format!(
        "url = \"postgres://admin:{}@db.internal.corp/app\"\n",
        synthetic(45, 20)
    );
    for path in [
        "tests/test_settings.py",
        "tests/fixtures/conf.py",
        "fixtures/conf.yaml",
        "testdata/conf.yaml",
        "examples/client.py",
        "samples/client.py",
        "docs/setup.py",
        "docs/setup.md",
        "README.md",
        "notes/setup.rst",
        "notes/setup.adoc",
        "locales/app.po",
        "app/i18n/strings.py",
        "app/lang/en.json",
        "src/settings.test.py",
        "src/__tests__/settings.js",
        "app/bench/memory/dataset.ts",
    ] {
        for body in [&text, &bearer] {
            assert!(
                compute_masks(None, path, body.as_bytes()).is_empty(),
                "{path} lists a generic finding"
            );
        }
        assert_eq!(tier(path, &uri), ["low"], "{path}");
    }
    let provider = format!("value = \"{}\"\n", github_token(40));
    let key = format!(
        "-----BEGIN RSA {k}-----\n{}\n-----END RSA {k}-----\n",
        synthetic(46, 40),
        k = pk()
    );
    for path in [
        "docs/setup.md",
        "tests/fixtures/conf.py",
        "examples/a.py",
        "benches/data.rs",
    ] {
        assert_eq!(tier(path, &provider), ["provider"], "{path}");
        assert_eq!(tier(path, &key), ["low"], "{path}");
    }
    assert_eq!(tier("src/a.py", &provider), ["provider"]);
    assert_eq!(tier("src/a.py", &key), ["provider"]);
    let env = format!("{}={}\n", ["DB_PASS", "WORD"].concat(), synthetic(47, 20));
    assert_eq!(tier("tests/fixtures/.env", &env), ["low"]);
    assert_eq!(tier("deploy/.env", &env), ["likely"]);
    let masks = compute_masks(None, "docs/setup.md", provider.as_bytes());
    assert_eq!(masks.len(), 1);
    let headline = secrets_headline([("docs/setup.md", masks.as_slice())].into_iter())
        .expect("a checksum-valid token in docs heads the status");
    assert!(
        headline.starts_with(
            "WARNING: hardcoded secret values in 1 file (1 value): 1 provider token or private key."
        ),
        "{headline}"
    );
    let key_masks = compute_masks(None, "docs/setup.md", key.as_bytes());
    assert_eq!(
        secrets_headline([("docs/setup.md", key_masks.as_slice())].into_iter()),
        None
    );
}

#[test]
fn placeholders_never_masked_or_listed() {
    let key = pw();
    let upper = ["DB_PASS", "WORD"].concat();
    let same = ["Admin_Db_", "Pass", "word"].concat();
    for value in [
        "<<FILL_IN>>",
        "${DB_PASSWORD}",
        "{{ token }}",
        "changeme",
        "your-api-key-here",
        "REDACTED",
        "xxxxxxxxxxxxxxxxxxxxxxxx",
        "abababababababababababab",
        "",
    ] {
        for (path, text) in [
            ("src/settings.py", format!("{key} = \"{value}\"\n")),
            ("config/app.yaml", format!("{key}: \"{value}\"\n")),
            ("config/app.conf", format!("{key}={value}\n")),
            (".env", format!("{upper}={value}\n")),
        ] {
            let masks = compute_masks(None, path, text.as_bytes());
            assert!(masks.is_empty(), "{path} masks {value:?}: {masks:?}");
        }
    }
    for (path, text) in [
        ("src/settings.py", format!("{key} = os.environ[\"X\"]\n")),
        (
            "src/app.js",
            format!("const {key} = process.env.DB_ADMIN_PASSWORD_VALUE;\n"),
        ),
        ("config/app.conf", format!("{same} = \"{same}\"\n")),
        (".env", format!("{upper}={upper}\n")),
    ] {
        let masks = compute_masks(None, path, text.as_bytes());
        assert!(masks.is_empty(), "{path} masks a reference: {masks:?}");
    }
}

#[test]
fn randomness_gate() {
    let key = pw();
    let hex: String = (0..5)
        .map(|seed| format!("{:08x}", crc32(synthetic(55 + seed, 12).as_bytes())))
        .collect();
    for value in [
        "a".repeat(24),
        "Ab".repeat(12),
        ["ABCDEF", "-abcdef-", "123456"].concat(),
        ["Zq8r", "123456", "Lm3vTx"].concat(),
        synthetic(54, 11),
        ["a-long-", "literal-", "value"].concat(),
    ] {
        let text = format!("{key} = \"{value}\"\n");
        assert!(
            compute_masks(None, "src/settings.py", text.as_bytes()).is_empty(),
            "{value:?} is not random"
        );
    }
    for value in [synthetic(53, 24), hex] {
        let text = format!("{key} = \"{value}\"\n");
        assert_eq!(tier("src/settings.py", &text), ["likely"], "{value:?}");
    }
}

#[test]
fn code_and_word_shapes_are_not_random() {
    use super::mask_gate::value_looks_random;
    for value in [
        "useLoader<WidgetPayloadShape>(async",
        "Pick<SessionGrantRecord,",
        "{file.hasPasswordSet",
        "auth.passwordRequired",
        "`prefix-${SERVICE_NAME}-${regionName}`",
        "`claims:${slug}:${scope}`,",
        "Company-Name-Here",
    ] {
        assert!(
            !value_looks_random(value.as_bytes(), None, false),
            "{value}"
        );
    }
    for value in [
        synthetic(56, 16),
        format!("${{ALPHA}}{}${{OMEGA}}", synthetic(57, 20)),
    ] {
        assert!(value_looks_random(value.as_bytes(), None, false), "{value}");
    }
}

#[test]
fn github_token_checksum_decides_provider_tier() {
    assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    assert_eq!(super::provider_tokens::crc32(b"123456789"), 0xCBF4_3926);
    for token in [github_token(60), checksummed("npm_", 61)] {
        let text = format!("value = \"{token}\"\n");
        let masks = compute_masks(None, "src/a.py", text.as_bytes());
        assert_eq!(masks.len(), 1, "{masks:?}");
        assert_eq!(masks[0].rule_id, "secret.provider-token");
        assert_eq!(mask_tier("src/a.py", &masks[0]).label(), "provider");
        assert!(mask_strict(&text).is_some());

        let fake = broken_checksum(&token);
        let text = format!("value = \"{fake}\"\n");
        assert!(
            compute_masks(None, "src/a.py", text.as_bytes()).is_empty(),
            "a token whose checksum fails is not a provider token"
        );
        assert!(mask_strict(&text).is_none());
    }
}

#[test]
fn uri_password_masked_only_on_real_hosts() {
    let secret = synthetic(70, 20);
    let url = |password: &str, host: &str| {
        format!("url = \"{}admin:{password}@{host}/app\"\n", "postgres://")
    };
    assert_eq!(
        tier("src/db.py", &url(&secret, "db.internal.corp")),
        ["likely"]
    );
    for host in [
        "localhost",
        "127.0.0.1",
        "[::1]",
        "example.com",
        "api.example.org",
        "svc.test",
        "db.local",
        "shop.example",
    ] {
        assert!(
            compute_masks(None, "src/db.py", url(&secret, host).as_bytes()).is_empty(),
            "{host} is not a real host"
        );
    }
    for password in ["changeme", "${DB_PASS}", "<password>"] {
        assert!(
            compute_masks(
                None,
                "src/db.py",
                url(password, "db.internal.corp").as_bytes()
            )
            .is_empty(),
            "{password} is a placeholder"
        );
    }
}

#[test]
fn this_repo_has_no_likely_real_findings() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut counts = std::collections::BTreeMap::<(&str, String), usize>::new();
    let mut located = Vec::new();
    let mut scanned = 0_usize;
    for entry in ignore::WalkBuilder::new(root)
        .hidden(false)
        .build()
        .flatten()
    {
        let path = entry.path();
        if !entry.file_type().is_some_and(|kind| kind.is_file())
            || path.components().any(|part| part.as_os_str() == ".git")
        {
            continue;
        }
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        if crate::knowledge::exceeds_scan_limit(bytes.len()) || std::str::from_utf8(&bytes).is_err()
        {
            continue;
        }
        let relative = path
            .strip_prefix(root)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        scanned += 1;
        for mask in compute_masks(None, &relative, &bytes) {
            let label = mask_tier(&relative, &mask).label();
            if label != "low" {
                located.push(format!("{relative}:{} {} {label}", mask.line, mask.rule_id));
            }
            *counts.entry((label, mask.rule_id)).or_default() += 1;
        }
    }
    assert!(scanned > 500, "walked {scanned} files");
    assert!(
        located.is_empty(),
        "counts {counts:?}; likely-real rows: {located:#?}"
    );
}

#[test]
fn tiers_put_likely_real_values_first_and_headline_counts_only_them() {
    let tok = github_token(41);
    let provider = compute_masks(None, "src/a.py", format!("value = \"{tok}\"\n").as_bytes());
    let key = ["DB_PASS", "WORD"].concat();
    let env_text = format!("{key}={}\nPORT=8080\n", synthetic(42, 20));
    let env = compute_masks(None, ".env", env_text.as_bytes());
    assert_eq!(mask_tier("src/a.py", &provider[0]).label(), "provider");
    assert_eq!(mask_tier(".env", &env[0]).label(), "likely");
    assert_eq!(mask_tier(".env", &env[1]).label(), "low");
    let headline =
        secrets_headline([("src/a.py", provider.as_slice()), (".env", env.as_slice())].into_iter())
            .unwrap();
    assert!(
        headline.starts_with(
            "WARNING: hardcoded secret values in 2 files (2 values): 1 provider token or \
             private key, 1 password, token or key value."
        ),
        "{headline}"
    );
    assert!(headline.contains("first: src/a.py:1"), "{headline}");
    assert!(
        headline.contains("`symforge code run -c \"secret_findings()\"` in a shell"),
        "{headline}"
    );
    assert!(
        headline.contains(
            "Also shown as '*': 1 value less likely to be real (values on test, fixture, \
             example, docs or i18n paths, and values of files secret by name whose key names \
             no password, token or key or whose value is a number, a switch or a URL without a \
             password)"
        ),
        "{headline}"
    );
    assert_eq!(secrets_headline([(".env", &env[1..])].into_iter()), None);
}

#[test]
fn listed_finding_ids_externalize_the_masked_literal() {
    let value = synthetic(80, 24);
    let tok = ["to", "ken"].concat();
    for text in [
        format!("let {tok} = \"{value}\";\n"),
        format!("let {tok} = fetch().unwrap_or(\"{value}\");\n"),
    ] {
        let masks = compute_masks(None, "src/probe.rs", text.as_bytes());
        assert_eq!(masks.len(), 1, "{text} {masks:?}");
        assert_no_window(&masked("src/probe.rs", &text), &value);
        for id in masks.iter().filter_map(|mask| mask.finding_id.clone()) {
            let selected = super::secret_remediation::select_requested(
                &["src/probe.rs".to_string()],
                std::slice::from_ref(&id),
                |_| Some(text.as_bytes().to_vec()),
            )
            .expect("a listed id selects its finding");
            let plans = super::secret_remediation::plan_externalize(selected);
            let rewritten = String::from_utf8(plans[0].rewritten.clone()).unwrap();
            assert!(
                !rewritten.contains(&value),
                "externalizing listed id {id} left the literal in place"
            );
            assert!(
                plans[0].env_lines[0].ends_with(&format!("={value}")),
                "externalizing listed id {id} moved something other than the value"
            );
        }
    }
    let plain = compute_masks(
        None,
        "src/probe.rs",
        format!("let {tok} = \"{value}\";\n").as_bytes(),
    );
    assert!(plain[0].finding_id.is_some());
}

#[test]
fn quoted_random_value_with_code_punctuation_is_masked() {
    let value = ["h7(Kq2", "::vP9<z", "R!x4"].concat();
    let text = format!("{} = \"{value}\"\n", pw());
    assert_eq!(tier("src/settings.py", &text), ["likely"]);
    assert_no_window(&masked("src/settings.py", &text), &value);
}

#[test]
fn quoted_url_in_a_secret_by_name_file_ranks_by_its_password() {
    let text = format!(
        "DATABASE_URL=\"postgres://admin:{}@db.internal.corp/app\"\n",
        synthetic(81, 20)
    );
    assert_eq!(tier("deploy/.env", &text), ["likely"]);
    assert_eq!(tier("config/app.yaml", &text), ["likely"]);
    let masks = compute_masks(None, "deploy/.env", text.as_bytes());
    assert_eq!(masks[0].key_name.as_deref(), Some("DATABASE_URL"));
    assert_eq!(
        masks[0].finding_id, None,
        "a file secret by name offers no id"
    );
}

#[test]
fn unquoted_url_line_keeps_its_key_name_visible() {
    let secret = synthetic(82, 20);
    let text = format!(
        "DATABASE_URL={}admin:{secret}@db.internal.corp/app\n",
        "postgres://"
    );
    for path in ["scripts/env.sh", "deploy/.env"] {
        let masks = compute_masks(None, path, text.as_bytes());
        assert_eq!(masks.len(), 1, "{path} {masks:?}");
        assert_eq!(masks[0].key_name.as_deref(), Some("DATABASE_URL"), "{path}");
        let out = masked(path, &text);
        assert!(out.starts_with("DATABASE_URL="), "{path}: {out}");
        assert_no_window(&out, &secret);
    }
}

#[test]
fn cluster_dns_hosts_and_language_modules_hold_real_values() {
    let secret = synthetic(83, 20);
    let text = format!(
        "url = \"{}admin:{secret}@db.prod.svc.cluster.local/app\"\n",
        "postgres://"
    );
    assert_eq!(tier("deploy/values.yaml", &text), ["likely"]);
    let assignment = format!("{} = \"{}\"\n", pw(), synthetic(84, 24));
    assert_eq!(tier("src/lang/parser.py", &assignment), ["likely"]);
    assert!(compute_masks(None, "app/lang/en.json", assignment.as_bytes()).is_empty());
}

#[test]
fn header_names_masks_by_line_range_including_multi_line_values() {
    let body = synthetic(43, 40);
    let text = format!(
        "x = 1\n-----BEGIN RSA {k}-----\n{body}\n{body}\n-----END RSA {k}-----\n",
        k = pk()
    );
    let masks = compute_masks(None, "src/k.py", text.as_bytes());
    let content = apply_masks(text.as_bytes(), &masks);
    let header = masked_values_header("src/k.py", &content, &masks, Some((4, 4)))
        .expect("a line inside the key body is named");
    assert!(header.starts_with("── masked secret values"), "{header}");
    assert!(header.contains("src/k.py:4"), "{header}");
    assert!(masked_values_header("src/k.py", &content, &masks, Some((1, 1))).is_none());
    assert!(line_span_note(&content, &masks, 4).is_some());

    let listed = masked_values_header_for_lines([(
        "src/k.py",
        content.as_slice(),
        masks.as_slice(),
        vec![2, 3, 4, 5],
    )])
    .expect("the key body is named");
    assert_eq!(listed.matches("src/k.py:").count(), masks.len(), "{listed}");
    assert!(listed.contains("src/k.py:2"), "{listed}");
    assert!(!listed.contains("src/k.py:3"), "{listed}");
}

#[test]
fn a_cut_header_says_where_the_rest_is_listed() {
    let text: String = (0..7)
        .map(|seed| format!("{} = \"{}\"\n", pw(), synthetic(200 + seed, 24)))
        .collect();
    let masks = compute_masks(None, "src/many.py", text.as_bytes());
    assert_eq!(masks.len(), 7);
    let content = apply_masks(text.as_bytes(), &masks);
    let header = masked_values_header("src/many.py", &content, &masks, None).unwrap();
    assert!(
        header.contains("; 2 more (secret_findings lists them all) ──"),
        "{header}"
    );
}

#[test]
fn quoted_fallback_holding_separators_is_masked_whole() {
    let value = format!(
        "{}={};{},{}({})::<{}",
        synthetic(90, 6),
        synthetic(91, 5),
        synthetic(92, 5),
        synthetic(93, 4),
        synthetic(94, 4),
        synthetic(95, 4)
    );
    let text = format!("{} = os.getenv(\"PW\", \"{value}\")\n", pw());
    assert_no_window(&masked("src/x.py", &text), &value);
    assert_eq!(tier("src/x.py", &text), ["likely"]);
}

#[test]
fn env_keys_that_only_contain_a_credential_word_rank_low() {
    let text = [
        "NEXTAUTH_URL=https://app.corp.example-free.io",
        "TOKEN_TTL_SECONDS=3600",
        "KEYCLOAK_REALM=production",
        "PASSWORD_MIN_LENGTH=12",
        "AUTHOR=jane",
        "MONKEY_PATCH=1",
        "AUTH_TOKEN_URL=https://auth.corp.example-free.io/oauth",
        "FEATURE_KEY_ENABLED=yes",
        "",
    ]
    .join("\n");
    let masks = compute_masks(None, "deploy/.env", text.as_bytes());
    assert_eq!(masks.len(), 8, "{masks:?}");
    for mask in &masks {
        assert_eq!(
            mask_tier("deploy/.env", mask),
            MaskTier::Low,
            "{:?}",
            mask.key_name
        );
    }
    assert_eq!(
        secrets_headline([("deploy/.env", masks.as_slice())].into_iter()),
        None
    );
    let db_key = ["DB_PASS", "WORD"].concat();
    let api_key = ["api", "Key"].concat();
    let session_key = ["SESSION_SE", "CRET"].concat();
    let real = format!(
        "{db_key}={}\n{api_key}={}\n{session_key}={}\n",
        synthetic(96, 20),
        synthetic(97, 20),
        synthetic(98, 20),
    );
    assert_eq!(tier("deploy/.env", &real), ["likely", "likely", "likely"]);
}

#[test]
fn merged_mask_shape_counts_the_whole_masked_run() {
    let text = format!(
        "DATABASE_URL=\"postgres://admin:{}@db.internal.corp/app\"\n",
        synthetic(99, 20)
    );
    let masks = compute_masks(None, "deploy/.env", text.as_bytes());
    assert_eq!(masks.len(), 1, "{masks:?}");
    let run = masks[0].end - masks[0].start;
    assert!(
        masks[0].shape.starts_with(&format!("{run}-char ")),
        "{run} masked bytes but shape {}",
        masks[0].shape
    );
}

fn sibling_worktree(
    seed: u64,
) -> (
    tempfile::TempDir,
    std::path::PathBuf,
    std::path::PathBuf,
    String,
    String,
) {
    let tmp = tempfile::tempdir().unwrap();
    let main = tmp.path().join("main");
    let worktree = tmp.path().join("feature");
    std::fs::create_dir_all(main.join("src")).unwrap();
    std::fs::create_dir_all(worktree.join("src")).unwrap();
    let value = synthetic(seed, 28);
    let key = ["api", "_key"].concat();
    let target = worktree.join("src/app.py");
    std::fs::write(&target, format!("{key} = \"{value}\"\nx = 1\n")).unwrap();
    (tmp, main, target, key, value)
}

fn write_rerouted(
    main: &std::path::Path,
    target: &std::path::Path,
    text: &str,
) -> std::io::Result<()> {
    crate::edit_safety::atomic_write::atomic_write_file_expected(
        main,
        None,
        target,
        Some(std::path::Path::new("src/app.py")),
        None,
        text.as_bytes(),
        None,
    )
    .map(|_| ())
}

fn guarded_rerouted(
    main: &std::path::Path,
    target: &std::path::Path,
    base: &str,
    text: &str,
) -> crate::edit_safety::atomic_write::GuardedWriteOutcome {
    crate::edit_safety::atomic_write::guarded_atomic_write_file_expected(
        main,
        None,
        target,
        Some(std::path::Path::new("src/app.py")),
        base.as_bytes(),
        text.as_bytes(),
        None,
    )
    .unwrap()
}

#[test]
fn rerouted_write_keeps_the_real_value_on_disk() {
    let (_tmp, main, target, key, value) = sibling_worktree(50);
    let stars = "*".repeat(28);
    write_rerouted(&main, &target, &format!("{key} = \"{stars}\"\nx = 2\n"))
        .expect("a rerouted write that keeps the masked run is written");
    let disk = std::fs::read_to_string(&target).unwrap();
    assert!(!disk.contains("****"), "a masked run reached disk: {disk}");
    assert_eq!(disk, format!("{key} = \"{value}\"\nx = 2\n"));
}

#[test]
fn rerouted_guarded_write_accepts_the_masked_base_and_keeps_the_value() {
    let (_tmp, main, target, key, value) = sibling_worktree(51);
    let stars = "*".repeat(28);
    let image = |x: u32| format!("{key} = \"{stars}\"\nx = {x}\n");
    let outcome = guarded_rerouted(&main, &target, &image(1), &image(2));
    assert!(
        matches!(
            outcome,
            crate::edit_safety::atomic_write::GuardedWriteOutcome::Written(_)
        ),
        "the masked worktree image is the caller's real base"
    );
    let disk = std::fs::read_to_string(&target).unwrap();
    assert!(!disk.contains("****"), "a masked run reached disk: {disk}");
    assert_eq!(disk, format!("{key} = \"{value}\"\nx = 2\n"));
}

#[test]
fn write_outside_the_root_without_its_relative_path_refuses_a_masked_run() {
    let (_tmp, main, target, key, _value) = sibling_worktree(52);
    let original = std::fs::read_to_string(&target).unwrap();
    let stars = "*".repeat(28);
    let error = crate::edit_safety::atomic_write::atomic_write_file(
        &main,
        None,
        &target,
        format!("{key} = \"{stars}\"\nx = 2\n").as_bytes(),
    )
    .expect_err("a run that cannot be restored never reaches disk");
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput, "{error}");
    assert_eq!(std::fs::read_to_string(&target).unwrap(), original);
}

#[test]
fn deleting_one_of_two_identical_masked_lines_is_refused() {
    let (first, second) = (synthetic(53, 20), synthetic(54, 20));
    let key = ["DB_PASS", "WORD"].concat();
    let text = format!("MODE=prod\n{key}={first}\n{key}={second}\n");
    let (root, path) = env_fixture(&text);
    let image = served(root.path(), &path);
    let lines: Vec<&str> = image.lines().collect();
    assert_eq!(lines[1], lines[2], "{image}");
    let kept = format!("{}\n{}\n", lines[0], lines[2]);
    let error = write(root.path(), &path, &kept)
        .expect_err("the result cannot show which of the two values stays");
    let message = error.to_string();
    assert!(message.contains("deploy.env:2:"), "{message}");
    assert!(message.contains("lines 2 and 3"), "{message}");
    assert!(message.contains("Nothing was written"), "{message}");
    assert_no_window(&message, &first);
    assert_no_window(&message, &second);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
}

#[test]
fn deleting_a_masked_line_whose_twin_is_fenced_by_a_kept_line_keeps_the_twin() {
    let (first, second) = (synthetic(55, 20), synthetic(56, 20));
    let key = ["DB_PASS", "WORD"].concat();
    let text = format!("{key}={first}\nMODE=prod\n{key}={second}\n");
    let (root, path) = env_fixture(&text);
    let image = served(root.path(), &path);
    let lines: Vec<&str> = image.lines().collect();
    write(root.path(), &path, &format!("{}\n{}\n", lines[1], lines[2]))
        .expect("the kept line shows which value stays");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        format!("MODE=prod\n{key}={second}\n")
    );
}

#[test]
fn a_shorter_literal_star_default_that_replaces_a_masked_value_gets_a_next_step() {
    let (root, path, key, value) = write_fixture(61);
    let original = std::fs::read_to_string(&path).unwrap();
    let error = write(
        root.path(),
        &path,
        &format!("{key} = os.environ.get(\"APP_KEY\", \"********\")\nx = 1\n"),
    )
    .expect_err("an unrestored value with a new run of '*' stays refused");
    let message = error.to_string();
    assert!(message.contains("literal"), "{message}");
    assert!(message.contains("fewer than four '*'"), "{message}");
    assert!(!message.contains("keeps only part"), "{message}");
    assert!(message.contains("Nothing was written"), "{message}");
    assert_no_window(&message, &value);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
}

#[test]
fn every_occurrence_of_a_masked_value_in_the_file_is_masked() {
    let value = synthetic(70, 32);
    let key = ["API", "_KEY"].concat();
    let text = format!(
        "{key} = \"{value}\"\n\ndef check(v):\n    return v == \"{value}\"\nprefix = '{value}tail'\n"
    );
    let out = masked("src/app.py", &text);
    assert_no_window(&out, &value);
    assert_eq!(out.len(), text.len());
    assert!(out.contains("tail'\n"), "{out}");
    let masks = compute_masks(None, "src/app.py", text.as_bytes());
    let twin = masks
        .iter()
        .find(|mask| mask.line == 4)
        .unwrap_or_else(|| panic!("the twin line carries a mask: {masks:?}"));
    assert_eq!(twin.key_name.as_deref(), Some(key.as_str()));
    assert!(
        twin.shape.starts_with("same value as src/app.py:1, "),
        "{twin:?}"
    );
}

#[test]
fn commented_values_in_a_secret_by_name_file_are_masked() {
    let (current, old, previous, legacy) = (
        synthetic(71, 24),
        synthetic(72, 24),
        synthetic(73, 24),
        synthetic(74, 24),
    );
    let key = ["API", "_TOKEN"].concat();
    let text = format!(
        "{key}={current}\n# OLD_VALUE={old}\n#PREVIOUS={previous}\n; LEGACY = {legacy}\n# Note: rotate these monthly\n# header\n"
    );
    let out = masked("deploy/.env", &text);
    for value in [&current, &old, &previous, &legacy] {
        assert_no_window(&out, value);
    }
    assert!(
        out.contains(&format!("# OLD_VALUE={}\n", "*".repeat(24))),
        "{out}"
    );
    assert!(
        out.contains(&format!("#PREVIOUS={}\n", "*".repeat(24))),
        "{out}"
    );
    assert!(out.contains("# Note: rotate these monthly\n"), "{out}");
    assert!(out.contains("# header\n"), "{out}");
    let masks = compute_masks(None, "deploy/.env", text.as_bytes());
    assert_eq!(
        masks
            .iter()
            .map(|mask| (mask.line, mask.key_name.clone()))
            .collect::<Vec<_>>(),
        vec![
            (1, Some("API_TOKEN".to_string())),
            (2, Some("OLD_VALUE".to_string())),
            (3, Some("PREVIOUS".to_string())),
            (4, Some("LEGACY".to_string())),
        ]
    );
}

#[test]
fn array_elements_in_a_secret_by_name_file_are_masked() {
    let (first, second) = (synthetic(75, 30), synthetic(76, 30));
    let text = format!(
        "{{\n  \"outputs\": {{\n    \"keys\": [\n      \"{first}\",\n      \"{second}\"\n    ]\n  }}\n}}\n"
    );
    let out = masked("state/prod.tfstate", &text);
    assert_no_window(&out, &first);
    assert_no_window(&out, &second);
    assert_eq!(out.len(), text.len());
    assert!(out.contains("    ]\n  }\n}\n"), "{out}");
}

#[test]
fn yaml_block_scalars_in_a_secret_by_name_file_are_masked() {
    let (first, second) = (synthetic(77, 40), synthetic(78, 40));
    let text = format!(
        "users:\n- name: admin\n  user:\n    client-key-data: |\n      {first}\n\n      {second}\n    token: >-\n      {second}{first}\n    username: admin\n"
    );
    let out = masked(".kube/config", &text);
    assert_no_window(&out, &first);
    assert_no_window(&out, &second);
    assert_eq!(out.len(), text.len());
    assert!(out.contains("    client-key-data: |\n"), "{out}");
    assert!(out.contains("    username: *****\n"), "{out}");
    let masks = compute_masks(None, ".kube/config", text.as_bytes());
    assert!(masks.iter().any(|mask| mask.line == 5), "{masks:?}");
}

#[test]
fn a_rename_that_drops_the_credential_key_name_is_refused_with_the_way_out() {
    let stars = "*".repeat(28);
    for (seed, line) in [
        (82, format!("label = \"{stars}\"")),
        (83, format!("# \"{stars}\"")),
    ] {
        let (root, path, key, value) = write_fixture(seed);
        let original = std::fs::read_to_string(&path).unwrap();
        let error = write(root.path(), &path, &format!("{line}\nx = 1\n"))
            .expect_err("a kept value the new line no longer names must not reach disk");
        let message = error.to_string();
        assert!(message.contains("app.py:1"), "{message}");
        assert!(message.contains(&key), "{message}");
        assert!(
            message.contains("no longer names it as a credential"),
            "{message}"
        );
        assert!(message.contains("environment variable"), "{message}");
        assert_no_window(&message, &value);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }
}

#[test]
fn a_rename_to_another_credential_key_name_writes_the_value_back() {
    let (root, path, _key, value) = write_fixture(84);
    let renamed = ["service", "_token"].concat();
    let stars = "*".repeat(28);
    write(
        root.path(),
        &path,
        &format!("{renamed} = \"{stars}\"\nx = 1\n"),
    )
    .expect("a value still named as a credential is written back");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        format!("{renamed} = \"{value}\"\nx = 1\n")
    );
}

#[test]
fn a_test_name_prefix_outside_a_test_runner_does_not_hide_a_finding() {
    let value = synthetic(85, 24);
    let rust = format!("let {} = \"{value}\";\n", pw());
    assert_eq!(tier("src/bin/test_seed_loader.rs", &rust), ["likely"]);
    let shell = format!("{}=\"{value}\"\n", ["DB_PASS", "WORD"].concat());
    assert_eq!(tier("scripts/test_deploy.sh", &shell), ["likely"]);
    let python = format!("{} = \"{value}\"\n", pw());
    for path in [
        "app/test_settings.py",
        "pkg/server_test.go",
        "app/models/user_spec.rb",
        "web/app_test.ts",
    ] {
        assert!(tier(path, &python).is_empty(), "{path}");
    }
}

#[test]
fn uri_credentials_on_a_remote_host_are_masked_in_every_path_class() {
    let password = synthetic(86, 20);
    let scheme = "postgres://";
    let uri = format!("url = \"{scheme}admin:{password}@db.internal.corp/app\"\n");
    for path in [
        "tests/test_settings.py",
        "tests/fixtures/conf.py",
        "docs/setup.md",
        "examples/client.py",
    ] {
        assert_eq!(tier(path, &uri), ["low"], "{path}");
        assert_no_window(&masked(path, &uri), &password);
    }
    let local = format!("url = \"{scheme}admin:{password}@localhost/app\"\n");
    assert!(tier("tests/test_settings.py", &local).is_empty());
}

#[test]
fn uri_credentials_with_an_empty_user_are_masked() {
    let password = synthetic(87, 24);
    let scheme = "redis://";
    let text = format!("REDIS_URL = \"{scheme}:{password}@cache.prod.internal:6379/0\"\n");
    assert_eq!(tier("src/app.py", &text), ["likely"]);
    assert_no_window(&masked("src/app.py", &text), &password);
    let local = format!("REDIS_URL = \"{scheme}:{password}@localhost:6379/0\"\n");
    assert!(tier("src/app.py", &local).is_empty());
}

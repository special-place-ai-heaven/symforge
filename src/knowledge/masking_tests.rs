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

    let tok = format!(
        "{}{}_{}-extra{}",
        "g",
        "hp",
        synthetic(3, 36),
        synthetic(4, 4)
    );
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
    let tok = format!("{}{}_{}", "g", "hp", synthetic(12, 36));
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
    let tok = format!("{}{}_{}", "g", "hp", synthetic(16, 40));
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
        Some("guard"),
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
        Some("guard"),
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
    let text = format!("# services\n    DB_PASSWORD={first}\n# worker\n    DB_PASSWORD={second}\n");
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
    let text = format!("API_KEY={value}\nMODE=prod\n");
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
        format!("export API_TOKEN={value}\nMODE=prod\n")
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
        Some("guard"),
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
fn generic_findings_in_example_and_docs_paths_stay_masked_in_the_lowest_tier() {
    let text = format!("{} = \"{}\"\n", pw(), synthetic(39, 24));
    let masks = compute_masks(None, "src/settings.py", text.as_bytes());
    assert_eq!(
        mask_tier("src/settings.py", &masks[0]),
        MaskTier::Credential
    );
    for path in [
        "docs/setup.py",
        "examples/client.py",
        "tests/fixtures/conf.py",
        "app/i18n/strings.py",
        "src/settings.test.py",
    ] {
        let masks = compute_masks(None, path, text.as_bytes());
        assert!(!masks.is_empty(), "{path} shows a generic finding");
        assert_eq!(mask_tier(path, &masks[0]), MaskTier::TestOrDocs, "{path}");
        assert!(
            secrets_headline([(path, masks.as_slice())].into_iter())
                .is_some_and(|line| !line.contains("WARNING"))
        );
    }
    let tok = format!("{}{}_{}", "g", "hp", synthetic(40, 36));
    let provider = format!("value = \"{tok}\"\n");
    let masks = compute_masks(None, "docs/setup.py", provider.as_bytes());
    assert_eq!(
        mask_tier("docs/setup.py", &masks[0]),
        MaskTier::ProviderOrPrivateKey
    );
}

#[test]
fn tiers_put_likely_real_values_first_and_headline_counts_only_them() {
    let tok = format!("{}{}_{}", "g", "hp", synthetic(41, 36));
    let provider = compute_masks(None, "src/a.py", format!("value = \"{tok}\"\n").as_bytes());
    let env_text = format!("DB_PASSWORD={}\nPORT=8080\n", synthetic(42, 20));
    let env = compute_masks(None, ".env", env_text.as_bytes());
    assert_eq!(
        mask_tier("src/a.py", &provider[0]),
        MaskTier::ProviderOrPrivateKey
    );
    assert_eq!(mask_tier(".env", &env[0]), MaskTier::Credential);
    assert_eq!(mask_tier(".env", &env[1]), MaskTier::SecretByName);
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
        headline.contains("Also shown as '*': 1 other value in files secret by name."),
        "{headline}"
    );
    let quiet = secrets_headline([(".env", &env[1..])].into_iter()).unwrap();
    assert!(!quiet.contains("WARNING"), "{quiet}");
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
}

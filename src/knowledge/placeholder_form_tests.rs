use super::{SecretScan, SecretSpansScan, scan_secret_bytes, scan_secret_spans};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Verdict {
    Clean,
    Withheld,
}

type Row = (String, &'static str, String, Verdict);

fn real() -> String {
    ["Zq8r", "Lm3v", "Tx7w", "Pk2n", "Hy5s"].concat()
}

fn mixed_letters() -> String {
    ["Zqr", "Lmv", "Txw", "Pkn", "Hys"].concat()
}

fn secret_word() -> String {
    ["sec", "ret"].concat()
}

fn password_word() -> String {
    ["pass", "word"].concat()
}

fn verdict(path: &str, body: &str) -> Result<Verdict, String> {
    let bytes = match scan_secret_bytes(path, body.as_bytes()) {
        SecretScan::Clean => Verdict::Clean,
        SecretScan::Sensitive { .. } => Verdict::Withheld,
        SecretScan::Indeterminate { reason } => return Err(format!("bytes {reason:?}")),
    };
    let spans = match scan_secret_spans(path, body.as_bytes()) {
        SecretSpansScan::Spans(spans) if spans.is_empty() => Verdict::Clean,
        SecretSpansScan::Spans(_) => Verdict::Withheld,
        SecretSpansScan::Indeterminate { reason } => return Err(format!("spans {reason:?}")),
    };
    if bytes != spans {
        return Err(format!(
            "scanners disagree: bytes {bytes:?}, spans {spans:?}"
        ));
    }
    Ok(bytes)
}

fn check(rows: Vec<Row>) {
    let failures: Vec<String> = rows
        .iter()
        .filter_map(|(id, path, body, expected)| match verdict(path, body) {
            Ok(actual) if actual == *expected => None,
            Ok(actual) => Some(format!("{id}: expected {expected:?}, got {actual:?}")),
            Err(error) => Some(format!("{id}: {error}")),
        })
        .collect();
    assert!(failures.is_empty(), "rows off expectation: {failures:?}");
}

fn in_every_language(id: &str, value: &str, expected: Verdict) -> Vec<Row> {
    let secret = secret_word();
    let upper = secret.to_uppercase();
    vec![
        (
            format!("{id} python"),
            "tools/redact_tool.py",
            ["MARKER_", &upper, " = \"", value, "\"\n"].concat(),
            expected,
        ),
        (
            format!("{id} rust"),
            "src/redact.rs",
            ["let api_", &secret, " = \"", value, "\";\n"].concat(),
            expected,
        ),
        (
            format!("{id} typescript"),
            "src/redact.ts",
            ["const api", "Sec", "ret = \"", value, "\";\n"].concat(),
            expected,
        ),
        (
            format!("{id} yaml"),
            "deploy/app.yaml",
            ["api_", &secret, ": \"", value, "\"\n"].concat(),
            expected,
        ),
        (
            format!("{id} json"),
            "data/app.json",
            ["{\"api_", &secret, "\": \"", value, "\"}\n"].concat(),
            expected,
        ),
        (
            format!("{id} markdown"),
            "docs/redact.md",
            ["api_", &secret, " = \"", value, "\"\n"].concat(),
            expected,
        ),
    ]
}

#[test]
fn redaction_markers_are_admitted_in_every_language() {
    let mut rows = Vec::new();
    for (id, marker) in [
        ("prose marker", "[value hidden: looks like a token]"),
        ("short prose marker", "[hidden: possible credential]"),
        ("removed prose", "[value removed]"),
        ("tag with noun", "[REDACTED_SECRET]"),
        ("bare hidden tag", "[HIDDEN]"),
        ("masked tag", "[MASKED_VALUE]"),
        ("filtered tag", "[FILTERED]"),
        ("title filtered tag", "[Filtered]"),
        ("starred tag", "***REDACTED***"),
    ] {
        rows.extend(in_every_language(id, marker, Verdict::Clean));
    }
    rows.push((
        "starred tag unquoted yaml".to_string(),
        "deploy/app.yaml",
        ["api_", &secret_word(), ": ***REDACTED***\n"].concat(),
        Verdict::Clean,
    ));
    check(rows);
}

#[test]
fn redaction_marker_controls_stay_withheld() {
    let real = real();
    let mixed = mixed_letters();
    let digit_soup = ["[", "8f3a", "-", "99c2", "-", "71de", "]"].concat();
    let mut rows = Vec::new();
    for (id, value) in [
        (
            "real token in prose framing",
            ["[value hidden: ", &real, "]"].concat(),
        ),
        (
            "mixed-case letters in prose framing",
            ["[hidden: ", &mixed, "]"].concat(),
        ),
        ("digit soup in brackets", digit_soup),
        ("symbol soup in brackets", "[!#%&*+=?^~|]".to_string()),
        (
            "diceware without framing",
            "orbit velvet lantern quarry".to_string(),
        ),
        (
            "diceware with redaction word but no framing",
            "hidden velvet lantern quarry".to_string(),
        ),
        (
            "bracketed diceware without redaction word",
            "[orbit velvet lantern quarry]".to_string(),
        ),
        ("real token in stars", ["***", &real, "***"].concat()),
        ("mixed letters in stars", ["***", &mixed, "***"].concat()),
        ("real token in tag", ["[REDACTED_", &real, "]"].concat()),
    ] {
        rows.extend(in_every_language(id, &value, Verdict::Withheld));
    }
    let secret = secret_word();
    let marker = "[value hidden: looks like a token]";
    rows.extend([
        (
            "marker then quoted payload python".to_string(),
            "tools/redact_tool.py",
            [
                "MARKER_",
                &secret.to_uppercase(),
                " = \"",
                marker,
                "\" + \"",
                &real,
                "\"\n",
            ]
            .concat(),
            Verdict::Withheld,
        ),
        (
            "marker then quoted payload typescript".to_string(),
            "src/redact.ts",
            [
                "const api",
                "Sec",
                "ret = \"",
                marker,
                "\" + \"",
                &real,
                "\";\n",
            ]
            .concat(),
            Verdict::Withheld,
        ),
        (
            "marker then quoted payload rust".to_string(),
            "src/redact.rs",
            [
                "let api_",
                &secret,
                " = \"",
                marker,
                "\".to_owned() + \"",
                &real,
                "\";\n",
            ]
            .concat(),
            Verdict::Withheld,
        ),
        (
            "marker then quoted payload yaml".to_string(),
            "deploy/app.yaml",
            ["api_", &secret, ": [\"", marker, "\", \"", &real, "\"]\n"].concat(),
            Verdict::Withheld,
        ),
    ]);
    check(rows);
}

#[test]
fn shell_error_expansions_and_name_references_are_admitted() {
    let secret = secret_word();
    let upper = secret.to_uppercase();
    let password = password_word().to_uppercase();
    let expansion = ["${API_", &upper, ":?missing api key}"].concat();
    let rows = vec![
        (
            "compose error expansion".to_string(),
            "docker-compose.yml",
            [
                "services:\n  db:\n    environment:\n      - DB_",
                &password,
                "=${DB_",
                &password,
                ":?set the database password}\n",
            ]
            .concat(),
            Verdict::Clean,
        ),
        (
            "shell error expansion".to_string(),
            "deploy/run.sh",
            [
                "export DB_",
                &password,
                "=${DB_",
                &password,
                ":?set it first}\n",
            ]
            .concat(),
            Verdict::Clean,
        ),
        (
            "python error expansion in text block".to_string(),
            "tools/compose_writer.py",
            [
                "COMPOSE = \"\"\"\n  - API_",
                &upper,
                "=",
                &expansion,
                "\n\"\"\"\n",
            ]
            .concat(),
            Verdict::Clean,
        ),
        (
            "rust error expansion in string".to_string(),
            "src/compose.rs",
            ["let compose = \"API_", &upper, "=", &expansion, "\";\n"].concat(),
            Verdict::Clean,
        ),
        (
            "typescript error expansion in string".to_string(),
            "src/compose.ts",
            ["const compose = \"API_", &upper, "=", &expansion, "\";\n"].concat(),
            Verdict::Clean,
        ),
        (
            "yaml quoted error expansion".to_string(),
            "deploy/app.yaml",
            ["api_", &secret, ": \"", &expansion, "\"\n"].concat(),
            Verdict::Clean,
        ),
        (
            "python bare env reference".to_string(),
            "tools/env_tool.py",
            ["API_", &upper, " = \"$API_", &upper, "\"\n"].concat(),
            Verdict::Clean,
        ),
        (
            "rust command reference".to_string(),
            "src/env.rs",
            ["let api_", &secret, " = \"$(API_", &upper, ")\";\n"].concat(),
            Verdict::Clean,
        ),
        (
            "typescript bare env reference".to_string(),
            "src/env.ts",
            ["const api", "Sec", "ret = \"$API_", &upper, "\";\n"].concat(),
            Verdict::Clean,
        ),
        (
            "yaml bare env reference".to_string(),
            "deploy/app.yaml",
            ["api_", &secret, ": $API_", &upper, "\n"].concat(),
            Verdict::Clean,
        ),
        (
            "yaml command reference".to_string(),
            "deploy/pipeline.yaml",
            ["api_", &secret, ": \"$(API_", &upper, ")\"\n"].concat(),
            Verdict::Clean,
        ),
        (
            "shell lowercase command reference".to_string(),
            "deploy/run.sh",
            ["API_", &upper, "=\"$(read_api_", &secret, ")\"\n"].concat(),
            Verdict::Clean,
        ),
        (
            "compose placeholder default".to_string(),
            "docker-compose.yml",
            [
                "      - DB_",
                &password,
                "=${DB_",
                &password,
                ":-changeme}\n",
            ]
            .concat(),
            Verdict::Clean,
        ),
        (
            "compose variable default".to_string(),
            "docker-compose.yml",
            [
                "      - DB_",
                &password,
                "=${DB_",
                &password,
                ":-$DEFAULT_DB_",
                &password,
                "}\n",
            ]
            .concat(),
            Verdict::Clean,
        ),
    ];
    check(rows);
}

#[test]
fn shell_expansion_and_reference_controls_stay_withheld() {
    let real = real();
    let mixed = mixed_letters();
    let secret = secret_word();
    let upper = secret.to_uppercase();
    let password = password_word().to_uppercase();
    let rows = vec![
        (
            "cut default with spaces".to_string(),
            "docker-compose.yml",
            [
                "      - DB_",
                &password,
                "=${DB_",
                &password,
                ":-two word default}
",
            ]
            .concat(),
            Verdict::Withheld,
        ),
        (
            "cut default with real value".to_string(),
            "docker-compose.yml",
            [
                "      - DB_",
                &password,
                "=${DB_",
                &password,
                ":-x ",
                &real,
                "}
",
            ]
            .concat(),
            Verdict::Withheld,
        ),
        (
            "error expansion then quoted payload".to_string(),
            "docker-compose.yml",
            [
                "      - DB_",
                &password,
                "=${DB_",
                &password,
                ":?set it} \"",
                &real,
                "\"\n",
            ]
            .concat(),
            Verdict::Withheld,
        ),
        (
            "error expansion then bare literal".to_string(),
            "docker-compose.yml",
            [
                "      - DB_",
                &password,
                "=${DB_",
                &password,
                ":?set it}",
                &real,
                "\n",
            ]
            .concat(),
            Verdict::Withheld,
        ),
        (
            "error expansion never closed".to_string(),
            "docker-compose.yml",
            ["      - DB_", &password, "=${DB_", &password, ":?set it\n"].concat(),
            Verdict::Withheld,
        ),
        (
            "lowercase bare reference".to_string(),
            "deploy/app.yaml",
            ["api_", &secret, ": $api_", &secret, "_value\n"].concat(),
            Verdict::Withheld,
        ),
        (
            "dollar then real token".to_string(),
            "deploy/app.yaml",
            ["api_", &secret, ": \"$", &real, "\"\n"].concat(),
            Verdict::Withheld,
        ),
        (
            "command with literal argument".to_string(),
            "deploy/app.yaml",
            ["api_", &secret, ": \"$(echo ", &real, ")\"\n"].concat(),
            Verdict::Withheld,
        ),
        (
            "command named with mixed case".to_string(),
            "deploy/app.yaml",
            ["api_", &secret, ": \"$(", &mixed, ")\"\n"].concat(),
            Verdict::Withheld,
        ),
        (
            "bare reference then literal".to_string(),
            "deploy/app.yaml",
            ["api_", &secret, ": \"$API_", &upper, &real, "x\"\n"].concat(),
            Verdict::Withheld,
        ),
    ];
    check(rows);
}

#[test]
fn uri_reference_passwords_are_admitted_on_any_host() {
    let password = password_word();
    let rows = vec![
        (
            "rust angle password".to_string(),
            "src/db.rs",
            [
                "let url = \"postgres://app:<",
                &password,
                ">@db.internal/app\";\n",
            ]
            .concat(),
            Verdict::Clean,
        ),
        (
            "typescript upper angle password".to_string(),
            "src/db.ts",
            [
                "const url = \"mysql://root:<YOUR_",
                &password.to_uppercase(),
                ">@mysql-prod:3306/app\";\n",
            ]
            .concat(),
            Verdict::Clean,
        ),
        (
            "python variable password".to_string(),
            "tools/db.py",
            [
                "URL = \"postgres://app:${DB_",
                &password.to_uppercase(),
                "}@db.internal/app\"\n",
            ]
            .concat(),
            Verdict::Clean,
        ),
        (
            "yaml dashed angle password".to_string(),
            "deploy/app.yaml",
            ["url: postgres://app:<db-", &password, ">@db.internal/app\n"].concat(),
            Verdict::Clean,
        ),
        (
            "markdown bare variable password".to_string(),
            "docs/db.md",
            [
                "Connect with postgres://app:$DB_",
                &password.to_uppercase(),
                "@db.internal/app\n",
            ]
            .concat(),
            Verdict::Clean,
        ),
    ];
    check(rows);
}

#[test]
fn uri_password_controls_stay_withheld() {
    let real = real();
    let mixed = mixed_letters();
    let password = password_word();
    let rows = vec![
        (
            "angle around real value".to_string(),
            "src/db.rs",
            [
                "let url = \"postgres://app:<",
                &real,
                ">@db.internal/app\";\n",
            ]
            .concat(),
            Verdict::Withheld,
        ),
        (
            "angle around mixed letters".to_string(),
            "src/db.rs",
            [
                "let url = \"postgres://app:<",
                &mixed,
                ">@db.internal/app\";\n",
            ]
            .concat(),
            Verdict::Withheld,
        ),
        (
            "angle then literal".to_string(),
            "deploy/app.yaml",
            [
                "url: postgres://app:<",
                &password,
                ">",
                &real,
                "@db.internal/app\n",
            ]
            .concat(),
            Verdict::Withheld,
        ),
        (
            "variable with literal default".to_string(),
            "deploy/app.yaml",
            [
                "url: postgres://app:${DB_PW:-",
                &real,
                "}@db.internal/app\n",
            ]
            .concat(),
            Verdict::Withheld,
        ),
        (
            "placeholder word on real host".to_string(),
            "deploy/app.yaml",
            ["url: postgres://app:", "change", "me", "@prod-db/app\n"].concat(),
            Verdict::Withheld,
        ),
        (
            "default word on service host".to_string(),
            "deploy/app.yaml",
            ["url: amqp://guest:", &password, "@mq-prod/\n"].concat(),
            Verdict::Withheld,
        ),
    ];
    check(rows);
}

#[test]
fn authorization_header_placeholders_are_admitted() {
    let header = ["Author", "ization: Bearer "].concat();
    let rows = vec![
        (
            "markdown fenced header".to_string(),
            "docs/api.md",
            ["```\n", &header, "YOUR_API_KEY\n```\n"].concat(),
            Verdict::Clean,
        ),
        (
            "http file header".to_string(),
            "requests.http",
            ["GET /\n", &header, "your_access_token\n"].concat(),
            Verdict::Clean,
        ),
        (
            "python header string".to_string(),
            "tools/client.py",
            ["HEADER = \"", &header, "your_api_token\"\n"].concat(),
            Verdict::Clean,
        ),
        (
            "rust header string".to_string(),
            "src/client.rs",
            ["let header = \"", &header, "YOUR_API_KEY\";\n"].concat(),
            Verdict::Clean,
        ),
        (
            "typescript header string".to_string(),
            "src/client.ts",
            ["const header = \"", &header, "YOUR_API_KEY\";\n"].concat(),
            Verdict::Clean,
        ),
        (
            "yaml header string".to_string(),
            "deploy/app.yaml",
            ["header: \"", &header, "YOUR_API_KEY\"\n"].concat(),
            Verdict::Clean,
        ),
    ];
    check(rows);
}

#[test]
fn authorization_header_controls_stay_withheld() {
    let real = real();
    let header = ["Author", "ization: Bearer "].concat();
    let rows = vec![
        (
            "real bearer token".to_string(),
            "requests.http",
            ["GET /\n", &header, &real, &real[..12], "\n"].concat(),
            Verdict::Withheld,
        ),
        (
            "camel case token word".to_string(),
            "docs/api.md",
            [&header, "YourAccessToken\n"].concat(),
            Verdict::Withheld,
        ),
        (
            "placeholder then quoted payload".to_string(),
            "src/client.ts",
            [
                "const header = \"",
                &header,
                "your_token\" + \"",
                &real,
                "\";\n",
            ]
            .concat(),
            Verdict::Withheld,
        ),
        (
            "basic credentials".to_string(),
            "docs/api.md",
            [&header.replace("Bearer", "Basic"), &real, "==\n"].concat(),
            Verdict::Withheld,
        ),
    ];
    check(rows);
}

#[test]
fn vendor_prefixed_fill_ins_are_admitted() {
    let header = ["Author", "ization: Bearer "].concat();
    let mut rows = vec![
        (
            "markdown header with vendor prefix".to_string(),
            "docs/api.md",
            ["```\n", &header, "rr_your_api_key\n```\n"].concat(),
            Verdict::Clean,
        ),
        (
            "markdown header with two-part vendor prefix".to_string(),
            "docs/api.md",
            [
                "curl -H \"",
                &header,
                "sk_live_YOUR_SECRET_KEY\" https://api.example.com\n",
            ]
            .concat(),
            Verdict::Clean,
        ),
    ];
    rows.extend(in_every_language(
        "vendor prefixed fill-in",
        "sk_live_your_key_here",
        Verdict::Clean,
    ));
    check(rows);
}

#[test]
fn vendor_prefixed_fill_in_controls_stay_withheld() {
    let real = real();
    let mixed = mixed_letters();
    let header = ["Author", "ization: Bearer "].concat();
    let mut rows = Vec::new();
    for (id, value) in [
        ("real value after fill-in", ["rr_your_", &real].concat()),
        ("mixed letters after fill-in", ["rr_your_", &mixed].concat()),
        ("long random prefix", [real.as_str(), "_your_key"].concat()),
        ("three-part prefix", "abc_def_ghi_your_key".to_string()),
        ("fill-in then digits", "rr_your_key_2024".to_string()),
    ] {
        rows.push((
            format!("{id} header"),
            "docs/api.md",
            [&header, &value, "\n"].concat(),
            Verdict::Withheld,
        ));
        rows.extend(in_every_language(id, &value, Verdict::Withheld));
    }
    check(rows);
}

#[test]
fn placeholder_glued_to_an_opening_quote_stays_withheld() {
    let real = real();
    let key = ["API_", "TOKEN="].concat();
    let forms = [
        ("dollar name", ["$TOKEN_PREFIX\"", &real, ")\""].concat()),
        ("braced name", ["${TOKEN_PREFIX}\"", &real, ")\""].concat()),
        ("command name", ["$(TOKEN_PREFIX)'", &real, "]'"].concat()),
    ];
    let mut rows = Vec::new();
    for (form, value) in &forms {
        for (path, lead) in [
            (".env", ""),
            ("deploy/run.sh", "export "),
            ("Dockerfile", "ENV "),
            ("docker-compose.yml", "      - "),
        ] {
            rows.push((
                format!("{form} {path}"),
                path,
                [lead, &key, value, "\n"].concat(),
                Verdict::Withheld,
            ));
        }
    }
    let upper = secret_word().to_uppercase();
    rows.push((
        "reference closing an enclosing rust literal".to_string(),
        "src/compose.rs",
        ["let compose = \"API_", &upper, "=$API_", &upper, "\";\n"].concat(),
        Verdict::Clean,
    ));
    rows.push((
        "apostrophe inside an earlier literal".to_string(),
        "src/compose.ts",
        [
            "const args = [\"it's set\", \"API_",
            &upper,
            "=$API_",
            &upper,
            "\"];\n",
        ]
        .concat(),
        Verdict::Clean,
    ));
    rows.push((
        "reference quoted inside a single-quoted command".to_string(),
        "src/compose.ts",
        [
            "const cmd = 'echo \"API_",
            &upper,
            "=$API_",
            &upper,
            "\"';\n",
        ]
        .concat(),
        Verdict::Clean,
    ));
    rows.push((
        "glued literal inside a single-quoted command".to_string(),
        "src/compose.ts",
        ["const cmd = '", &key, "$TOKEN_PREFIX\"", &real, "\"';\n"].concat(),
        Verdict::Withheld,
    ));
    rows.push((
        "double quote inside an earlier single-quoted literal".to_string(),
        "deploy/run.sh",
        ["echo 'say \"hi'; ", &key, "$TOKEN_PREFIX\"", &real, "\"\n"].concat(),
        Verdict::Withheld,
    ));
    let reference = ["\"", &key, "${API_", &upper, "}\""].concat();
    rows.push((
        "contraction before a quoted reference in markdown".to_string(),
        "docs/setup.md",
        ["Don't hardcode ", &reference, " in scripts.\n"].concat(),
        Verdict::Clean,
    ));
    rows.push((
        "contraction before a quoted reference in a shell comment".to_string(),
        "deploy/run.sh",
        ["# Don't hardcode ", &reference, " in scripts.\n"].concat(),
        Verdict::Clean,
    ));
    let filler = "a".repeat(4097);
    rows.push((
        "glued literal past the line bound".to_string(),
        "deploy/run.sh",
        ["# ", &filler, " ", &key, "${TOKEN_PREFIX}\"", &real, "\"\n"].concat(),
        Verdict::Withheld,
    ));
    rows.push((
        "quoted reference past the line bound".to_string(),
        "deploy/run.sh",
        ["# ", &filler, " ", &key, "${TOKEN_PREFIX}\" here\n"].concat(),
        Verdict::Clean,
    ));
    rows.push((
        "mismatched quote after a quoted reference".to_string(),
        "deploy/run.sh",
        ["export ", &key, "\"${TOKEN_PREFIX}'", &real, "'\"\n"].concat(),
        Verdict::Withheld,
    ));
    rows.push((
        "apostrophe inside a quoted fill-in".to_string(),
        "src/probe.js",
        ["const api_", &upper, " = \"your-org's-key\";\n"].concat(),
        Verdict::Clean,
    ));
    check(rows);
}

#[test]
fn dollar_names_that_do_not_read_as_references_stay_withheld() {
    let random_upper = ["$K7Q2", "PZ9X", "W4M8"].concat();
    let random_letters = ["$QZXW", "VKPL", "MRTB"].concat();
    let random_with_pwd = ["$K7Q2", "PWD", "Z9XW4M8"].concat();
    let random_with_key = ["$Q8", "KEY", "7ZP4W2M"].concat();
    let mut rows = Vec::new();
    for value in [
        &random_upper,
        &random_letters,
        &random_with_pwd,
        &random_with_key,
    ] {
        rows.extend(in_every_language(value, value, Verdict::Withheld));
        rows.push((
            format!("{value} toml"),
            "config/app.toml",
            ["api_key = \"", value, "\"\n"].concat(),
            Verdict::Withheld,
        ));
        rows.push((
            format!("{value} uri"),
            "deploy/app.yaml",
            ["url: postgres://app:", value, "@prod-db/app\n"].concat(),
            Verdict::Withheld,
        ));
    }
    rows.push((
        "command around random upper".to_string(),
        "deploy/app.yaml",
        ["api_key: \"$(", &random_upper[1..], ")\"\n"].concat(),
        Verdict::Withheld,
    ));
    check(rows);
}

#[test]
fn authorization_header_admits_only_strict_fill_ins() {
    let real = real();
    let header = ["Author", "ization: Bearer "].concat();
    let rows = vec![
        (
            "your then real body".to_string(),
            "docs/api.md",
            [&header, "your_", &real, "\n"].concat(),
            Verdict::Withheld,
        ),
        (
            "placeholder word against a real host".to_string(),
            "docs/api.md",
            [
                "curl -H \"",
                &header,
                "changeme\" https://api.prod-billing.net/v1\n",
            ]
            .concat(),
            Verdict::Withheld,
        ),
        (
            "dashed fill-in".to_string(),
            "docs/api.md",
            [&header, "your-api-key\n"].concat(),
            Verdict::Clean,
        ),
    ];
    check(rows);
}

#[test]
fn uri_user_token_beside_a_variable_password_stays_withheld() {
    let real = real();
    let password = password_word().to_uppercase();
    let rows = vec![
        (
            "real token as user".to_string(),
            "deploy/app.yaml",
            [
                "url: https://",
                &real,
                ":$API_",
                &password,
                "@api.prod-billing.net/v1\n",
            ]
            .concat(),
            Verdict::Withheld,
        ),
        (
            "variable user and password".to_string(),
            "deploy/app.yaml",
            [
                "url: postgres://${DB_USER}:${DB_",
                &password,
                "}@db.internal/app\n",
            ]
            .concat(),
            Verdict::Clean,
        ),
    ];
    check(rows);
}

#[test]
fn marker_opening_an_unclosed_template_literal_stays_withheld() {
    let real = real();
    let rows = vec![
        (
            "typescript template spanning lines".to_string(),
            "src/redact.ts",
            ["const api", "Sec", "ret = `[hidden]\n", &real, "\n`;\n"].concat(),
            Verdict::Withheld,
        ),
        (
            "javascript template spanning lines".to_string(),
            "src/redact.js",
            [
                "const api",
                "Sec",
                "ret = `***REDACTED***\n",
                &real,
                "\n`;\n",
            ]
            .concat(),
            Verdict::Withheld,
        ),
    ];
    check(rows);
}

#[test]
fn placeholder_closing_an_earlier_line_literal_is_admitted() {
    let real = real();
    let api = ["API_", "KEY"].concat();
    let token = ["TO", "KEN"].concat();
    let first = [&api, "=${", &api, "}\n"].concat();
    let last = [&token, "=${", &token, "}"].concat();
    let rows = vec![
        (
            "python triple-quoted template".to_string(),
            "src/env_template.py",
            ["ENV = \"\"\"", &first, &last, "\"\"\"\nprint(ENV)\n"].concat(),
            Verdict::Clean,
        ),
        (
            "python triple-quoted template inside a call".to_string(),
            "src/env_template.py",
            ["render(\"\"\"", &first, &last, "\"\"\")\n"].concat(),
            Verdict::Clean,
        ),
        (
            "javascript backslash-continued string".to_string(),
            "src/env.js",
            [
                "const env = \"",
                &api,
                "=${",
                &api,
                "} \\\n",
                &last,
                "\";\n",
            ]
            .concat(),
            Verdict::Clean,
        ),
        (
            "shell multi-line double-quoted assignment".to_string(),
            "deploy/env.sh",
            [
                "export ENV_BLOCK=\"",
                &api,
                "=$",
                &api,
                "\n",
                &token,
                "=$",
                &token,
                "\"\nprintenv ENV_BLOCK\n",
            ]
            .concat(),
            Verdict::Clean,
        ),
        (
            "yaml double-quoted scalar".to_string(),
            "deploy/app.yaml",
            ["env: \"", &first, "  ", &last, "\"\nname: app\n"].concat(),
            Verdict::Clean,
        ),
        (
            "python template with a glued payload".to_string(),
            "src/env_template.py",
            [
                "ENV = \"\"\"",
                &first,
                &last,
                "\"",
                &real,
                "\"\n\"\"\"\nprint(ENV)\n",
            ]
            .concat(),
            Verdict::Withheld,
        ),
        (
            "python template closed then a quoted payload".to_string(),
            "src/env_template.py",
            ["ENV = \"\"\"", &first, &last, "\"\"\" + \"", &real, "\"\n"].concat(),
            Verdict::Withheld,
        ),
    ];
    check(rows);
}

#[test]
fn lifetimes_at_a_config_like_rust_path_do_not_open_literals() {
    let upper = ["TO", "KEN"].concat();
    let rows = vec![(
        "reference closing a literal between lifetimes".to_string(),
        "src/config.rs",
        [
            "fn pick<'a>(m: &'a Env) -> &'a str { m.get(\"API_",
            &upper,
            "=$API_",
            &upper,
            "\").or(m.get(\"fallbackname\")).as_ref::<'a>() }\n",
        ]
        .concat(),
        Verdict::Clean,
    )];
    check(rows);
}

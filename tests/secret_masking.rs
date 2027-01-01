#![cfg(feature = "server")]

use std::path::Path;
use std::sync::Arc;

use parking_lot::Mutex;
use serde_json::{Value, json};
use symforge::codemode::{CodeModeRunner, LocalCodeBackend};
use symforge::live_index::LiveIndex;
use symforge::process_util::hidden_command;
use symforge::protocol::SymForgeServer;
use symforge::watcher::WatcherInfo;
use tempfile::TempDir;

fn synthetic(seed: u64, len: usize) -> String {
    const ALPHABET: &[u8] = b"Qm7XkR2vTz9WbN4pLs8HdJ3cYf6GhK5t";
    let mut state = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
    (0..len)
        .map(|index| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let pick = ((state >> 33) as usize + index * 7) % ALPHABET.len();
            ALPHABET[pick] as char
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

fn provider_token(seed: u64) -> String {
    const DIGITS: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    let body = synthetic(seed, 30);
    let mut value = crc32(body.as_bytes());
    let mut sum = [b'0'; 6];
    for slot in sum.iter_mut().rev() {
        *slot = DIGITS[(value % 62) as usize];
        value /= 62;
    }
    format!(
        "{}{}_{body}{}",
        "g",
        "hp",
        String::from_utf8(sum.to_vec()).unwrap()
    )
}

fn pw() -> String {
    ["pass", "word"].concat()
}

fn upper_pw() -> String {
    ["DB_PASS", "WORD"].concat()
}

fn pk() -> String {
    ["PRIVATE", " KEY"].concat()
}

fn write(root: &Path, path: &str, text: &str) {
    let full = root.join(path);
    std::fs::create_dir_all(full.parent().unwrap()).unwrap();
    std::fs::write(full, text).unwrap();
}

fn run(root: &Path, code: &str) -> Value {
    let backend = LocalCodeBackend::open_read_only(root).expect("open index");
    serde_json::to_value(CodeModeRunner::default().execute(code, &backend)).unwrap()
}

fn assert_no_window(output: &str, value: &str) {
    let bytes = value.as_bytes();
    for window in bytes.windows(4.min(bytes.len())) {
        let window = std::str::from_utf8(window).unwrap();
        assert!(
            !output.contains(window),
            "output holds a 4-byte window of a generated secret value"
        );
    }
}

fn rows(value: &Value) -> Vec<&Value> {
    let mut found = Vec::new();
    let mut stack = vec![value];
    while let Some(next) = stack.pop() {
        match next {
            Value::Array(items) => stack.extend(items),
            Value::Object(map) => {
                if map.contains_key("path") && map.contains_key("line") {
                    found.push(next);
                }
                stack.extend(map.values());
            }
            _ => {}
        }
    }
    found
}

#[test]
fn dotenv_is_indexed_searchable_and_served_masked() {
    let root = TempDir::new().unwrap();
    let value = synthetic(1, 24);
    let key = upper_pw();
    let text = format!("{key}={value}\n# comment stays\nDB_USER=${{USER_NAME}}\n");
    write(root.path(), ".env", &text);
    let output = run(
        root.path(),
        &format!(
            "hits = search_text(query=\"{}\")\nfile = file_content(path=\".env\")\n[hits, file]",
            &value[5..11]
        ),
    );
    let serialized = output.to_string();
    assert_no_window(&serialized, &value);
    let hits = rows(&output["value"][0]);
    let hit = hits
        .iter()
        .find(|row| row["path"] == ".env")
        .unwrap_or_else(|| panic!("search inside the masked value must hit .env: {output}"));
    assert_eq!(hit["line"], 1);
    let preview = hit["preview"].as_str().unwrap();
    assert!(
        preview.starts_with(&format!("{key}={}", "*".repeat(24))),
        "{preview}"
    );
    let content = output["value"][1]["content"].as_str().unwrap_or_default();
    assert_eq!(content.len(), text.len());
    assert!(
        content.contains(&format!("{key}={}", "*".repeat(24))),
        "{output}"
    );
    assert!(content.contains("# comment stays"), "{content}");
    assert!(content.contains("DB_USER=${USER_NAME}"), "{content}");
}

#[test]
fn code_mode_search_for_credential_key_returns_masked_continuation() {
    let root = TempDir::new().unwrap();
    let value = synthetic(67, 24);
    let key = upper_pw();
    write(root.path(), ".env", &format!("{key}: |\n  {value}\n"));

    let output = run(root.path(), &format!("search_text(query=\"{key}\")"));
    assert_no_window(&output.to_string(), &value);
    let hit = rows(&output["value"])
        .into_iter()
        .find(|row| row["path"] == ".env" && row["line"] == 2)
        .expect("a literal key query must include the credential continuation");
    assert!(hit["preview"].as_str().unwrap().contains(&"*".repeat(24)));
}

#[test]
fn mask_covers_value_past_the_rule_match() {
    let root = TempDir::new().unwrap();
    let generic = format!("{}#{}", synthetic(2, 14), synthetic(3, 9));
    let tok = format!("{}-extra{}", provider_token(4), synthetic(5, 5));
    let spaced = format!(
        "{} {} {}",
        synthetic(6, 9),
        synthetic(7, 9),
        synthetic(8, 9)
    );
    let tk = ["to", "ken"].concat();
    let text = format!(
        "{tk}={generic}\nGITHUB = \"{tok}\"\n{p} = \"{spaced}\"\n",
        p = pw()
    );
    write(root.path(), "config/app.conf", &text);
    let output = run(root.path(), "file_content(path=\"config/app.conf\")");
    let content = output["value"]["content"].as_str().unwrap();
    assert_eq!(content.len(), text.len(), "{content}");
    for value in [&generic, &tok, &spaced] {
        assert_no_window(content, value);
    }
    let stars = |value: &str| "*".repeat(value.len());
    assert!(
        content.contains(&format!("{tk}={}\n", stars(&generic))),
        "{content}"
    );
    assert!(
        content.contains(&format!("GITHUB = \"{}\"", stars(&tok))),
        "{content}"
    );
    assert!(
        content.contains(&format!("{} = \"{}\"", pw(), stars(&spaced))),
        "{content}"
    );
}

#[test]
fn private_key_body_masked_line_for_line() {
    let root = TempDir::new().unwrap();
    let body: Vec<String> = (0..12).map(|line| synthetic(20 + line, 64)).collect();
    let begin = format!("-----BEGIN RSA {}-----", pk());
    let end = format!("-----END RSA {}-----", pk());
    let pem = format!("{begin}\n{}\n{end}\nafter = 1\n", body.join("\n"));
    write(root.path(), "deploy/notes.txt", &pem);
    let open_body = synthetic(40, 64);
    let open_begin = format!("-----BEGIN {}-----", pk());
    write(
        root.path(),
        "deploy/open.txt",
        &format!("{open_begin}\n{open_body}\n{open_body}\n"),
    );
    let output = run(
        root.path(),
        "[file_content(path=\"deploy/notes.txt\"), file_content(path=\"deploy/open.txt\")]",
    );
    let content = output["value"][0]["content"].as_str().unwrap();
    for line in &body {
        assert_no_window(content, line);
    }
    let lines: Vec<&str> = content.lines().collect();
    assert_eq!(lines.len(), pem.lines().count());
    assert_eq!(lines[0], begin);
    assert_eq!(lines[13], end);
    assert_eq!(lines[14], "after = 1");
    assert!(
        lines[1..13].iter().all(|line| *line == "*".repeat(64)),
        "{content}"
    );
    let open = output["value"][1]["content"].as_str().unwrap();
    assert_no_window(open, &open_body);
    assert!(open.starts_with(&format!("{open_begin}\n")), "{open}");
}

#[test]
fn more_than_eleven_secrets_in_one_file_all_masked() {
    let root = TempDir::new().unwrap();
    let values: Vec<String> = (0..20).map(|index| synthetic(100 + index, 28)).collect();
    let tk = ["to", "ken"].concat();
    let text: String = values
        .iter()
        .enumerate()
        .map(|(index, value)| format!("field{index}_{tk} = \"{value}\"\n"))
        .collect();
    write(root.path(), "src/many.py", &text);
    let output = run(root.path(), "file_content(path=\"src/many.py\")");
    let content = output["value"]["content"].as_str().unwrap();
    for value in &values {
        assert_no_window(content, value);
    }
    assert_eq!(content.matches(&"*".repeat(28)).count(), 20, "{content}");
}

fn secret_window(token: &str) -> String {
    assert!(
        token.len() >= 8,
        "generated value is shorter than a 4-byte window"
    );
    token[4..8].to_string()
}

fn plant_receipt_project_ids(value: &mut Value, window: &str) {
    let receipts = value
        .get_mut("receipts")
        .and_then(Value::as_array_mut)
        .expect("receipts");
    assert!(!receipts.is_empty(), "receipts");
    for receipt in receipts {
        let slot = receipt
            .pointer_mut("/project/project_id")
            .expect("receipts.project.project_id");
        let current = slot.as_str().expect("project_id string").to_string();
        *slot = Value::String(format!("{current}{window}"));
    }
}

fn project_ids_contain_window(value: &Value, window: &str) -> bool {
    value["receipts"]
        .as_array()
        .expect("receipts")
        .iter()
        .all(|receipt| {
            receipt["project"]["project_id"]
                .as_str()
                .is_some_and(|id| id.contains(window))
        })
}

fn expect_secret_window_panic(output: &str, token: &str) {
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        assert_no_window(output, token);
    }))
    .is_err();
    assert!(panicked, "assert_no_window did not fire");
}

fn expect_clean_then_raw_suffix_panics(base: &str, window: &str, token: &str) {
    let already = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        assert_no_window(base, token);
    }))
    .is_err();
    assert!(!already, "serialization already held a window");
    let mut raw = base.to_string();
    raw.push_str(window);
    expect_secret_window_panic(&raw, token);
}

const PROJECT_ID_PLACEHOLDER: &str = "<project-id>";

/// Serializes a copy with only `receipts[*].project.project_id` replaced: it hashes the temp
/// root, so it can match a token window by chance.
fn without_project_ids(value: &Value, token: &str) -> String {
    assert_no_window(PROJECT_ID_PLACEHOLDER, token);
    let mut copy = value.clone();
    for receipt in copy["receipts"].as_array_mut().expect("receipts") {
        let slot = receipt
            .pointer_mut("/project/project_id")
            .expect("receipts.project.project_id");
        *slot = Value::String(PROJECT_ID_PLACEHOLDER.to_string());
    }
    copy.to_string()
}

#[test]
fn value_shaped_json_key_is_masked_and_not_a_symbol_name() {
    let root = TempDir::new().unwrap();
    let tok = provider_token(9);
    write(
        root.path(),
        "data/keys.json",
        &format!("{{\n  \"{tok}\": \"ordinary\",\n  \"plain\": 1\n}}\n"),
    );
    let output = run(
        root.path(),
        "[file_content(path=\"data/keys.json\"), file_context(path=\"data/keys.json\")]",
    );
    let window = secret_window(&tok);
    assert!(output.to_string().contains("plain"), "plain key missing");

    let mut content_leak = output.clone();
    let content = content_leak["value"][0]["content"]
        .as_str()
        .expect("value content")
        .to_string();
    content_leak["value"][0]["content"] = Value::String(format!("{content}{window}"));
    expect_secret_window_panic(&without_project_ids(&content_leak, &tok), &tok);

    // notices is an array of objects. The window is written to notices[0].withheld[0].path.
    let mut notice_leak = output.clone();
    notice_leak["notices"] = json!([
        {
            "call": 1,
            "op": "file_content",
            "omitted_rows": 0,
            "withheld_files": 0,
            "unparsed_files": 0,
            "withheld": [
                {
                    "contract_version": 1,
                    "path": window,
                    "policy_version": 1,
                    "findings": []
                }
            ]
        }
    ]);
    expect_secret_window_panic(&without_project_ids(&notice_leak, &tok), &tok);

    let mut keyed = output.clone();
    keyed
        .pointer_mut("/value/0")
        .and_then(Value::as_object_mut)
        .expect("value object")
        .insert(window.clone(), json!(1));
    expect_secret_window_panic(&without_project_ids(&keyed, &tok), &tok);

    expect_clean_then_raw_suffix_panics(&without_project_ids(&output, &tok), &window, &tok);

    let mut collided = output.clone();
    plant_receipt_project_ids(&mut collided, &window);
    assert!(
        project_ids_contain_window(&collided, &window),
        "project_id was not given a window"
    );
    assert_no_window(&without_project_ids(&collided, &tok), &tok);
    assert_no_window(&without_project_ids(&output, &tok), &tok);
}

#[test]
fn every_output_surface_masks() {
    let root = TempDir::new().unwrap();
    let value = synthetic(11, 32);
    let tok = provider_token(12);
    let ak = ["API", "_KEY"].concat();
    write(
        root.path(),
        "src/service.py",
        &format!(
            "{ak} = \"{value}\"\nGITHUB = \"{tok}\"\n\ndef connect():\n    return {ak} + GITHUB\n\ndef caller():\n    return connect()\n"
        ),
    );
    write(
        root.path(),
        ".env",
        &format!("SERVICE_{} = {value}\n", ["TO", "KEN"].concat()),
    );
    for code in [
        format!("search_text(query=\"{}\", context=2)", &value[3..9]),
        format!("search_text(query=\"{ak}\", context=3)"),
        "file_content(path=\"src/service.py\")".to_string(),
        "file_content(path=\".env\")".to_string(),
        "get_symbol(path=\"src/service.py\", name=\"connect\")".to_string(),
        "file_context(path=\"src/service.py\")".to_string(),
        "symbol_context(path=\"src/service.py\", name=\"connect\")".to_string(),
        "inspect_match(path=\"src/service.py\", line=1)".to_string(),
        "inspect_match(path=\".env\", line=1)".to_string(),
        "find_references(name=\"connect\", context=3)".to_string(),
        format!("search_symbols(query=\"{ak}\")"),
        "repo_map()".to_string(),
    ] {
        let output = run(root.path(), &code);
        let serialized = output.to_string();
        assert_no_window(&serialized, &value);
        assert_no_window(&serialized, &tok);
        assert!(
            !serialized.contains("policy_withheld"),
            "{code} must answer, not refuse: {serialized}"
        );
    }
}

#[test]
fn regex_hitting_only_inside_a_secret_reports_path_and_line() {
    let root = TempDir::new().unwrap();
    let value = synthetic(13, 30);
    write(
        root.path(),
        "src/conn.py",
        &format!("import os\n{} = \"{value}\"\n", pw()),
    );
    let output = run(
        root.path(),
        &format!("search_text(query=\"{}\")", &value[10..18]),
    );
    let serialized = output.to_string();
    assert_no_window(&serialized, &value);
    let hits = rows(&output["value"]);
    let hit = hits
        .iter()
        .find(|row| row["path"] == "src/conn.py")
        .unwrap_or_else(|| panic!("hit inside a secret must report its location: {output}"));
    assert_eq!(hit["line"], 2);
    let preview = hit["preview"].as_str().unwrap();
    assert!(preview.contains(&"*".repeat(30)), "{preview}");
    assert!(preview.contains("masked secret"), "{preview}");
    assert!(preview.contains("secret.context-assignment"), "{preview}");
}

#[test]
fn structural_search_matches_inside_secret_string_and_renders_masked() {
    let root = TempDir::new().unwrap();
    let value = synthetic(14, 30);
    write(
        root.path(),
        "src/conf.py",
        &format!(
            "def load():\n    {p} = \"{value}\"\n    return {p}\n",
            p = pw()
        ),
    );
    let output = run(
        root.path(),
        &format!(
            "search_text(query=\"{} = $V\", structural=True, language=\"python\")",
            pw()
        ),
    );
    let serialized = output.to_string();
    assert_no_window(&serialized, &value);
    let hits = rows(&output["value"]);
    assert!(
        hits.iter()
            .any(|row| row["path"] == "src/conf.py" && row["line"] == 2),
        "{output}"
    );
}

#[test]
fn credential_alias_spelling_is_served_masked_not_refused() {
    let root = TempDir::new().unwrap();
    let value = synthetic(15, 24);
    let aws_key = ["aws_secret", "_access_key"].concat();
    write(root.path(), ".env", &format!("{}={value}\n", upper_pw()));
    write(
        root.path(),
        ".aws/credentials",
        &format!("[default]\n{aws_key} = {value}\n"),
    );
    let alias = run(root.path(), "file_content(path=\".aws//credentials\")").to_string();
    assert_no_window(&alias, &value);
    assert!(alias.contains("retry with `.aws/credentials`"), "{alias}");
    assert!(!alias.contains("withheld"), "{alias}");
    let output = run(root.path(), "file_content(path=\".aws/credentials\")");
    let serialized = output.to_string();
    assert_no_window(&serialized, &value);
    assert!(
        serialized.contains(&format!("{aws_key} = {}", "*".repeat(24))),
        "{serialized}"
    );
    if cfg!(windows) {
        let output = run(root.path(), "file_content(path=\".ENV\")");
        let serialized = output.to_string();
        assert_no_window(&serialized, &value);
        assert!(serialized.contains(".env"), "{serialized}");
        assert!(!serialized.contains("withheld"), "{serialized}");
    }
}

#[test]
fn masked_offsets_are_true() {
    let root = TempDir::new().unwrap();
    let value = synthetic(16, 40);
    let text = format!(
        "def before():\n    pass\n\n{} = \"{value}\"\n\ndef after():\n    pass\n",
        ["api", "_key"].concat()
    );
    write(root.path(), "src/offsets.py", &text);
    let output = run(
        root.path(),
        "[file_content(path=\"src/offsets.py\"), get_symbol(path=\"src/offsets.py\", name=\"after\")]",
    );
    let content = output["value"][0]["content"].as_str().unwrap();
    assert_eq!(content.len(), text.len());
    let newlines = |text: &str| -> Vec<usize> {
        text.bytes()
            .enumerate()
            .filter_map(|(at, byte)| (byte == b'\n').then_some(at))
            .collect()
    };
    assert_eq!(newlines(content), newlines(&text));
    let symbol = output["value"][1].to_string();
    assert!(symbol.contains("def after"), "{symbol}");
}

fn git(root: &Path, args: &[&str]) {
    let status = hidden_command("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(args)
        .current_dir(root)
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

fn server_for(root: &Path) -> SymForgeServer {
    let canonical = root.canonicalize().unwrap();
    SymForgeServer::new(
        LiveIndex::load(&canonical).expect("load index"),
        "masking-test".to_string(),
        Arc::new(Mutex::new(WatcherInfo::default())),
        Some(canonical),
        None,
    )
}

async fn mcp_text(server: &SymForgeServer, tool: &str, params: Value) -> String {
    let result = server
        .dispatch_tool_result_for_tests(tool, params)
        .await
        .expect("MCP result");
    serde_json::to_string(&result).unwrap()
}

#[tokio::test]
async fn secret_shaped_query_runs_and_its_echo_is_masked() {
    let root = TempDir::new().unwrap();
    let tok = provider_token(17);
    write(
        root.path(),
        "src/client.py",
        &format!("GITHUB = \"{tok}\"\n"),
    );
    let server = server_for(root.path());
    let text = mcp_text(&server, "search_text", json!({"query": tok})).await;
    assert!(text.contains("src/client.py"), "{text}");
    assert!(!text.contains("rejected"), "{text}");
    assert_no_window(&text, &tok);
}

#[tokio::test]
async fn mcp_surfaces_answer_secret_files_masked() {
    let root = TempDir::new().unwrap();
    let value = synthetic(18, 30);
    let ak = ["api", "_key"].concat();
    write(root.path(), "src/plain.py", "def plain():\n    return 1\n");
    git(root.path(), &["init", "-q", "-b", "main"]);
    git(root.path(), &["add", "-A"]);
    git(root.path(), &["commit", "-q", "-m", "base"]);
    write(
        root.path(),
        "src/probe.py",
        &format!("def probe():\n    {ak} = \"{value}\"\n    return {ak}\n"),
    );
    write(root.path(), ".env", &format!("{}={value}\n", upper_pw()));
    let server = server_for(root.path());
    for (tool, params) in [
        ("get_file_content", json!({"path": "src/probe.py"})),
        (
            "get_file_content",
            json!({"path": "src/probe.py", "start_line": 2, "end_line": 2}),
        ),
        (
            "get_file_content",
            json!({"path": "src/probe.py", "around_line": 2}),
        ),
        ("get_file_content", json!({"path": ".env"})),
        (
            "get_symbol",
            json!({"path": "src/probe.py", "name": "probe"}),
        ),
        (
            "get_symbol",
            json!({"targets": [{"path": "src/probe.py", "name": "probe"}, {"path": ".env"}]}),
        ),
        ("get_file_context", json!({"path": "src/probe.py"})),
        ("get_symbol_context", json!({"name": "probe"})),
        ("find_references", json!({"name": "probe"})),
        ("inspect_match", json!({"path": "src/probe.py", "line": 2})),
        ("analyze_file_impact", json!({"path": "src/probe.py"})),
        ("search_text", json!({"query": &value[4..12], "context": 2})),
        ("what_changed", json!({})),
        ("diff_symbols", json!({"base": "HEAD"})),
        ("get_repo_map", json!({})),
    ] {
        let text = mcp_text(&server, tool, params.clone()).await;
        assert_no_window(&text, &value);
        assert!(
            !text.contains("withheld by admission policy"),
            "{tool} {params} must answer, not refuse: {text}"
        );
        assert!(!text.contains("Invalid request"), "{tool} {params}: {text}");
    }
}

#[tokio::test]
async fn edits_keep_masked_values_and_write_the_real_ones() {
    let root = TempDir::new().unwrap();
    let value = synthetic(19, 30);
    let ak = ["api", "_key"].concat();
    write(
        root.path(),
        "src/probe.py",
        &format!(
            "def probe():\n    {ak} = \"{value}\"\n    return {ak}\n\n\ndef other():\n    return 1\n"
        ),
    );
    let server = server_for(root.path());
    let text = mcp_text(
        &server,
        "replace_symbol_body",
        json!({"path": "src/probe.py", "name": "other", "new_body": "def other():\n    return 2\n", "dry_run": false}),
    )
    .await;
    assert_no_window(&text, &value);
    let disk = std::fs::read_to_string(root.path().join("src/probe.py")).unwrap();
    assert!(disk.contains(&format!("{ak} = \"{value}\"")), "{text}");
    assert!(disk.contains("return 2"), "{text}");

    let served = mcp_text(
        &server,
        "get_symbol",
        json!({"path": "src/probe.py", "name": "probe"}),
    )
    .await;
    assert_no_window(&served, &value);
    let stars = "*".repeat(30);
    let text = mcp_text(
        &server,
        "replace_symbol_body",
        json!({"path": "src/probe.py", "name": "probe", "new_body": format!("def probe():\n    {ak} = \"{stars}\"\n    return {ak} + \"!\"\n"), "dry_run": false}),
    )
    .await;
    assert_no_window(&text, &value);
    let disk = std::fs::read_to_string(root.path().join("src/probe.py")).unwrap();
    assert!(disk.contains(&format!("{ak} = \"{value}\"")), "{text}");
    assert!(disk.contains(&format!("return {ak} + \"!\"")), "{text}");
    assert!(!disk.contains(&stars), "{disk:?}");
}

fn probe_fixture(seed: u64) -> (TempDir, String, String) {
    let root = TempDir::new().unwrap();
    let value = synthetic(seed, 30);
    let ak = ["api", "_key"].concat();
    write(
        root.path(),
        "src/probe.py",
        &format!(
            "def probe():\n    {ak} = \"{value}\"\n    return {ak}\n\n\ndef other():\n    return 1\n"
        ),
    );
    (root, value, ak)
}

fn disk_probe(root: &Path) -> String {
    std::fs::read_to_string(root.join("src/probe.py")).unwrap()
}

#[tokio::test]
async fn edit_keeping_masked_run_in_place_writes_real_value() {
    let (root, value, ak) = probe_fixture(41);
    let server = server_for(root.path());
    let steps = [
        (
            "edit_within_symbol",
            json!({"path": "src/probe.py", "name": "probe", "old_text": format!("return {ak}"), "new_text": format!("return {ak}.strip()"), "dry_run": false}),
            format!("return {ak}.strip()"),
        ),
        (
            "batch_edit",
            json!({"edits": [{"path": "src/probe.py", "name": "probe", "operation": {"type": "edit_within", "old_text": ".strip()", "new_text": ".lower()"}}], "dry_run": false}),
            format!("return {ak}.lower()"),
        ),
        (
            "insert_symbol",
            json!({"path": "src/probe.py", "name": "probe", "content": "def added():\n    return 3\n", "dry_run": false}),
            "def added():".to_string(),
        ),
        (
            "delete_symbol",
            json!({"path": "src/probe.py", "name": "other", "dry_run": false}),
            "def probe():".to_string(),
        ),
    ];
    for (tool, params, expected) in steps {
        let text = mcp_text(&server, tool, params).await;
        assert_no_window(&text, &value);
        let disk = disk_probe(root.path());
        assert!(
            disk.contains(&format!("{ak} = \"{value}\"")),
            "{tool} must write the real value back: {text}"
        );
        assert!(disk.contains(&expected), "{tool} did not apply: {text}");
        assert!(!disk.contains("****"), "{tool} wrote a marker run");
    }
    assert!(!disk_probe(root.path()).contains("def other"));
}

#[tokio::test]
async fn edit_replacing_masked_value_with_env_lookup_writes_as_given() {
    let (root, value, ak) = probe_fixture(42);
    let server = server_for(root.path());
    let stars = "*".repeat(30);
    let text = mcp_text(
        &server,
        "edit_within_symbol",
        json!({"path": "src/probe.py", "name": "probe", "old_text": format!("\"{stars}\""), "new_text": "os.environ[\"API_KEY\"]", "dry_run": false}),
    )
    .await;
    assert_no_window(&text, &value);
    let disk = disk_probe(root.path());
    assert!(
        disk.contains(&format!("{ak} = os.environ[\"API_KEY\"]")),
        "{text}"
    );
    assert_no_window(&disk, &value);
    let listed = run(root.path(), "secret_findings(path_prefix=\"src/probe.py\")");
    assert!(rows(&listed).is_empty(), "{listed}");
}

#[tokio::test]
async fn moved_duplicated_or_partial_run_is_refused_with_exact_instruction() {
    let (root, value, ak) = probe_fixture(43);
    let original = disk_probe(root.path());
    let server = server_for(root.path());
    let stars = "*".repeat(30);
    let cases = [
        (
            format!("    return {ak}"),
            format!("    copy = \"{stars}\"\n    return {ak}"),
            "src/probe.py:3:",
        ),
        (
            format!("\"{}", &stars[..10]),
            "\"abc".to_string(),
            "src/probe.py:2:",
        ),
    ];
    for (old_text, new_text, location) in cases {
        let text = mcp_text(
            &server,
            "edit_within_symbol",
            json!({"path": "src/probe.py", "name": "probe", "old_text": old_text, "new_text": new_text, "dry_run": false}),
        )
        .await;
        assert_no_window(&text, &value);
        assert!(text.contains(location), "{text}");
        assert!(text.contains("from line 2"), "{text}");
        assert!(text.contains(&ak), "{text}");
        assert!(text.contains("Keep that run whole"), "{text}");
        assert!(text.contains("Nothing was written"), "{text}");
        assert_eq!(disk_probe(root.path()), original);
    }
}

#[test]
fn secret_findings_lists_every_masked_value_without_its_content() {
    let root = TempDir::new().unwrap();
    let first = synthetic(30, 26);
    let second = synthetic(31, 22);
    let third = synthetic(32, 28);
    let ak = ["api", "_key"].concat();
    write(
        root.path(),
        ".env",
        &format!(
            "{}={first}\nSERVICE_{}={second}\n",
            upper_pw(),
            ["TO", "KEN"].concat()
        ),
    );
    write(root.path(), "src/a.py", &format!("{ak} = \"{third}\"\n"));
    write(root.path(), "src/clean.py", "def clean():\n    return 1\n");
    let output = run(
        root.path(),
        "[secret_findings(), secret_findings(path_prefix=\"src\"), secret_findings(limit=1)]",
    );
    let serialized = output.to_string();
    for value in [&first, &second, &third] {
        assert_no_window(&serialized, value);
    }
    let all = &output["value"][0];
    assert_eq!(all["total"], 3, "{output}");
    assert_eq!(all["files"], 2, "{output}");
    let rows = all["findings"].as_array().unwrap();
    let located: Vec<(String, u64)> = rows
        .iter()
        .map(|row| {
            (
                row["path"].as_str().unwrap().to_string(),
                row["line"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        located,
        vec![
            (".env".to_string(), 1),
            (".env".to_string(), 2),
            ("src/a.py".to_string(), 1)
        ]
    );
    assert_eq!(rows[2]["key"], ak.as_str(), "{output}");
    assert!(
        rows[2]["id"]
            .as_str()
            .is_some_and(|id| id.starts_with("wf_")),
        "{output}"
    );
    assert!(rows[0]["id"].is_null(), "{output}");
    assert!(rows[2]["rule_id"].as_str().unwrap().starts_with("secret."));
    assert!(!rows[2]["shape"].as_str().unwrap().is_empty());
    assert_eq!(output["value"][1]["total"], 1, "{output}");
    assert_eq!(output["value"][2]["findings"].as_array().unwrap().len(), 1);
    assert_eq!(output["value"][2]["total"], 3, "{output}");
    assert_eq!(output["value"][2]["omitted_rows"], 2, "{output}");
}

#[tokio::test]
async fn status_and_health_lead_with_a_secrets_warning() {
    let root = TempDir::new().unwrap();
    let value = synthetic(33, 26);
    write(root.path(), ".env", &format!("{}={value}\n", upper_pw()));
    write(root.path(), "src/clean.py", "def clean():\n    return 1\n");
    let server = server_for(root.path());
    for tool in ["status", "health_compact", "health"] {
        let text = if tool == "status" {
            server
                .dispatch_tool_result_for_tests(tool, json!({}))
                .await
                .expect("MCP result")
                .content
                .iter()
                .filter_map(|block| block.as_text().map(|text| text.text.clone()))
                .collect::<String>()
        } else {
            server.dispatch_tool_for_tests(tool, json!({})).await
        };
        assert!(
            text.starts_with("WARNING: hardcoded secret values in 1 file (1 value)"),
            "{tool}: {text}"
        );
        assert!(text.contains("secret_findings()"), "{tool}: {text}");
        assert_no_window(&text, &value);
    }

    let clean = TempDir::new().unwrap();
    write(clean.path(), "src/clean.py", "def clean():\n    return 1\n");
    let server = server_for(clean.path());
    let text = server
        .dispatch_tool_for_tests("health_compact", json!({}))
        .await;
    assert!(text.contains("secret_dismissals"), "{text}");
    assert!(!text.contains("WARNING: hardcoded"), "{text}");
}

#[tokio::test]
async fn every_read_of_a_masked_value_names_it_ahead_of_the_rows() {
    let root = TempDir::new().unwrap();
    let value = synthetic(40, 30);
    let ak = ["api", "_key"].concat();
    write(
        root.path(),
        "src/probe.py",
        &format!("def probe():\n    {ak} = \"{value}\"\n    return check({ak})\n"),
    );
    let import_value = synthetic(42, 30);
    write(
        root.path(),
        "src/user.py",
        &format!("from probe import probe\nprobe(); {ak} = \"{import_value}\"\n"),
    );
    write(
        root.path(),
        ".env",
        &format!("{}={}\nPORT=8080\n", upper_pw(), synthetic(41, 20)),
    );
    let output = run(
        root.path(),
        "[file_content(path=\"src/probe.py\"), get_symbol(path=\"src/probe.py\", name=\"probe\"), secret_findings(min_tier=\"likely\"), secret_findings(), secret_findings(min_tier=\"provider\")]",
    );
    assert_no_window(&output.to_string(), &value);
    let note = output["value"][0]["masked_secrets"]
        .as_str()
        .unwrap_or_default();
    assert!(note.contains(&format!("src/probe.py:2 {ak}")), "{output}");
    let symbol = output["value"][1].to_string();
    assert!(symbol.contains(&format!("src/probe.py:2 {ak}")), "{symbol}");
    assert_eq!(output["value"][2]["total"], 3, "{output}");
    assert_eq!(output["value"][3]["total"], 4, "{output}");
    assert_eq!(output["value"][3]["findings"][3]["tier"], "low");
    let filtered = &output["value"][4];
    assert_eq!(filtered["total"], 0, "{output}");
    assert_eq!(filtered["below_min_tier"], 4, "{output}");
    let next = filtered["next_step"].as_str().unwrap_or_default();
    assert!(next.contains("min_tier"), "{output}");
    assert!(!next.starts_with("No masked secret values"), "{output}");

    let server = server_for(root.path());
    for (tool, params) in [
        ("get_file_content", json!({"path": "src/probe.py"})),
        (
            "get_file_content",
            json!({"path": "src/probe.py", "start_line": 2, "end_line": 2}),
        ),
        (
            "get_symbol",
            json!({"path": "src/probe.py", "name": "probe"}),
        ),
        ("get_symbol_context", json!({"name": "probe"})),
        (
            "search_text",
            json!({"query": "check", "path_prefix": "src/probe.py", "group_by": "symbol", "include_body": true}),
        ),
        ("find_references", json!({"name": "check"})),
    ] {
        let text = mcp_text(&server, tool, params.clone()).await;
        assert!(
            text.contains(&format!("src/probe.py:2 {ak}")),
            "{tool} {params}: {text}"
        );
        assert_warning_before_rows(&text, &value);
        assert_no_window(&text, &value);
    }
    let text = mcp_text(
        &server,
        "get_file_content",
        json!({"path": "src/probe.py", "start_line": 3, "end_line": 3}),
    )
    .await;
    assert!(!text.contains("masked secret values"), "{text}");
    let text = server
        .dispatch_tool_for_tests("find_dependents", json!({"path": "src/probe.py"}))
        .await;
    assert!(text.contains("src/user.py"), "{text}");
    assert!(text.contains(&format!("src/user.py:2 {ak}")), "{text}");
    assert_warning_before_rows(&text, &import_value);
    assert_no_window(&text, &import_value);

    let output = run(
        root.path(),
        "[find_references(name=\"check\", context=1), find_dependents(path=\"src/probe.py\"), search_text(query=\"check\", path_prefix=\"src/probe.py\", context=1), search_text(query=\"probe\", path_prefix=\"src/user.py\"), find_references(name=\"check\")]",
    );
    assert_no_window(&output.to_string(), &value);
    assert_no_window(&output.to_string(), &import_value);
    let row = |call: usize, path: &str, line: u64| {
        output["value"][call]
            .as_array()
            .unwrap_or_else(|| panic!("call {call}: {output}"))
            .iter()
            .find(|row| row["path"] == path && row["line"] == line)
            .unwrap_or_else(|| panic!("call {call} {path}:{line}: {output}"))
            .clone()
    };
    let note = |row: &Value| {
        row["masked_secrets"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    };
    let probe = format!("src/probe.py:2 {ak}");
    let user = format!("src/user.py:2 {ak}");
    assert!(
        note(&row(0, "src/probe.py", 3)).contains(&probe),
        "{output}"
    );
    assert!(note(&row(1, "src/user.py", 2)).contains(&user), "{output}");
    assert!(
        note(&row(2, "src/probe.py", 3)).contains(&probe),
        "{output}"
    );
    assert!(note(&row(3, "src/user.py", 2)).contains(&user), "{output}");
    assert!(
        row(4, "src/probe.py", 3).get("masked_secrets").is_none(),
        "{output}"
    );
}

fn assert_warning_before_rows(text: &str, value: &str) {
    let warning = text
        .find("masked secret values")
        .unwrap_or_else(|| panic!("no masked-values warning: {text}"));
    let row = text
        .find(&"*".repeat(value.len()))
        .unwrap_or_else(|| panic!("no masked row: {text}"));
    assert!(
        warning < row,
        "the warning must come before the rows: {text}"
    );
}

fn pem(seed: u64) -> (String, String) {
    let body = synthetic(seed, 64);
    let text = format!(
        "-----BEGIN {k}-----\n{body}\n{body}\n-----END {k}-----\n",
        k = pk()
    );
    (text, body)
}

fn listing_fixture() -> (TempDir, Vec<String>) {
    let root = TempDir::new().unwrap();
    let token = provider_token(60);
    let (config_pem, config_body) = pem(72);
    let (fixture_pem, fixture_body) = pem(74);
    let env_value = synthetic(63, 26);
    let dismissed_value = synthetic(64, 28);
    let sk = ["secret", "_key"].concat();
    write(root.path(), "src/app.py", &format!("tk = \"{token}\"\n"));
    write(root.path(), "config/tls.pem", &config_pem);
    write(root.path(), "tests/fixtures/k.pem", &fixture_pem);
    write(
        root.path(),
        ".env",
        &format!("{}={env_value}\n", upper_pw()),
    );
    let dismissed_line = format!("{sk} = \"{dismissed_value}\"");
    write(root.path(), "src/old.py", &format!("{dismissed_line}\n"));
    let record = json!({"records": [{
        "path": "src/old.py",
        "line_digest": symforge::knowledge::secret_dismissals::line_content_digest(dismissed_line.as_bytes()),
        "rule_id": "secret.context-assignment",
    }]});
    write(
        root.path(),
        ".symforge/secret-dismissals.json",
        &record.to_string(),
    );
    (
        root,
        vec![token, config_body, fixture_body, env_value, dismissed_value],
    )
}

#[tokio::test]
async fn secret_findings_lists_sorted_by_tier_without_values() {
    let (root, values) = listing_fixture();
    let output = run(
        root.path(),
        "[secret_findings(), secret_findings(min_tier=\"likely\"), secret_findings(path_prefix=\"tests\")]",
    );
    let serialized = output.to_string();
    for value in &values {
        assert_no_window(&serialized, value);
    }
    let all = &output["value"][0];
    let rows = all["findings"].as_array().unwrap();
    let located: Vec<(&str, &str)> = rows
        .iter()
        .map(|row| (row["tier"].as_str().unwrap(), row["path"].as_str().unwrap()))
        .collect();
    assert_eq!(
        located,
        vec![
            ("provider", "config/tls.pem"),
            ("provider", "src/app.py"),
            ("likely", ".env"),
            ("low", "tests/fixtures/k.pem"),
        ],
        "{output}"
    );
    assert_eq!(rows[0]["key"], "(unnamed)", "{output}");
    assert_eq!(rows[3]["path_class"], "fixture", "{output}");
    assert_eq!(rows[2]["path_class"], "config", "{output}");
    assert_eq!(all["dismissed"], 1, "{output}");
    let next = all["next_step"].as_str().unwrap_or_default();
    assert!(next.contains("environment variable"), "{output}");
    assert!(next.contains("secret_remediate"), "{output}");
    let likely = &output["value"][1];
    assert_eq!(likely["total"], 3, "{output}");
    assert_eq!(likely["below_min_tier"], 1, "{output}");
    assert_eq!(output["value"][2]["total"], 1, "{output}");

    let home = TempDir::new().unwrap();
    let cli = hidden_command(env!("CARGO_BIN_EXE_symforge"))
        .args([
            "q",
            "secret_findings",
            r#"{"min_tier":"provider"}"#,
            "--root",
            root.path().to_str().unwrap(),
        ])
        .env("SYMFORGE_NO_DAEMON", "1")
        .env("SYMFORGE_HOME", home.path())
        .output()
        .unwrap();
    let cli: Value = serde_json::from_slice(&cli.stdout).unwrap();
    assert_eq!(cli["status"], "ok", "{cli}");
    assert_eq!(cli["value"]["total"], 2, "{cli}");
    for value in &values {
        assert_no_window(&cli.to_string(), value);
    }

    let server = server_for(root.path());
    let text = mcp_text(&server, "secret_findings", json!({})).await;
    for value in &values {
        assert_no_window(&text, value);
    }
    let order: Vec<usize> = [
        "config/tls.pem:",
        "src/app.py:",
        ".env:1",
        "tests/fixtures/k.pem:",
    ]
    .iter()
    .map(|needle| {
        text.find(needle)
            .unwrap_or_else(|| panic!("{needle} missing: {text}"))
    })
    .collect();
    assert!(order.windows(2).all(|pair| pair[0] < pair[1]), "{text}");
    assert!(text.contains("(unnamed)"), "{text}");
    assert!(
        text.contains("Dismissal records on file (whole repo): 1"),
        "{text}"
    );
    assert!(text.contains("secret_remediate"), "{text}");
    assert!(!text.contains("src/old.py"), "{text}");
    let filtered = mcp_text(
        &server,
        "secret_findings",
        json!({"min_tier": "provider", "path_prefix": "src"}),
    )
    .await;
    assert!(filtered.contains("src/app.py:"), "{filtered}");
    assert!(!filtered.contains("config/tls.pem"), "{filtered}");
    let names: Vec<String> = SymForgeServer::tool_definitions()
        .iter()
        .map(|tool| tool.name.to_string())
        .collect();
    assert!(
        names.iter().any(|name| name == "secret_findings"),
        "{names:?}"
    );
}

#[tokio::test]
async fn headline_appears_only_for_provider_or_likely() {
    let (root, values) = listing_fixture();
    assert!(
        values.iter().all(|value| {
            !value.as_bytes().windows(4).any(|window| {
                window
                    .iter()
                    .all(|&byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
            })
        }),
        "generated secret values must not overlap lowercase hexadecimal health metadata"
    );
    let server = server_for(root.path());
    let text = server
        .dispatch_tool_for_tests("health_compact", json!({}))
        .await;
    assert!(
        text.starts_with("WARNING: hardcoded secret values"),
        "{text}"
    );
    assert!(text.contains("the secret_findings tool"), "{text}");
    for value in &values {
        assert_no_window(&text, value);
    }

    let low = TempDir::new().unwrap();
    let (fixture_pem, _) = pem(65);
    write(low.path(), "tests/fixtures/k.pem", &fixture_pem);
    write(low.path(), "src/clean.py", "def clean():\n    return 1\n");
    let server = server_for(low.path());
    for tool in ["health_compact", "health"] {
        let text = server.dispatch_tool_for_tests(tool, json!({})).await;
        assert!(!text.contains("WARNING: hardcoded"), "{tool}: {text}");
    }
    let status = mcp_text(&server, "status", json!({})).await;
    assert!(!status.contains("WARNING: hardcoded"), "{status}");
}

#[tokio::test]
async fn masked_results_lead_with_named_warning() {
    let root = TempDir::new().unwrap();
    let value = synthetic(66, 30);
    let ak = ["api", "_key"].concat();
    write(
        root.path(),
        "src/probe.py",
        &format!("def probe():\n    {ak} = \"{value}\"\n    return {ak}\n"),
    );
    let server = server_for(root.path());
    let text = server
        .dispatch_tool_for_tests(
            "search_text",
            json!({"query": &value[8..16], "path_prefix": "src"}),
        )
        .await;
    assert_no_window(&text, &value);
    let named = text
        .find(&format!("src/probe.py:2 {ak} ("))
        .unwrap_or_else(|| panic!("search must name the masked value first: {text}"));
    let row = text
        .find("> 2:")
        .unwrap_or_else(|| panic!("the hit row must be rendered: {text}"));
    assert!(named < row, "{text}");
}

#![cfg(feature = "server")]

use std::fs;
use std::path::Path;

use serde_json::{Value, json};
use symforge::process_util::hidden_command;
use tempfile::TempDir;

fn repo_with(files: &[(&str, String)]) -> TempDir {
    let repo = tempfile::tempdir().unwrap();
    for (path, source) in files {
        let path = repo.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, source).unwrap();
    }
    repo
}

fn git(repo: &Path, args: &[&str]) {
    let status = hidden_command("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(args)
        .current_dir(repo)
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

fn committed(files: &[(&str, String)]) -> TempDir {
    let repo = repo_with(files);
    git(repo.path(), &["init", "-q", "-b", "main"]);
    git(repo.path(), &["add", "-A"]);
    git(repo.path(), &["commit", "-q", "-m", "base"]);
    repo
}

fn run(repo: &TempDir, script: &str) -> Value {
    let home = tempfile::tempdir().unwrap();
    let output = hidden_command(env!("CARGO_BIN_EXE_symforge"))
        .args(["code", "run", "-c", script, "--root"])
        .arg(repo.path())
        .env("SYMFORGE_NO_DAEMON", "1")
        .env("SYMFORGE_HOME", home.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn only_notice<'a>(output: &'a Value, op: &str) -> &'a Value {
    let found: Vec<&Value> = output["notices"]
        .as_array()
        .map(|items| items.iter().filter(|item| item["op"] == op).collect())
        .unwrap_or_default();
    assert_eq!(found.len(), 1, "{output}");
    found[0]
}

fn lines(count: usize, make: impl Fn(usize) -> String) -> String {
    (0..count).map(make).collect()
}

#[test]
fn symbol_context_counts_test_callers_hidden_by_the_default_filter() {
    let repo = repo_with(&[
        ("src/lib.rs", "pub fn only_tested() {}\n".to_owned()),
        (
            "tests/caller_test.rs",
            "use crate::only_tested;\nfn check() { only_tested(); }\n".to_owned(),
        ),
    ]);
    let output = run(
        &repo,
        r#"
hidden = symbol_context(path="src/lib.rs", name="only_tested")
shown = symbol_context(path="src/lib.rs", name="only_tested", include_tests=True)
[len(hidden["callers"]), len(shown["callers"])]
"#,
    );
    let shown = output["value"][1].as_u64().unwrap();
    assert!(shown >= 1, "{output}");
    assert_eq!(output["value"][0], 0, "{output}");
    assert_eq!(
        output["notices"],
        json!([{"call": 1, "op": "symbol_context", "omitted_rows": shown,
                "withheld_files": 0, "unparsed_files": 0}]),
        "{output}"
    );
}

#[test]
fn file_context_reports_consumers_and_imports_past_their_caps() {
    let mut files = vec![
        (
            "src/target.rs".to_owned(),
            "pub fn witness() {}\n".to_owned(),
        ),
        (
            "src/many_imports.rs".to_owned(),
            lines(51, |i| format!("use crate::m{i}::Item;\n")),
        ),
    ];
    for i in 0..31 {
        files.push((
            format!("src/c{i}.rs"),
            "use crate::target::witness;\npub fn call() { witness(); }\n".to_owned(),
        ));
    }
    let borrowed: Vec<(&str, String)> = files
        .iter()
        .map(|(path, source)| (path.as_str(), source.clone()))
        .collect();
    let repo = repo_with(&borrowed);
    let output = run(
        &repo,
        r#"
consumers = file_context(path="src/target.rs", sections=["consumers"])
imports = file_context(path="src/many_imports.rs", sections=["imports"])
[consumers["rendered"].count("\n"), imports["rendered"].count("\n")]
"#,
    );
    assert_eq!(output["value"][0], 30, "{output}");
    assert_eq!(output["value"][1], 50, "{output}");
    let rows: Vec<Value> = output["notices"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| json!([n["call"], n["omitted_rows"], n["more_calls"]]))
        .collect();
    assert_eq!(
        rows,
        vec![json!([1, 1, null]), json!([2, 1, null])],
        "{output}"
    );
}

#[test]
fn inspect_match_reports_siblings_past_the_limit() {
    let repo = repo_with(&[("src/wide.rs", lines(13, |i| format!("fn s{i}() {{}}\n")))]);
    let output = run(
        &repo,
        r#"len(inspect_match(path="src/wide.rs", line=1)["siblings"])"#,
    );
    let shown = output["value"].as_u64().unwrap();
    assert_eq!(shown, 10, "{output}");
    assert_eq!(
        only_notice(&output, "inspect_match")["omitted_rows"],
        13 - shown,
        "{output}"
    );
}

#[test]
fn repo_map_reports_a_capped_full_map_but_not_a_budget_cut_compact_map() {
    let files: Vec<(String, String)> = (0..200)
        .map(|i| (format!("d{i:03}/f.rs"), format!("pub struct S{i};\n")))
        .collect();
    let borrowed: Vec<(&str, String)> = files
        .iter()
        .map(|(path, source)| (path.as_str(), source.clone()))
        .collect();
    let repo = repo_with(&borrowed);
    let output = run(
        &repo,
        r#"
compact = repo_map()
full = repo_map(detail="full", max_files=3)
[full["total_files"], full["shown_files"], "Omitted at the 1000-token limit" in compact["rendered"]]
"#,
    );
    assert_eq!(output["value"], json!([200, 3, true]), "{output}");
    assert_eq!(
        output["notices"],
        json!([{"call": 2, "op": "repo_map", "omitted_rows": 197,
                "withheld_files": 0, "unparsed_files": 0}]),
        "{output}"
    );
}

#[test]
fn symbol_context_bundle_marks_dependency_cap_and_keeps_recursive_receiver_calls() {
    let types = lines(16, |i| format!("pub struct T{i};\n"));
    let params = (0..16)
        .map(|i| format!("a{i}: T{i}"))
        .collect::<Vec<_>>()
        .join(", ");
    let repo = repo_with(&[(
        "src/lib.rs",
        format!(
            "{types}pub fn wide({params}) {{}}\npub struct Walker;\nimpl Walker {{\n    pub fn walk(&self) {{\n        self.walk();\n        self.walk();\n    }}\n}}\n"
        ),
    )]);
    let output = run(
        &repo,
        r#"
wide = symbol_context(path="src/lib.rs", name="wide", bundle=True)
walk = symbol_context(path="src/lib.rs", name="walk")
[len(wide["dependencies"]), len(walk["callees"])]
"#,
    );
    assert_eq!(output["value"], json!([15, 0]), "{output}");
    let notices = output["notices"].as_array().unwrap();
    assert_eq!(notices.len(), 2, "{output}");
    assert_eq!(notices[0]["omitted_rows_inexact"], true, "{output}");
    assert_eq!(notices[1]["omitted_rows"], 1, "{output}");
}

#[test]
fn detect_impact_reports_caps_and_keeps_secret_bearing_files() {
    let repo = committed(&[("src/lib.rs", "// base\n".to_owned())]);
    fs::write(
        repo.path().join("src/lib.rs"),
        lines(201, |i| format!("pub fn changed{i}() {{}}\n")),
    )
    .unwrap();
    fs::write(
        repo.path().join("src/masked.rs"),
        format!(
            "// -----BEGIN {kind} KEY-----\n// synthetic-canary-data\n// -----END {kind} KEY-----\n",
            kind = "PRIVATE"
        ),
    )
    .unwrap();
    let output = run(
        &repo,
        r#"
capped = detect_impact()
deep = detect_impact(depth=9)
[len(capped["changed_symbols"]), len(deep["changed_symbols"]),
 "src/masked.rs" in capped["changed_files"], "src/masked.rs" in deep["changed_files"]]
"#,
    );
    assert_eq!(output["value"], json!([200, 200, true, true]), "{output}");
    let notices = output["notices"].as_array().unwrap();
    assert_eq!(notices.len(), 2, "{output}");
    for notice in notices {
        assert_eq!(notice["omitted_rows"], 1, "{output}");
        assert_eq!(notice["withheld_files"], 0, "{output}");
        assert!(notice.get("omitted_rows_inexact").is_none(), "{output}");
    }
    assert_eq!(
        notes_of(&output),
        vec![r#"call 2 detect_impact: "depth" = 9 is above its maximum of 5; 5 was used."#],
        "{output}"
    );
}

#[test]
fn search_files_resolve_reports_ambiguous_matches_past_the_cap() {
    let files: Vec<(String, String)> = (0..12)
        .map(|i| (format!("d{i}/same.rs"), "fn f() {}\n".to_owned()))
        .collect();
    let borrowed: Vec<(&str, String)> = files
        .iter()
        .map(|(path, source)| (path.as_str(), source.clone()))
        .collect();
    let repo = repo_with(&borrowed);
    let output = run(&repo, r#"len(search_files(query="same.rs", resolve=True))"#);
    let shown = output["value"].as_u64().unwrap();
    assert_eq!(shown, 10, "{output}");
    assert_eq!(
        only_notice(&output, "search_files")["omitted_rows"],
        12 - shown,
        "{output}"
    );
}

#[test]
fn symbol_diff_marks_same_name_symbols_as_inexact() {
    let source = |body: &str| {
        format!(
            "export function pick(a) {{ return a; }}\nexport function pick(a, b) {{ return {body}; }}\n"
        )
    };
    let repo = committed(&[("src/a.js", source("a"))]);
    fs::write(repo.path().join("src/a.js"), source("b")).unwrap();
    let output = run(
        &repo,
        r#"
diff = diff_symbols()
changed = what_changed(include_symbol_diff=True)
[diff is not None, changed is not None]
"#,
    );
    let notices = output["notices"].as_array().unwrap();
    assert_eq!(notices.len(), 2, "{output}");
    for notice in notices {
        assert_eq!(notice["omitted_rows_inexact"], true, "{output}");
    }
}

#[test]
fn calls_that_drop_nothing_raise_no_notice() {
    let repo = committed(&[
        (
            "src/lib.rs",
            "pub struct T0;\npub fn small(a: T0) {}\npub fn other() {}\n".to_owned(),
        ),
        ("d0/same.rs", "fn f() {}\n".to_owned()),
        (
            "src/with_tests.rs",
            "pub fn real() {}\nmod tests {\n    fn t() {}\n}\n".to_owned(),
        ),
        ("d1/same.rs", "fn f() {}\n".to_owned()),
        ("src/mid.rs", "use crate::T0;\npub fn mid() {}\n".to_owned()),
        (
            "src/top.rs",
            "use crate::mid::mid;\npub fn top() { mid(); }\n".to_owned(),
        ),
    ]);
    fs::write(
        repo.path().join("src/lib.rs"),
        "pub struct T0;\npub fn small(a: T0) {}\npub fn other() { small(T0); }\npub fn added() {}\n",
    )
    .unwrap();
    let output = run(
        &repo,
        r##"
ctx = file_context(path="src/lib.rs")
outline = file_context(path="src/with_tests.rs")
found = inspect_match(path="src/lib.rs", line=2)
full = repo_map(detail="full")
resolved = search_files(query="same.rs", resolve=True)
impact = detect_impact()
diff = diff_symbols()
bundle = symbol_context(path="src/lib.rs", name="small", bundle=True)
linked = file_context(path="src/mid.rs")
compact = repo_map()
plain = symbol_context(path="src/lib.rs", name="small")
[len(found["siblings"]), full["shown_files"], len(resolved), len(impact["changed_symbols"]), len(bundle["dependencies"]),
 "Imports" in linked["rendered"], "Consumers" in linked["rendered"], compact["shown_files"], len(plain["callers"])]
"##,
    );
    assert_eq!(
        output["value"],
        json!([4, 6, 2, 2, 1, true, true, 6, 1]),
        "{output}"
    );
    assert_eq!(output.get("notices"), None, "{output}");
}

fn notes_of(output: &Value) -> Vec<String> {
    output["notes"]
        .as_array()
        .map(|notes| {
            notes
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn cap_repo() -> TempDir {
    repo_with(&[(
        "src/lib.rs",
        "pub fn needle_fn() { let needle = 1; }\n".to_owned(),
    )])
}

#[test]
fn search_text_row_cap_is_noted() {
    let output = run(
        &cap_repo(),
        r#"len(search_text(query="needle", limit=800))"#,
    );
    assert_eq!(
        notes_of(&output),
        vec![r#"call 1 search_text: "limit" = 800 is above its maximum of 500; 500 was used."#],
        "{output}"
    );
}

#[test]
fn search_text_count_cap_is_noted() {
    let output = run(
        &cap_repo(),
        r#"len(search_text(query="needle", group_by="count", limit=5000))"#,
    );
    assert_eq!(
        notes_of(&output),
        vec![r#"call 1 search_text: "limit" = 5000 is above its maximum of 1000; 1000 was used."#],
        "{output}"
    );
}

#[test]
fn secret_findings_limit_cap_is_noted() {
    let output = run(&cap_repo(), r#"secret_findings(limit=5000)["total"]"#);
    assert_eq!(output["value"], 0, "{output}");
    assert_eq!(
        notes_of(&output),
        vec![
            r#"call 1 secret_findings: "limit" = 5000 is above its maximum of 1000; 1000 was used."#
        ],
        "{output}"
    );
}

#[test]
fn search_files_limit_reaches_the_backend_maximum_before_its_cap_note() {
    let output = run(&cap_repo(), r#"len(search_files(query="lib", limit=80))"#);
    assert_eq!(notes_of(&output), Vec::<String>::new(), "{output}");
    let output = run(&cap_repo(), r#"len(search_files(query="lib", limit=500))"#);
    assert_eq!(
        notes_of(&output),
        vec![r#"call 1 search_files: "limit" = 500 is above its maximum of 100; 100 was used."#],
        "{output}"
    );
}

#[test]
fn search_files_serves_the_rows_its_limit_and_cap_note_name() {
    let files: Vec<(String, String)> = (0..150)
        .map(|index| (format!("src/m{index:03}.rs"), "pub fn f() {}\n".to_owned()))
        .collect();
    let files: Vec<(&str, String)> = files
        .iter()
        .map(|(path, source)| (path.as_str(), source.clone()))
        .collect();
    let repo = repo_with(&files);
    let output = run(&repo, r#"len(search_files(query="rs", limit=80))"#);
    assert_eq!(output["value"], 80, "{output}");
    assert_eq!(notes_of(&output), Vec::<String>::new(), "{output}");
    let output = run(&repo, r#"len(search_files(query="rs", limit=150))"#);
    assert_eq!(output["value"], 100, "{output}");
    assert_eq!(
        notes_of(&output),
        vec![r#"call 1 search_files: "limit" = 150 is above its maximum of 100; 100 was used."#],
        "{output}"
    );
}

#[test]
fn repeated_cut_calls_fold_into_one_notice_that_keeps_one_calls_omitted_rows() {
    let repo = repo_with(&[
        ("src/runner_a.rs", "pub fn a() {}\n".to_owned()),
        ("src/runner_b.rs", "pub fn b() {}\n".to_owned()),
        ("src/runner_c.rs", "pub fn c() {}\n".to_owned()),
    ]);
    let output = run(
        &repo,
        r#"
out = []
for i in range(70):
    out.append(len(search_files(query="runner", limit=1)))
{"collected": len(out)}
"#,
    );
    assert_eq!(output["value"]["collected"], 70, "{output}");
    let rows: Vec<Value> = output["notices"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| {
            json!([
                n["call"],
                n["op"],
                n["omitted_rows"],
                n["omitted_rows_each"],
                n["more_calls"]
            ])
        })
        .collect();
    assert_eq!(
        rows,
        vec![json!([1, "search_files", 2, true, 63])],
        "{output}"
    );
}

#[test]
fn cut_calls_with_different_arguments_fold_into_one_notice() {
    let repo = repo_with(&[
        ("src/runner_a.rs", "pub fn a() {}\n".to_owned()),
        ("src/runner_b.rs", "pub fn b() {}\n".to_owned()),
        ("src/runner_c.rs", "pub fn c() {}\n".to_owned()),
    ]);
    let notice_rows = |output: &Value| -> Vec<Value> {
        output["notices"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| {
                json!([
                    n["call"],
                    n["op"],
                    n["omitted_rows"],
                    n["omitted_rows_each"],
                    n["more_calls"]
                ])
            })
            .collect()
    };
    let output = run(
        &repo,
        r#"
queries = ["runner", "unner", "runne", "runn", "unne", "nner", "src/runner", "runner_", "src/run", "src/r"]
[len(search_files(query=q, limit=1)) for q in queries]
"#,
    );
    assert_eq!(
        output["value"],
        json!([1, 1, 1, 1, 1, 1, 1, 1, 1, 1]),
        "{output}"
    );
    assert_eq!(
        notice_rows(&output),
        vec![json!([1, "search_files", 2, true, 9])],
        "{output}"
    );
    let mixed = repo_with(&[
        ("src/runner_a.rs", "pub fn a() {}\n".to_owned()),
        ("src/runner_b.rs", "pub fn b() {}\n".to_owned()),
        ("src/runner_c.rs", "pub fn c() {}\n".to_owned()),
        ("src/walker_a.rs", "pub fn d() {}\n".to_owned()),
        ("src/walker_b.rs", "pub fn e() {}\n".to_owned()),
    ]);
    let output = run(
        &mixed,
        r#"[len(search_files(query=q, limit=1)) for q in ["runner", "walker", "runner"]]"#,
    );
    assert_eq!(
        notice_rows(&output),
        vec![json!([1, "search_files", 5, null, 2])],
        "{output}"
    );
    let output = run(
        &repo,
        r#"[len(search_files(query="runner", limit=1)), len(search_files(query="runner", limit=2))]"#,
    );
    assert_eq!(
        notice_rows(&output),
        vec![
            json!([1, "search_files", 2, null, null]),
            json!([2, "search_files", 1, null, null])
        ],
        "{output}"
    );
}

#[test]
fn table_capped_limit_reaches_the_cli_outcome_notes() {
    let output = run(
        &cap_repo(),
        r#"len(search_symbols(query="needle", limit=500))"#,
    );
    assert_eq!(output["value"], 1, "{output}");
    assert_eq!(
        notes_of(&output),
        vec![r#"call 1 search_symbols: "limit" = 500 is above its maximum of 100; 100 was used."#],
        "{output}"
    );
}

#![cfg(feature = "server")]

use std::fs;

use serde_json::{Value, json};
use symforge::process_util::hidden_command;
use tempfile::TempDir;

fn fixture() -> TempDir {
    let repo = tempfile::tempdir().unwrap();
    let files = [
        ("src/target.rs", "pub fn witness_target() {}\n"),
        (
            "src/a.rs",
            "use crate::target;\npub fn witness_a() {\n    target::witness_target(); // witness_marker a1\n    target::witness_target(); // witness_marker a2\n}\n",
        ),
        (
            "src/b.rs",
            "use crate::target;\npub fn witness_b() {\n    target::witness_target(); // witness_marker b1\n}\n",
        ),
    ];
    for (path, source) in files {
        let path = repo.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, source).unwrap();
    }
    for path in [
        "src/withheld_fixture.rs",
        "other/withheld_outside.rs",
        "src/withheld_language.py",
        "src/vendor/withheld_vendor.rs",
        "src/tests/withheld_test.rs",
    ] {
        let path = repo.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::File::create(path)
            .unwrap()
            .set_len(4 * 1024 * 1024 + 1)
            .unwrap();
    }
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

const RUST_SCOPE: &[&str] = &["src/withheld_fixture.rs"];
const RUST_SCOPE_WITH_TESTS: &[&str] = &["src/tests/withheld_test.rs", "src/withheld_fixture.rs"];
const SYMBOL_SCOPE: &[&str] = &["src/withheld_fixture.rs", "src/withheld_language.py"];
const RUST_CORPUS: &[&str] = &[
    "other/withheld_outside.rs",
    "src/tests/withheld_test.rs",
    "src/vendor/withheld_vendor.rs",
    "src/withheld_fixture.rs",
];
const CODE_CORPUS: &[&str] = &[
    "other/withheld_outside.rs",
    "src/tests/withheld_test.rs",
    "src/vendor/withheld_vendor.rs",
    "src/withheld_fixture.rs",
    "src/withheld_language.py",
];

fn notice(call: usize, op: &str, omitted_rows: usize, withheld: &[&str]) -> Value {
    let mut notice = json!({"call": call, "op": op, "omitted_rows": omitted_rows,
           "withheld_files": withheld.len(), "unparsed_files": 0});
    if !withheld.is_empty() {
        notice["withheld_listed"] = withheld
            .iter()
            .map(|path| json!({"path": path, "reason": "oversized", "rule_ids": []}))
            .collect();
    }
    notice
}

fn listed_once(notices: Vec<Value>) -> Value {
    let mut listed = std::collections::HashSet::new();
    let notices: Vec<Value> = notices
        .into_iter()
        .map(|mut notice| {
            if let Some(entries) = notice["withheld_listed"].as_array_mut() {
                entries.retain(|entry| listed.insert(entry["path"].clone()));
                if entries.is_empty() {
                    notice.as_object_mut().unwrap().remove("withheld_listed");
                }
            }
            notice
        })
        .collect();
    Value::Array(notices)
}

#[test]
fn transformed_script_keeps_call_order_and_exact_symbol_reference_and_dependent_counts() {
    let repo = fixture();
    let output = run(
        &repo,
        r#"
syms = search_symbols(query="witness_", path_prefix="src", limit=1)
refs = find_references(name="witness_target", kind="call", limit=1, max_per_file=1)
deps = find_dependents(path="src/target.rs", name="witness_target", limit=1, max_per_file=1)
{"symbol_names": [s["name"] for s in syms], "lens": [len(refs), len(deps)]}
"#,
    );
    assert_eq!(output["value"]["lens"], json!([1, 1]));
    assert_eq!(output["value"]["symbol_names"].as_array().unwrap().len(), 1);
    assert_eq!(
        output["notices"],
        listed_once(vec![
            notice(1, "search_symbols", 2, SYMBOL_SCOPE),
            notice(2, "find_references", 2, CODE_CORPUS),
            notice(3, "find_dependents", 2, RUST_CORPUS),
        ])
    );
}

#[test]
fn empty_and_count_searches_report_scoped_catalog_withholding_without_rows() {
    let repo = fixture();
    let output = run(
        &repo,
        r#"
miss = search_text(query="no_fixture_match", path_prefix="src", language="rust")
counts = search_text(query="witness_marker", group_by="count", path_prefix="src", language="rust", limit=1, max_per_file=1)
filtered_miss = search_text(query="no_fixture_match", path_prefix="src", language="rust", include_tests=False)
filtered_counts = search_text(query="witness_marker", group_by="count", path_prefix="src", language="rust", limit=1, max_per_file=1, include_tests=False)
{"empty": miss, "counts": counts, "filtered": [filtered_miss, filtered_counts]}
"#,
    );
    let counts = json!([{"path": "src/a.rs", "count": 2}]);
    assert_eq!(
        output["value"],
        json!({"empty": [], "counts": counts, "filtered": [[], counts]})
    );
    assert_eq!(
        output["notices"],
        listed_once(vec![
            notice(1, "search_text", 0, RUST_SCOPE_WITH_TESTS),
            notice(2, "search_text", 1, RUST_SCOPE_WITH_TESTS),
            notice(3, "search_text", 0, RUST_SCOPE),
            notice(4, "search_text", 1, RUST_SCOPE),
        ])
    );
    assert!(!output["value"].to_string().contains("withheld_fixture.rs"));
}

#[test]
fn line_and_structural_caps_include_rows_in_files_after_the_limit() {
    let repo = fixture();
    let output = run(
        &repo,
        r#"
lines = search_text(query="witness_marker", path_prefix="src", language="rust", limit=1, max_per_file=1)
structural = search_text(query="target::witness_target()", structural=True, path_prefix="src", language="rust", limit=1, max_per_file=1)
[len(lines), len(structural)]
"#,
    );
    assert_eq!(output["value"], json!([1, 1]));
    assert_eq!(
        output["notices"],
        listed_once(vec![
            notice(1, "search_text", 2, RUST_SCOPE_WITH_TESTS),
            notice(2, "search_text", 2, RUST_SCOPE),
        ])
    );
}

#[test]
fn search_text_rows_follow_the_script_caps_not_a_hidden_per_file_or_file_cap() {
    let repo = tempfile::tempdir().unwrap();
    fs::create_dir_all(repo.path().join("src")).unwrap();
    let dense: String = (0..19)
        .map(|i| format!("pub fn d{i}() {{ let dense_probe = {i}; }}\n"))
        .collect();
    fs::write(repo.path().join("src/dense.rs"), dense).unwrap();
    for file in 0..12 {
        let wide: String = (0..50)
            .map(|i| format!("pub fn w{i}() {{ let wide_probe = {i}; }}\n"))
            .collect();
        fs::write(repo.path().join(format!("src/wide_{file:02}.rs")), wide).unwrap();
    }
    let output = run(
        &repo,
        r#"
dense = search_text(query="dense_probe", path_prefix="src", max_per_file=80)
wide = search_text(query="wide_probe", path_prefix="src", limit=500, max_per_file=50)
paths = []
for row in wide:
    if row["path"] not in paths:
        paths.append(row["path"])
{"dense": len(dense), "wide": len(wide), "wide_files": len(paths)}
"#,
    );
    assert_eq!(
        output["value"],
        json!({"dense": 19, "wide": 500, "wide_files": 10})
    );
    assert_eq!(
        output["notices"],
        json!([notice(2, "search_text", 100, &[])])
    );
}

#[test]
fn structural_scan_cap_keeps_a_lower_bound_and_never_emits_partial_file_counts() {
    let repo = fixture();
    fs::write(
        repo.path().join("src/dense.rs"),
        format!(
            "fn dense() {{\n{}}}\n",
            "    target::witness_target();\n".repeat(1025)
        ),
    )
    .unwrap();
    let output = run(
        &repo,
        r#"
lines = search_text(query="target::witness_target()", structural=True, path_prefix="src", language="rust", limit=1, max_per_file=1)
counts = search_text(query="target::witness_target()", structural=True, group_by="count", path_prefix="src", language="rust", limit=1)
[len(lines), counts]
"#,
    );
    assert_eq!(
        output["value"],
        json!([1, [{"path": "src/a.rs", "count": 2}]])
    );
    let mut line_notice = notice(1, "search_text", 2, RUST_SCOPE);
    let mut count_notice = notice(2, "search_text", 1, RUST_SCOPE);
    for item in [&mut line_notice, &mut count_notice] {
        item["unparsed_files"] = json!(1);
        item["omitted_rows_inexact"] = json!(true);
    }
    assert_eq!(
        output["notices"],
        listed_once(vec![line_notice, count_notice])
    );
    assert!(!output.to_string().contains("dense.rs"));
}

#[test]
fn structural_recovery_keeps_intact_matches_and_notices_survive_empty_and_count_results() {
    let repo = tempfile::tempdir().unwrap();
    fs::write(
        repo.path().join("partial.rs"),
        "fn intact() { recovery_target(); }\nfn unfinished() {\n",
    )
    .unwrap();
    fs::write(
        repo.path().join("valid.rs"),
        "fn valid() { recovery_target(); }\n",
    )
    .unwrap();
    let output = run(
        &repo,
        r#"
rows = search_text(query="recovery_target()", structural=True, language="rust")
counts = search_text(query="recovery_target()", structural=True, language="rust", group_by="count")
empty = search_text(query="absent_target()", structural=True, language="rust")
empty_counts = search_text(query="absent_target()", structural=True, language="rust", group_by="count")
{"paths": [row["path"] for row in rows], "counts": counts, "empty": empty, "empty_counts": empty_counts}
"#,
    );
    assert_eq!(
        output["value"],
        json!({
            "paths": ["partial.rs", "valid.rs"],
            "counts": [{"path": "partial.rs", "count": 1}, {"path": "valid.rs", "count": 1}],
            "empty": [],
            "empty_counts": [],
        })
    );
    let mut item = notice(1, "search_text", 0, &[]);
    item["unparsed_files"] = json!(1);
    item["omitted_rows_inexact"] = json!(true);
    item["more_calls"] = json!(3);
    assert_eq!(output["notices"], json!([item]));
    assert!(!output.to_string().contains("unfinished"));
}

fn notices_for<'a>(output: &'a Value, op: &str) -> Vec<&'a Value> {
    output["notices"]
        .as_array()
        .map(|items| items.iter().filter(|item| item["op"] == op).collect())
        .unwrap_or_default()
}

#[test]
fn get_symbol_token_cut_is_reported_after_projection() {
    let repo = fixture();
    let output = run(
        &repo,
        r#"[b["source"] for b in get_symbol(path="src/a.rs", name="witness_a", max_tokens=5)]"#,
    );
    assert_eq!(output["value"].as_array().unwrap().len(), 1);
    let mut expected = notice(1, "get_symbol", 0, &[]);
    expected["truncated_rows"] = json!(1);
    assert_eq!(output["notices"], json!([expected]));
}

#[test]
fn folded_token_cuts_mark_truncated_rows_as_each_calls_count() {
    let repo = fixture();
    let output = run(
        &repo,
        r#"[len(get_symbol(path=p, name=n, max_tokens=5)) for p, n in [("src/a.rs", "witness_a"), ("src/b.rs", "witness_b")]]"#,
    );
    assert_eq!(output["value"], json!([1, 1]), "{output}");
    let mut expected = notice(1, "get_symbol", 0, &[]);
    expected["truncated_rows"] = json!(1);
    expected["omitted_rows_each"] = json!(true);
    expected["more_calls"] = json!(1);
    assert_eq!(output["notices"], json!([expected]), "{output}");
}

#[test]
fn symbol_context_and_search_files_caps_raise_notices() {
    let repo = fixture();
    let callers: String = (0..101)
        .map(|i| format!("pub fn c{i}() {{ crate::target::witness_target(); }}\n"))
        .collect();
    fs::write(repo.path().join("src/many.rs"), callers).unwrap();
    let helpers: String = (0..21).map(|i| format!("fn h{i}() {{}}\n")).collect();
    let calls: String = (0..21).map(|i| format!("    h{i}();\n")).collect();
    fs::write(
        repo.path().join("src/hub.rs"),
        format!("{helpers}pub fn hub() {{\n{calls}}}\n"),
    )
    .unwrap();
    fs::write(repo.path().join("src/pick_one.rs"), "fn one() {}\n").unwrap();
    fs::write(repo.path().join("src/pick_two.rs"), "fn two() {}\n").unwrap();
    let output = run(
        &repo,
        r#"
ctx = symbol_context(path="src/target.rs", name="witness_target")
hub = symbol_context(path="src/hub.rs", name="hub")
picks = search_files(query="pick", limit=1)
{"callers": len(ctx["callers"]), "total": ctx["total_callers"], "callees": len(hub["callees"]), "picks": len(picks)}
"#,
    );
    let value = &output["value"];
    assert_eq!(value["callers"], 100);
    assert_eq!(value["callees"], 20);
    assert_eq!(value["picks"], 1);
    let callers_cut = value["total"].as_u64().unwrap() - 100;
    let contexts = notices_for(&output, "symbol_context");
    assert_eq!(contexts.len(), 1, "{output}");
    assert_eq!(contexts[0]["more_calls"], 1, "{output}");
    assert!(contexts[0].get("omitted_rows_each").is_none(), "{output}");
    assert!(
        contexts[0]["omitted_rows"].as_u64().unwrap() > callers_cut,
        "{output}"
    );
    let alone = run(
        &repo,
        r#"len(symbol_context(path="src/target.rs", name="witness_target")["callers"])"#,
    );
    let contexts = notices_for(&alone, "symbol_context");
    assert_eq!(contexts.len(), 1, "{alone}");
    assert_eq!(contexts[0]["omitted_rows"].as_u64().unwrap(), callers_cut);
    let files = notices_for(&output, "search_files");
    assert_eq!(files.len(), 1, "{output}");
    assert_eq!(files[0]["omitted_rows"], 1);
}

#[test]
fn find_dependents_never_answers_an_unindexed_target_with_a_bare_empty_list() {
    let repo = fixture();
    let big = "// filler line for an oversized data file\n".repeat(30_000);
    fs::write(repo.path().join("src/big.json"), format!("{{}}\n{big}")).unwrap();
    let output = run(
        &repo,
        r#"
missing = find_dependents(path="src/no_such_file.rs")
big = find_dependents(path="src/big.json")
{"missing": missing, "big": big}
"#,
    );
    assert_eq!(output["value"]["missing"], json!([]), "{output}");
    let notes = output["notes"]
        .as_array()
        .expect("notes for the missing target");
    assert_eq!(notes.len(), 1, "{output}");
    assert!(
        notes[0]
            .as_str()
            .unwrap()
            .starts_with("call 1 find_dependents: not_found: "),
        "{output}"
    );
    assert_eq!(output["value"]["big"], json!([]));
    let deps = notices_for(&output, "find_dependents");
    assert_eq!(deps.len(), 1, "{output}");
    assert_eq!(deps[0]["withheld_files"], 1);
}

#[test]
fn scalar_and_bare_empty_list_both_keep_notices() {
    let repo = fixture();
    let empty = run(
        &repo,
        r#"search_text(query="no_fixture_match", path_prefix="src", language="rust")"#,
    );
    assert_eq!(empty["value"], json!([]));
    assert_eq!(
        empty["notices"],
        json!([notice(1, "search_text", 0, RUST_SCOPE_WITH_TESTS)])
    );
    let scalar = run(
        &repo,
        r#"len(search_text(query="witness_marker", path_prefix="src", language="rust", limit=1))"#,
    );
    assert_eq!(scalar["value"], 1);
    assert_eq!(
        scalar["notices"],
        json!([notice(1, "search_text", 2, RUST_SCOPE_WITH_TESTS)])
    );
}

#[test]
fn no_visible_relationships_do_not_claim_the_corpus_was_searched() {
    let repo = fixture();
    let output = run(
        &repo,
        r#"
refs = find_references(name="no_fixture_match", kind="call")
impls = find_references(name="NoFixtureTrait", mode="implementations")
deps = find_dependents(path="src/target.rs", name="no_fixture_match")
[len(refs), len(impls), len(deps)]
"#,
    );
    assert_eq!(output["value"], json!([0, 0, 0]));
    assert_eq!(
        output["notices"],
        listed_once(vec![
            notice(1, "find_references", 0, CODE_CORPUS),
            notice(2, "find_references", 0, CODE_CORPUS),
            notice(3, "find_dependents", 0, RUST_CORPUS),
        ])
    );
    assert!(!output["value"].to_string().contains("withheld_fixture.rs"));
}

#[test]
fn q_keeps_rows_and_reports_completeness_on_json_stdout() {
    let repo = fixture();
    let home = tempfile::tempdir().unwrap();
    let output = hidden_command(env!("CARGO_BIN_EXE_symforge"))
        .args([
            "q",
            "search_text",
            r#"{"query":"no_fixture_match","path_prefix":"src","language":"rust"}"#,
            "--root",
        ])
        .arg(repo.path())
        .env("SYMFORGE_NO_DAEMON", "1")
        .env("SYMFORGE_HOME", home.path())
        .output()
        .unwrap();
    assert!(output.status.success());
    let output: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(output["value"], json!([]));
    assert_eq!(
        output["notices"],
        json!([notice(1, "search_text", 0, RUST_SCOPE_WITH_TESTS)])
    );
}

#[test]
fn python_references_return_one_row_per_reference_line() {
    let repo = tempfile::tempdir().unwrap();
    let files = [
        (
            "src/pkg/__init__.py",
            "from .helpers import greet_once as greet_once\n",
        ),
        ("src/pkg/helpers.py", "def greet_once():\n    return 1\n"),
        (
            "src/pkg/app.py",
            "from .helpers import greet_once\n\n\ndef main():\n    return greet_once()\n",
        ),
        (
            "tests/test_pkg.py",
            "import pkg\n\n\ndef test_greet():\n    assert pkg.greet_once() == 1\n",
        ),
    ];
    for (path, source) in files {
        let path = repo.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, source).unwrap();
    }
    let output = run(
        &repo,
        r#"
refs = find_references(name="greet_once", limit=50, max_per_file=50)
[len(refs), len(set([r["path"] + ":" + str(r["line"]) for r in refs]))]
"#,
    );
    assert_eq!(
        output["value"],
        json!([3, 3]),
        "expected 3 rows, one per distinct path:line (src/pkg/app.py:1 import, src/pkg/app.py:5 and tests/test_pkg.py:5 calls): {output}"
    );
}

#[test]
fn python_reference_alias_dedup_preserves_distinct_uses_on_one_line() {
    let repo = tempfile::tempdir().unwrap();
    let files = [
        (
            "src/pkg/__init__.py",
            "from .helpers import greet_once as greet_once\n",
        ),
        ("src/pkg/helpers.py", "def greet_once():\n    return 1\n"),
        (
            "src/pkg/app.py",
            "from .helpers import greet_once\n\n\ndef main():\n    return greet_once() + greet_once()\n",
        ),
        (
            "tests/test_pkg.py",
            "import pkg\n\n\ndef test_greet():\n    assert pkg.greet_once() == 1\n",
        ),
    ];
    for (path, source) in files {
        let path = repo.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, source).unwrap();
    }
    let output = run(
        &repo,
        r#"
refs = find_references(name="greet_once", limit=50, max_per_file=50)
[len(refs), len(set([r["path"] + ":" + str(r["line"]) for r in refs]))]
"#,
    );
    assert_eq!(
        output["value"],
        json!([4, 3]),
        "the two calls on src/pkg/app.py:5 are distinct references even though they share a line: {output}"
    );
}

#[test]
fn star_dot_rs_equals_double_star_dot_rs() {
    let repo = tempfile::tempdir().unwrap();
    for path in [
        "lib.rs",
        "src/a.rs",
        "src/lib.rs",
        "src/x/y.rs",
        "web/app.ts",
    ] {
        let path = repo.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "pub fn g() { let glob_probe = 1; }\n").unwrap();
    }
    let output = run(
        &repo,
        r#"
def paths(rows):
    return sorted([row["path"] for row in rows])
{"star": paths(search_text(query="glob_probe", glob="*.rs")),
 "double": paths(search_text(query="glob_probe", glob="**/*.rs")),
 "rooted": paths(search_text(query="glob_probe", glob="/lib.rs")),
 "rooted_exclude": paths(search_text(query="glob_probe", glob="*.rs", exclude_glob="/lib.rs")),
 "dir": paths(search_text(query="glob_probe", glob="src/"))}
"#,
    );
    let expected = json!(["lib.rs", "src/a.rs", "src/lib.rs", "src/x/y.rs"]);
    assert_eq!(output["value"]["double"], expected, "{output}");
    assert_eq!(output["value"]["star"], expected, "{output}");
    assert_eq!(output["value"]["rooted"], json!(["lib.rs"]), "{output}");
    assert_eq!(
        output["value"]["rooted_exclude"],
        json!(["src/a.rs", "src/lib.rs", "src/x/y.rs"]),
        "{output}"
    );
    assert_eq!(
        output["value"]["dir"],
        json!(["src/a.rs", "src/lib.rs", "src/x/y.rs"]),
        "{output}"
    );
}

#[test]
fn path_scoped_references_note_the_uses_they_cannot_tie() {
    let repo = tempfile::tempdir().unwrap();
    for (path, source) in [
        (
            "Conn.kt",
            "package app\nclass Conn {\n    fun close() {}\n    fun again() { this.close() }\n}\n",
        ),
        (
            "Main.kt",
            "package app\nfun f(conn: Conn, stream: InputStream) {\n    stream.close()\n}\n",
        ),
        ("src/db.rs", "pub fn connect() {}\n"),
        ("src/user.rs", "fn run() {\n    prelude::connect();\n}\n"),
    ] {
        let path = repo.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, source).unwrap();
    }
    for (name, path, lines, site) in [
        ("close", "Conn.kt", json!([4]), "Main.kt:3"),
        ("connect", "src/db.rs", json!([]), "src/user.rs:2"),
    ] {
        let script = format!("[r['line'] for r in find_references(name='{name}', path='{path}')]");
        let output = run(&repo, &script);
        assert_eq!(output["value"], lines, "{output}");
        let notes = output["notes"].to_string();
        assert!(
            notes.contains("partial;")
                && notes.contains("could not be tied to this definition")
                && notes.contains(site),
            "{output}"
        );
    }
}

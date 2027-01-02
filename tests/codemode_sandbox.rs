//! Feature 037 Slice 1: Pure-Rust Monty sandbox, capability containment,
//! resource limits, value conversion, spill-on-overflow, and stub/idiom drift tests.

#![cfg(feature = "server")]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};
use symforge::codemode::{
    CODE_READ_OPS, CodeBackendError, CodeModeLimits, CodeModeRunner, CodeReadOp, ExecuteOutcome,
    ExecuteRequest, ExecuteStatus, execute_script, render_idioms, render_stubs,
};

fn mock_backend(op: CodeReadOp, kwargs: Map<String, Value>) -> Result<Value, CodeBackendError> {
    match op {
        CodeReadOp::SearchSymbols => {
            let q = kwargs.get("query").and_then(Value::as_str).unwrap_or("");
            Ok(json!([
                {
                    "path": "src/protocol/surface_probe.rs",
                    "name": format!("{q}_fn"),
                    "kind": "fn",
                    "start_line": 42,
                    "end_line": 68,
                    "tier": "exact"
                }
            ]))
        }
        CodeReadOp::FindReferences => Ok(json!([
            {
                "path": "src/protocol/mod.rs",
                "line": 120,
                "text": "enforce_compact_surface(name)?;",
                "enclosing_symbol": "call_tool",
                "caller_kind": "fn"
            },
            {
                "path": "tests/surface_default.rs",
                "line": 15,
                "text": "enforce_compact_surface(\"search_text\")",
                "enclosing_symbol": "test_gate",
                "caller_kind": "fn"
            }
        ])),
        CodeReadOp::GetSymbol => {
            let count = kwargs
                .get("targets")
                .and_then(Value::as_array)
                .map_or(1, Vec::len);
            Ok(json!([
                {
                    "path": "src/protocol/mod.rs",
                    "name": "call_tool",
                    "kind": "fn",
                    "start_line": 100,
                    "end_line": 140,
                    "source": format!("fn call_tool() {{ /* batch={count} */ }}"),
                    "refusal": Value::Null,
                    "withheld_reason": Value::Null
                }
            ]))
        }
        _ => Ok(json!({"op": op.as_str(), "kwargs": kwargs})),
    }
}

#[test]
fn multi_step_python_chain_executes_and_returns_distilled_json() {
    let runner = CodeModeRunner::default();
    let code = r#"
hits = search_symbols(query="enforce_compact", kind="fn")
refs = find_references(name=hits[0]["name"], kind="call")
non_test = [{"path": r["path"], "name": r["enclosing_symbol"]} for r in refs if not r["path"].startswith("tests/")]
bodies = get_symbol(targets=non_test)
print("checked", len(refs), "refs")
{"hit": hits[0]["path"], "non_test_callers": len(non_test), "body": bodies[0]["source"]}
"#;
    let out = runner.execute(code, &mock_backend);
    assert_eq!(
        out.status,
        ExecuteStatus::Ok,
        "unexpected error: {:?}",
        out.error
    );
    assert_eq!(out.calls, 3);
    assert_eq!(out.stdout, "checked 2 refs\n");
    assert_eq!(
        out.value,
        Some(json!({
            "hit": "src/protocol/surface_probe.rs",
            "non_test_callers": 1,
            "body": "fn call_tool() { /* batch=1 */ }"
        }))
    );
}

#[test]
fn rendered_idioms_example_runs_in_monty() {
    let guide = render_idioms();
    let (_, fence) = guide.split_once("```python\n").expect("worked example");
    let (script, _) = fence.split_once("\n```").expect("closing fence");
    let backend = |op: CodeReadOp, kwargs: Map<String, Value>| {
        if op == CodeReadOp::FindReferences {
            let row = |line| json!({"path":"src/a.ts", "enclosing_symbol":"render", "caller_kind":"method", "enclosing_line":line});
            return Ok(json!([row(4), row(4), row(19)]));
        }
        if op == CodeReadOp::GetSymbol {
            let targets = kwargs["targets"].as_array().unwrap();
            assert_eq!(targets.len(), 2);
            assert_eq!(targets[0]["symbol_line"], 4);
            assert_eq!(targets[1]["symbol_line"], 19);
            assert_eq!(targets[1]["kind"], "method");
        }
        mock_backend(op, kwargs)
    };
    let out = CodeModeRunner::default().execute(script, &backend);
    assert_eq!(out.status, ExecuteStatus::Ok, "{:?}", out.error);
    assert_eq!(out.calls, 3);
    let result = out.value.expect("example output");
    assert_eq!(result["visible_caller_count"], 2);
    assert_eq!(
        result["caller_bodies"][0]["source"],
        "fn call_tool() { /* batch=2 */ }"
    );
}

#[test]
fn positional_arguments_raise_type_error_with_signature_hint() {
    let runner = CodeModeRunner::default();
    let many = vec!["\"x\""; 40].join(", ");
    let out = runner.execute(&format!("search_symbols({many})"), &mock_backend);
    assert_eq!(out.status, ExecuteStatus::Error);
    assert_eq!(
        out.calls, 0,
        "positional rejection happens before backend call"
    );
    let err = out.error.expect("error payload");
    assert_eq!(err.kind, "type_error");
    assert_eq!(err.exception_type, "TypeError");
    assert!(
        err.message.contains("40 positional") && err.message.contains("def search_symbols(*,"),
        "got message: {}",
        err.message
    );
}

#[test]
fn positional_arguments_that_fit_bind_in_signature_order_with_a_note() {
    let (_dir, backend) = friction_backend();
    let (value, notes) = served(&backend, r#"search_text("sample_target")"#);
    assert!(!value.as_array().expect("rows").is_empty(), "{value}");
    assert_eq!(
        notes,
        vec![r#"call 1 search_text: Bound positional arguments to "query"."#.to_owned()]
    );
    let out = CodeModeRunner::default()
        .execute(r#"search_text("sample_target", query="other")"#, &backend);
    let err = out.error.expect("error payload");
    assert_eq!(err.exception_type, "TypeError");
    assert!(err.message.contains("\"query\""), "{}", err.message);
}

#[test]
fn a_lone_positional_get_symbol_argument_is_the_name() {
    let (_dir, backend) = friction_backend();
    let (value, notes) = served(&backend, r#"get_symbol("sample_target")"#);
    let rows = value.as_array().expect("rows");
    assert_eq!(rows.len(), 1, "{value}");
    assert_eq!(rows[0]["name"], "sample_target", "{value}");
    assert!(rows[0]["source"].is_string(), "{value}");
    assert_eq!(
        notes,
        vec![r#"call 1 get_symbol: Bound positional arguments to "name"."#.to_owned()]
    );
}

#[test]
fn a_list_with_items_of_the_wrong_type_is_named_by_its_item_type() {
    let (_dir, backend) = friction_backend();
    let (_value, notes) = served(&backend, r#"file_context(path="src/lib.rs", sections=[1])"#);
    assert_eq!(
        notes,
        vec![
            r#"call 1 file_context: Ignored "sections": not a list of strings; the default was used."#
                .to_owned()
        ]
    );
}

#[test]
fn a_tool_that_is_not_a_code_function_answers_with_a_value_and_names_the_route() {
    let (_dir, backend) = friction_backend();
    let out = CodeModeRunner::default().execute(
        r#"
a = search_text(query="sample_target")
h = health()
c = get_file_context(path="src/lib.rs")
[len(a) > 0, h["error"], "outline" in str(c) or len(str(c)) > 0]
"#,
        &backend,
    );
    assert_eq!(out.status, ExecuteStatus::Ok, "{out:?}");
    assert_eq!(
        out.value,
        Some(json!([true, "not_available", true])),
        "{out:?}"
    );
    assert_eq!(
        out.notes,
        vec![
            "call 2 file_context: get_file_context is file_context in code mode.".to_owned(),
            "health is not a code-mode function; call status outside code_execute.".to_owned(),
        ],
        "{out:?}"
    );
}

#[test]
fn a_misspelt_function_names_the_nearest_code_function_and_keeps_earlier_results() {
    let (_dir, backend) = friction_backend();
    let out = CodeModeRunner::default().execute(
        r#"
a = search_text(query="sample_target")
serch_text(query="x")
"#,
        &backend,
    );
    assert_eq!(out.status, ExecuteStatus::Error, "{out:?}");
    let err = out.error.as_ref().expect("error payload");
    assert_eq!(err.exception_type, "NameError");
    assert!(err.message.contains("search_text"), "{}", err.message);
    assert!(out.partial.is_some(), "{out:?}");
}

#[test]
fn filesystem_env_and_external_imports_are_blocked_by_zero_egress_sandbox() {
    let runner = CodeModeRunner::default();

    for (label, snippet, expected_exc) in [
        ("open", r#"open(".env").read()"#, "PermissionError"),
        (
            "os_listdir",
            r#"import os; os.listdir(".")"#,
            "PermissionError",
        ),
        (
            "pathlib_read",
            r#"import pathlib; pathlib.Path("Cargo.toml").read_text()"#,
            "PermissionError",
        ),
        ("urllib", r#"import urllib.request"#, "ModuleNotFoundError"),
        ("socket", r#"import socket"#, "ModuleNotFoundError"),
    ] {
        let out = runner.execute(snippet, &mock_backend);
        assert_eq!(out.status, ExecuteStatus::Error, "case {label} should fail");
        let err = out.error.expect("error info");
        assert_eq!(
            err.exception_type, expected_exc,
            "case {label} expected {expected_exc}, got {err:?}"
        );
    }
}

#[test]
fn sleep_resolves_immediately_under_zero_sleep_policy() {
    let runner = CodeModeRunner::default();
    let t0 = Instant::now();
    let out = runner.execute("import time\ntime.sleep(5)\n42", &mock_backend);
    let elapsed = t0.elapsed();
    assert_eq!(
        out.status,
        ExecuteStatus::Ok,
        "sleep should not fail: {:?}",
        out.error
    );
    assert_eq!(out.value, Some(json!(42)));
    assert!(
        elapsed < Duration::from_millis(500),
        "SleepMode::Zero should not sleep wall clock, took {elapsed:?}"
    );
}

#[test]
fn infinite_loop_is_preempted_by_feed_timeout() {
    let limits = CodeModeLimits {
        max_feed_duration: Duration::from_millis(50),
        ..CodeModeLimits::default()
    };
    let runner = CodeModeRunner::new(limits);
    let t0 = Instant::now();
    let out = runner.execute("while True:\n    pass\n", &mock_backend);
    let elapsed = t0.elapsed();
    assert_eq!(out.status, ExecuteStatus::Error);
    let err = out.error.expect("timeout error");
    assert_eq!(err.kind, "timeout");
    assert_eq!(err.exception_type, "TimeoutError");
    assert!(
        elapsed < Duration::from_secs(2),
        "took too long to preempt: {elapsed:?}"
    );
}

#[test]
fn large_allocation_is_rejected_before_oom() {
    let limits = CodeModeLimits {
        max_memory_bytes: 4 * 1024 * 1024,
        ..CodeModeLimits::default()
    };
    let runner = CodeModeRunner::new(limits);
    let out = runner.execute("'x' * 100_000_000", &mock_backend);
    assert_eq!(out.status, ExecuteStatus::Error);
    let err = out.error.expect("memory error");
    assert_eq!(err.kind, "memory_limit");
    assert_eq!(err.exception_type, "MemoryError");
}

#[test]
fn deep_recursion_is_capped_without_stack_overflow() {
    let limits = CodeModeLimits {
        max_recursion_depth: 40,
        ..CodeModeLimits::default()
    };
    let runner = CodeModeRunner::new(limits);
    let out = runner.execute("def f(n):\n    return f(n + 1)\nf(0)\n", &mock_backend);
    assert_eq!(out.status, ExecuteStatus::Error);
    let err = out.error.expect("recursion error");
    assert_eq!(err.kind, "recursion_limit");
    assert_eq!(err.exception_type, "RecursionError");
}

#[test]
fn calls_past_max_host_calls_return_empty_values_with_one_note() {
    let calls = AtomicUsize::new(0);
    let counting_backend = |_op: CodeReadOp, _kw: Map<String, Value>| {
        calls.fetch_add(1, Ordering::Relaxed);
        Ok(json!([{"name": "x"}]))
    };
    let limits = CodeModeLimits {
        max_host_calls: 5,
        ..CodeModeLimits::default()
    };
    let runner = CodeModeRunner::new(limits);
    let code = r#"
got = []
for i in range(50):
    got.append(len(search_symbols(query="x")))
{"total": len(got), "nonempty": len([g for g in got if g])}
"#;
    let out = runner.execute(code, &counting_backend);
    assert_eq!(out.status, ExecuteStatus::Ok, "{out:?}");
    assert_eq!(out.calls, 5);
    assert_eq!(calls.load(Ordering::Relaxed), 5);
    assert_eq!(out.value, Some(json!({"total": 50, "nonempty": 5})));
    assert_eq!(
        out.notes,
        vec![
            "max_host_calls=5 reached: calls 6-50 (search_symbols x45) did not run and returned [] or an error dict; split the work across scripts."
                .to_owned()
        ]
    );
}

#[test]
fn a_runaway_host_call_loop_stops_with_suspension_limit() {
    let runner = CodeModeRunner::default();
    let max = runner.limits().max_host_calls;
    let code = format!(
        "for i in range({}):\n    search_symbols(query=\"x\")\n",
        max * 10
    );
    let out = runner.execute(&code, &mock_backend);
    assert_eq!(out.status, ExecuteStatus::Error, "{out:?}");
    assert_eq!(out.calls, max);
    assert_eq!(
        out.error.as_ref().map(|err| err.kind.as_str()),
        Some("suspension_limit"),
        "{out:?}"
    );
}

fn ghost_backend(op: CodeReadOp, kwargs: Map<String, Value>) -> Result<Value, CodeBackendError> {
    match op {
        CodeReadOp::SymbolContext => Err(CodeBackendError::refusal(
            "not_found",
            "no symbol named ghost",
        )),
        CodeReadOp::FindDependents => {
            Err(CodeBackendError::refusal("not_found", "no file nope.rs"))
        }
        _ => mock_backend(op, kwargs),
    }
}

#[test]
fn failed_call_returns_a_value_and_the_script_finishes() {
    let runner = CodeModeRunner::default();
    let out = runner.execute(
        r#"
a = search_symbols(query="x")
b = symbol_context(name="ghost")
c = find_references(name="x")
{"a": len(a), "b": b, "c": len(c)}
"#,
        &ghost_backend,
    );
    assert_eq!(out.status, ExecuteStatus::Ok, "{out:?}");
    assert_eq!(out.calls, 3);
    assert_eq!(
        out.value,
        Some(json!({
            "a": 1,
            "b": {"error": "not_found", "message": "no symbol named ghost"},
            "c": 2
        }))
    );
    assert_eq!(
        out.notes,
        vec!["call 2 symbol_context: not_found: no symbol named ghost".to_owned()]
    );

    let out = runner.execute(
        "deps = find_dependents(path='nope.rs')
{'deps': deps, 'n': len(deps)}",
        &ghost_backend,
    );
    assert_eq!(out.status, ExecuteStatus::Ok, "{out:?}");
    assert_eq!(out.value, Some(json!({"deps": [], "n": 0})));
    assert_eq!(
        out.notes,
        vec!["call 1 find_dependents: not_found: no file nope.rs".to_owned()]
    );
}

#[test]
fn daemon_transport_error_still_stops_the_script() {
    let backend = |_op: CodeReadOp, _kw: Map<String, Value>| -> Result<Value, CodeBackendError> {
        Err(CodeBackendError::refusal(
            "daemon_transport",
            "connection refused",
        ))
    };
    let out = CodeModeRunner::default().execute(
        "search_symbols(query='x')
'after'",
        &backend,
    );
    assert_eq!(out.status, ExecuteStatus::Error, "{out:?}");
    assert_eq!(
        out.outcome_class(),
        symforge::protocol::result_status::OutcomeClass::InternalFailure,
        "{out:?}"
    );
    let err = out.error.expect("transport error");
    assert_eq!(err.kind, "daemon_transport", "{err:?}");
    assert!(err.message.contains("daemon_transport:"), "{err:?}");
}

#[test]
fn a_script_error_keeps_the_results_of_completed_calls() {
    let runner = CodeModeRunner::new(CodeModeLimits {
        lean_output: true,
        ..CodeModeLimits::default()
    });
    let out = runner.execute(
        "s = search_symbols(query='x')
r = find_references(name='x')
1/0",
        &mock_backend,
    );
    assert_eq!(out.status, ExecuteStatus::Error, "{out:?}");
    let partial = out.partial.as_ref().expect("partial results");
    assert_eq!(
        partial["call 1 search_symbols"],
        mock_backend(
            CodeReadOp::SearchSymbols,
            json_kwargs(json!({"query": "x"}))
        )
        .unwrap()
    );
    assert_eq!(
        partial["call 2 find_references"],
        mock_backend(CodeReadOp::FindReferences, Map::new()).unwrap()
    );
    let lean = out.lean_text.as_deref().expect("lean error text");
    assert!(
        lean.starts_with("Script stopped: ZeroDivisionError"),
        "{lean}"
    );
    assert!(
        lean.contains(
            "Calls that ran (the script value was not built):
call 1 search_symbols:"
        ),
        "{lean}"
    );
}

#[test]
fn a_stopped_script_cuts_its_stdout_at_whole_lines_with_one_note_and_no_spill() {
    let spill = tempfile::tempdir().unwrap();
    let mut request = ExecuteRequest::new("for i in range(200):\n    print('line ' + str(i))\n1/0");
    request.limits = CodeModeLimits {
        lean_output: true,
        max_output_chars: 256,
        ..CodeModeLimits::default()
    };
    request.spill_dir = Some(spill.path().to_path_buf());
    let out = execute_script(&request, &mock_backend);
    assert_eq!(out.status, ExecuteStatus::Error, "{out:?}");
    assert_eq!(out.truncated, Some(true), "{out:?}");
    assert_eq!(out.spill_path, None, "{out:?}");
    assert_eq!(std::fs::read_dir(spill.path()).unwrap().count(), 0);
    let shown = out.stdout.lines().count();
    assert!(shown > 0 && shown < 200, "{shown}");
    assert!(out.stdout.ends_with('\n'), "{:?}", out.stdout);
    let note = format!("stdout cut to fit 256 chars: {shown} of 200 lines shown.");
    assert_eq!(out.notes, vec![note.clone()]);
    let lean = out.lean_text.as_deref().expect("lean error text");
    assert!(lean.ends_with(&format!("\n\nNote: {note}")), "{lean}");
    assert!(!lean.contains("stdout truncated"), "{lean}");

    request.limits.lean_output = false;
    let out = execute_script(&request, &mock_backend);
    assert_eq!(out.notes, vec![note]);
    assert!(out.spill_path.is_some(), "{out:?}");
}

#[test]
fn the_index_wait_never_outlasts_the_caller_budget() {
    let limits = CodeModeLimits {
        max_feed_duration: Duration::from_secs(1),
        ready_wait: Duration::from_secs(5),
        ..CodeModeLimits::default()
    }
    .clamped();
    assert_eq!(limits.ready_wait, Duration::from_secs(1));
}

fn json_kwargs(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

#[test]
fn index_loading_is_waited_out_within_one_execution_budget() {
    let attempts = AtomicUsize::new(0);
    let backend = |op: CodeReadOp, kw: Map<String, Value>| {
        if attempts.fetch_add(1, Ordering::Relaxed) < 2 {
            return Err(CodeBackendError::refusal(
                "index_loading",
                "index is still loading; retry shortly",
            ));
        }
        mock_backend(op, kw)
    };
    let runner = CodeModeRunner::new(CodeModeLimits {
        ready_wait: Duration::from_secs(2),
        ..CodeModeLimits::default()
    });
    let out = runner.execute("len(search_symbols(query='x'))", &backend);
    assert_eq!(out.status, ExecuteStatus::Ok, "{out:?}");
    assert_eq!(out.value, Some(json!(1)));
    assert!(out.notes.is_empty(), "{:?}", out.notes);
    assert_eq!(attempts.load(Ordering::Relaxed), 3);
}

#[test]
fn loading_read_returns_a_retry_notice_on_the_first_attempt_by_default() {
    let attempts = AtomicUsize::new(0);
    let backend = |op: CodeReadOp, kw: Map<String, Value>| {
        if attempts.fetch_add(1, Ordering::Relaxed) == 0 {
            return Err(CodeBackendError::refusal(
                "index_loading",
                "index is still loading",
            ));
        }
        mock_backend(op, kw)
    };
    let runner = CodeModeRunner::new(CodeModeLimits::default());
    let out = runner.execute("search_symbols(query='x')", &backend);
    assert_eq!(attempts.load(Ordering::Relaxed), 1);
    assert!(
        out.notes
            .iter()
            .any(|note| note.contains("status") && note.contains("again")),
        "{out:?}"
    );
}

#[test]
fn index_loading_past_the_wait_gives_values_and_one_note() {
    let backend = |_op: CodeReadOp, _kw: Map<String, Value>| -> Result<Value, CodeBackendError> {
        Err(CodeBackendError::refusal(
            "index_loading",
            "index is still loading; retry shortly",
        ))
    };
    let runner = CodeModeRunner::new(CodeModeLimits {
        ready_wait: Duration::from_millis(50),
        ..CodeModeLimits::default()
    });
    let started = Instant::now();
    let out = runner.execute(
        "a = search_symbols(query='x')
b = symbol_context(name='x')
c = search_symbols(query='y')
[a, b, c]",
        &backend,
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(out.status, ExecuteStatus::Ok, "{out:?}");
    assert_eq!(
        out.notes,
        vec![
            "call 1 search_symbols (+2 more calls, also symbol_context): index still loading after this script waited 50 ms in total; run the script again shortly (status shows progress)."
                .to_owned()
        ]
    );
    assert_eq!(out.failed_calls, 3);
    assert_eq!(out.failure_kinds, vec!["index_loading".to_owned()]);
}

#[test]
fn the_same_note_repeats_once_with_a_call_count() {
    let out = CodeModeRunner::default().execute(
        "[symbol_context(name='ghost') for i in range(5)]",
        &ghost_backend,
    );
    assert_eq!(out.status, ExecuteStatus::Ok, "{out:?}");
    assert_eq!(
        out.notes,
        vec!["call 1 symbol_context (+4 more calls): not_found: no symbol named ghost".to_owned()]
    );
}

#[test]
fn oversized_output_spills_losslessly_to_disk_and_caps_inline_preview() {
    let temp = tempfile::tempdir().expect("tempdir");
    let req = ExecuteRequest {
        code: "{'big': 'é' * 4000}".to_owned(),
        limits: CodeModeLimits {
            max_output_chars: 512,
            ..CodeModeLimits::default()
        },
        spill_dir: Some(temp.path().to_path_buf()),
    };
    let out = execute_script(&req, &mock_backend);
    assert_eq!(out.status, ExecuteStatus::Ok);
    assert_eq!(out.truncated, Some(true));
    let spill = out.spill_path.expect("spill_path present");
    let saved: Value = serde_json::from_str(&std::fs::read_to_string(&spill).expect("read spill"))
        .expect("parse spill");
    assert_eq!(
        saved["value"]["big"].as_str().map(|s| s.chars().count()),
        Some(4000)
    );
}

struct CappedBackend;

impl symforge::codemode::CodeReadBackend for CappedBackend {
    fn execute_op(
        &self,
        op: CodeReadOp,
        kwargs: Map<String, Value>,
    ) -> Result<Value, CodeBackendError> {
        mock_backend(op, kwargs)
    }

    fn execute_op_with_completeness(
        &self,
        op: CodeReadOp,
        kwargs: Map<String, Value>,
        _already_listed: &std::collections::BTreeSet<String>,
    ) -> Result<symforge::codemode::CodeReadResult, CodeBackendError> {
        Ok(symforge::codemode::CodeReadResult {
            value: mock_backend(op, kwargs)?,
            withheld: Vec::new(),
            notes: Vec::new(),
            receipt: Default::default(),
            completeness: symforge::codemode::CodeReadCompleteness {
                omitted_rows: 7,
                ..Default::default()
            },
        })
    }
}

#[test]
fn spill_files_carry_the_host_call_notices() {
    let temp = tempfile::tempdir().expect("tempdir");
    for code in [
        "find_references(name='x')\n{'big': 'é' * 4000}",
        "find_references(name='x')\nprint('é' * 4000)\n1/0",
    ] {
        let req = ExecuteRequest {
            code: code.to_owned(),
            limits: CodeModeLimits {
                max_output_chars: 512,
                ..CodeModeLimits::default()
            },
            spill_dir: Some(temp.path().to_path_buf()),
        };
        let out = execute_script(&req, &CappedBackend);
        assert_eq!(out.notices.len(), 1, "{code}");
        let spill = out.spill_path.expect("spill_path present");
        let saved: Value =
            serde_json::from_str(&std::fs::read_to_string(&spill).expect("read spill"))
                .expect("parse spill");
        assert_eq!(saved["notices"][0]["op"], "find_references", "{code}");
        assert_eq!(saved["notices"][0]["omitted_rows"], 7, "{code}");
    }
}

#[test]
fn lean_output_inlines_values_whose_lean_text_fits_although_their_json_does_not() {
    let temp = tempfile::tempdir().expect("tempdir");
    let code = "[{'kind': 'fn', 'name': 'n' + str(i), 'path': 'src/x.rs'} for i in range(100)]";
    let request = |lean_output| ExecuteRequest {
        code: code.to_owned(),
        limits: CodeModeLimits {
            max_output_chars: 2000,
            lean_output,
            ..CodeModeLimits::default()
        },
        spill_dir: Some(temp.path().to_path_buf()),
    };

    let lean = execute_script(&request(true), &mock_backend);
    assert_eq!(lean.status, ExecuteStatus::Ok);
    assert_eq!(lean.truncated, None);
    assert_eq!(lean.spill_path, None);
    let value = lean.value.as_ref().expect("inline value");
    assert!(serde_json::to_string(value).unwrap().len() > 2000);
    let text = lean.lean_text.as_deref().expect("lean text");
    assert_eq!(text, symforge::codemode::lean::render_lean(value));
    assert!(text.chars().count() <= 2000);
    assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);

    let json = execute_script(&request(false), &mock_backend);
    assert_eq!(json.truncated, Some(true));
    assert_eq!(json.lean_text, None);
    assert!(json.spill_path.is_some());
}

const UNIFORM_ROWS: &str = "[{'kind': 'fn', 'name': 'symbol_number_' + str(i), 'line': i, 'path': 'src/x.rs'} for i in range(3000)]";

fn uniform_row(i: usize) -> Value {
    json!({"kind": "fn", "name": format!("symbol_number_{i}"), "line": i, "path": "src/x.rs"})
}

fn cut_request(
    code: &str,
    max_output_chars: usize,
    lean_output: bool,
    dir: &std::path::Path,
) -> ExecuteRequest {
    ExecuteRequest {
        code: code.to_owned(),
        limits: CodeModeLimits {
            max_output_chars,
            lean_output,
            ..CodeModeLimits::default()
        },
        spill_dir: Some(dir.to_path_buf()),
    }
}

fn lean_body(text: &str) -> &str {
    text.split_once("\n\nNote: ").map_or(text, |(body, _)| body)
}

#[test]
fn lean_over_cap_keeps_whole_rows_and_one_cut_note() {
    let temp = tempfile::tempdir().expect("tempdir");
    let out = execute_script(
        &cut_request(UNIFORM_ROWS, 32_000, true, temp.path()),
        &mock_backend,
    );
    assert_eq!(out.status, ExecuteStatus::Ok, "{out:?}");
    assert_eq!(out.truncated, Some(true));
    assert_eq!(out.spill_path, None);
    assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
    let text = out.lean_text.as_deref().expect("lean text");
    let body = lean_body(text);
    assert!(body.chars().count() <= 32_000, "{}", body.chars().count());
    let mut lines = body.lines();
    let header = lines.next().expect("header");
    let tabs = header.matches('\t').count();
    let mut data = 0;
    for line in lines.filter(|line| !line.starts_with("@ ")) {
        assert_eq!(line.matches('\t').count(), tabs, "cut row: {line:?}");
        data += 1;
    }
    assert!(data > 100 && data < 3000, "{data}");
    let one_more = Value::Array((0..=data).map(uniform_row).collect());
    assert!(
        symforge::codemode::lean::render_lean(&one_more)
            .chars()
            .count()
            > 32_000,
        "{data} rows kept but one more would also fit"
    );
    let cut: Vec<&String> = out
        .notes
        .iter()
        .filter(|n| n.contains("of 3000 rows shown"))
        .collect();
    assert_eq!(cut.len(), 1, "{:?}", out.notes);
    assert!(
        cut[0].starts_with(&format!(
            "value cut to fit 32000 chars: {data} of 3000 rows shown"
        )),
        "{}",
        cut[0]
    );
    assert!(text.ends_with(&format!("\n\nNote: {}", cut[0])), "{text}");
}

#[test]
fn json_over_cap_value_is_a_prefix_of_whole_rows_and_the_spill_is_lossless() {
    let temp = tempfile::tempdir().expect("tempdir");
    let out = execute_script(
        &cut_request(UNIFORM_ROWS, 32_000, false, temp.path()),
        &mock_backend,
    );
    assert_eq!(out.status, ExecuteStatus::Ok, "{out:?}");
    assert_eq!(out.truncated, Some(true));
    let rows = out
        .value
        .as_ref()
        .and_then(Value::as_array)
        .expect("row list");
    assert!(!rows.is_empty() && rows.len() < 3000, "{}", rows.len());
    for (i, row) in rows.iter().enumerate() {
        assert_eq!(row, &uniform_row(i));
    }
    assert!(serde_json::to_string(&out.value).unwrap().chars().count() <= 32_000);
    assert_eq!(
        out.notes,
        vec![format!(
            "value cut to fit 32000 chars: {} of 3000 rows shown; narrow with limit=, path_prefix= or slicing.",
            rows.len()
        )]
    );
    let saved: Value = serde_json::from_str(
        &std::fs::read_to_string(out.spill_path.as_ref().expect("spill_path")).unwrap(),
    )
    .unwrap();
    let all = saved["value"].as_array().expect("spilled rows");
    assert_eq!(all.len(), 3000);
    assert_eq!(all[2999], uniform_row(2999));
}

#[test]
fn oversized_single_string_is_cut_at_a_line_boundary_with_a_note() {
    let temp = tempfile::tempdir().expect("tempdir");
    let code = "'\\n'.join(['line ' + str(i) for i in range(5000)])";
    let full: String = (0..5000).map(|i| format!("line {i}\n")).collect();
    for lean in [true, false] {
        let out = execute_script(&cut_request(code, 2000, lean, temp.path()), &mock_backend);
        assert_eq!(out.status, ExecuteStatus::Ok, "{out:?}");
        let kept = out
            .value
            .as_ref()
            .and_then(Value::as_str)
            .expect("string value");
        assert!(!kept.is_empty());
        assert!(
            full.starts_with(&format!("{kept}\n")),
            "cut mid-line: {:?}",
            &kept[kept.len().saturating_sub(20)..]
        );
        let shown = kept.lines().count();
        assert_eq!(
            out.notes,
            vec![format!(
                "value cut to fit 2000 chars: {shown} of 5000 lines shown; narrow with limit=, path_prefix= or slicing."
            )]
        );
        if lean {
            let text = out.lean_text.as_deref().expect("lean text");
            assert_eq!(lean_body(text), kept);
        }
    }
}

#[test]
fn nested_object_trims_its_largest_array_first() {
    let temp = tempfile::tempdir().expect("tempdir");
    let code = "{'small': [1, 2, 3], 'big': ['x' * 20 for i in range(3000)], 'name': 'keep'}";
    for lean in [true, false] {
        let out = execute_script(&cut_request(code, 2000, lean, temp.path()), &mock_backend);
        assert_eq!(out.status, ExecuteStatus::Ok, "{out:?}");
        let value = out.value.as_ref().expect("value");
        assert_eq!(value["small"], json!([1, 2, 3]));
        assert_eq!(value["name"], "keep");
        let big = value["big"].as_array().expect("big");
        assert!(!big.is_empty() && big.len() < 3000, "{}", big.len());
        assert_eq!(out.notes.len(), 1, "{:?}", out.notes);
        assert!(
            out.notes[0].contains(&format!("{} of 3000 rows shown", big.len())),
            "{:?}",
            out.notes
        );
    }
}

#[test]
fn large_stdout_is_cut_at_whole_lines_and_notes_survive() {
    let temp = tempfile::tempdir().expect("tempdir");
    let code = "for i in range(3000):\n    print('out line ' + str(i))\nsymbol_context(name='ghost')\n'done'";
    for lean in [true, false] {
        let out = execute_script(&cut_request(code, 2000, lean, temp.path()), &ghost_backend);
        assert_eq!(out.status, ExecuteStatus::Ok, "{out:?}");
        assert_eq!(out.value, Some(json!("done")));
        let room = if lean { 2000 - 4 - 9 } else { 2000 - 6 };
        assert!(
            out.stdout.chars().count() > 1000 && out.stdout.chars().count() <= room,
            "{}",
            out.stdout.chars().count()
        );
        let shown = out.stdout.lines().count();
        assert!(shown > 0);
        for (i, line) in out.stdout.lines().enumerate() {
            assert_eq!(line, format!("out line {i}"));
        }
        assert!(out.stdout.ends_with('\n'));
        assert_eq!(
            out.notes,
            vec![
                "call 1 symbol_context: not_found: no symbol named ghost".to_owned(),
                format!("stdout cut to fit 2000 chars: {shown} of 3000 lines shown."),
            ]
        );
        if lean {
            let text = out.lean_text.as_deref().expect("lean text");
            assert!(text.starts_with("done\nstdout:\nout line 0\n"), "{text}");
            assert!(text.ends_with(&format!(
                "\n\nNote: call 1 symbol_context: not_found: no symbol named ghost\nNote: stdout cut to fit 2000 chars: {shown} of 3000 lines shown."
            )), "{text}");
        }
    }
}

#[test]
fn large_stdout_and_large_value_share_the_budget() {
    let temp = tempfile::tempdir().expect("tempdir");
    let code = format!("for i in range(3000):\n    print('out line ' + str(i))\n{UNIFORM_ROWS}");
    let out = execute_script(
        &cut_request(&code, 32_000, true, temp.path()),
        &mock_backend,
    );
    assert_eq!(out.status, ExecuteStatus::Ok, "{out:?}");
    let stdout = out.stdout.chars().count();
    assert!(stdout <= 16_000 && stdout > 16_000 - 20, "{stdout}");
    let rows = out.value.as_ref().and_then(Value::as_array).expect("rows");
    let body = lean_body(out.lean_text.as_deref().expect("lean text"));
    assert!(body.chars().count() <= 32_000, "{}", body.chars().count());
    let one_more = Value::Array((0..=rows.len()).map(uniform_row).collect());
    assert!(
        symforge::codemode::lean::render_lean(&one_more)
            .chars()
            .count()
            + "\nstdout:\n".len()
            + stdout
            > 32_000,
        "{} rows kept but one more would also fit",
        rows.len()
    );
    assert_eq!(out.notes.len(), 2, "{:?}", out.notes);
}

fn value_note(out: &ExecuteOutcome) -> &str {
    let found: Vec<&String> = out
        .notes
        .iter()
        .filter(|n| n.starts_with("value cut to fit "))
        .collect();
    assert_eq!(found.len(), 1, "{:?}", out.notes);
    found[0]
}

#[test]
fn one_huge_row_has_its_string_cut_and_every_row_survives() {
    let temp = tempfile::tempdir().expect("tempdir");
    let code = "[{'name': 'a', 'source': 'x' * 40000}, {'name': 'b'}, {'name': 'c'}]";
    for lean in [true, false] {
        let out = execute_script(&cut_request(code, 32_000, lean, temp.path()), &mock_backend);
        assert_eq!(out.status, ExecuteStatus::Ok, "{out:?}");
        let rows = out.value.as_ref().and_then(Value::as_array).expect("rows");
        assert_eq!(rows.len(), 3, "{rows:?}");
        assert_eq!(rows[1], json!({"name": "b"}));
        assert_eq!(rows[2], json!({"name": "c"}));
        assert_eq!(rows[0]["name"], "a");
        let source = rows[0]["source"].as_str().expect("source");
        assert!(
            source.len() > 20_000 && source.len() < 40_000,
            "{}",
            source.len()
        );
        assert_eq!(
            value_note(&out),
            format!(
                "value cut to fit 32000 chars: [0].source: {} of 40000 chars shown; narrow with limit=, path_prefix= or slicing.",
                source.len()
            )
        );
    }
}

#[test]
fn two_large_lists_keep_the_first_and_the_note_names_the_dropped_key() {
    let temp = tempfile::tempdir().expect("tempdir");
    let code = "{'defs': ['d' * 20 for i in range(3000)], 'refs': ['r' * 20 for i in range(3000)]}";
    for lean in [true, false] {
        let out = execute_script(&cut_request(code, 2000, lean, temp.path()), &mock_backend);
        assert_eq!(out.status, ExecuteStatus::Ok, "{out:?}");
        let value = out
            .value
            .as_ref()
            .and_then(Value::as_object)
            .expect("object");
        for (key, list) in value {
            let list = list.as_array().expect("list");
            assert!(!list.is_empty(), "{key} was emptied: {value:?}");
        }
        let defs = value["defs"].as_array().expect("defs");
        assert!(!value.contains_key("refs"), "{value:?}");
        assert_eq!(
            value_note(&out),
            format!(
                "value cut to fit 2000 chars: 1 of 2 entries shown (dropped refs), defs: {} of 3000 rows shown; narrow with limit=, path_prefix= or slicing.",
                defs.len()
            )
        );
    }
}

fn inline_chars(out: &ExecuteOutcome) -> usize {
    match &out.lean_text {
        Some(text) => text.chars().count(),
        None => serde_json::to_string(out.value.as_ref().expect("value"))
            .unwrap()
            .chars()
            .count(),
    }
}

#[test]
fn a_small_overshoot_drops_trailing_rows_and_keeps_every_kept_row_whole() {
    let temp = tempfile::tempdir().expect("tempdir");
    let code = "[['src/live_index/search_' + str(1000 + i) + '.rs', i] for i in range(1000)]";
    for lean in [true, false] {
        let whole = execute_script(
            &cut_request(code, 1_000_000, lean, temp.path()),
            &mock_backend,
        );
        let max = inline_chars(&whole) - 15;
        let out = execute_script(&cut_request(code, max, lean, temp.path()), &mock_backend);
        assert_eq!(out.status, ExecuteStatus::Ok, "{out:?}");
        let rows = out.value.as_ref().and_then(Value::as_array).expect("rows");
        assert!(rows.len() >= 990 && rows.len() < 1000, "{}", rows.len());
        for (i, row) in rows.iter().enumerate() {
            assert_eq!(
                row,
                &json!([format!("src/live_index/search_{}.rs", 1000 + i), i]),
                "row {i} was cut"
            );
        }
        assert_eq!(
            value_note(&out),
            format!(
                "value cut to fit {max} chars: {} of 1000 rows shown; narrow with limit=, path_prefix= or slicing.",
                rows.len()
            )
        );
    }
}

#[test]
fn lean_cut_keeps_a_partial_string_when_its_json_size_overstates_its_lean_size() {
    let temp = tempfile::tempdir().expect("tempdir");
    let code =
        "[{'name': 'a', 'source': '\"' * 3000}] + [{'name': 'row' + str(i)} for i in range(400)]";
    let whole = execute_script(
        &cut_request(code, 1_000_000, true, temp.path()),
        &mock_backend,
    );
    let max = inline_chars(&whole) - 4000;
    let out = execute_script(&cut_request(code, max, true, temp.path()), &mock_backend);
    assert_eq!(out.status, ExecuteStatus::Ok, "{out:?}");
    let rows = out.value.as_ref().and_then(Value::as_array).expect("rows");
    assert_eq!(rows[0]["name"], "a");
    let source = rows[0]["source"].as_str().expect("source");
    assert!(!source.is_empty(), "source was emptied: {:?}", out.notes);
    let body = lean_body(out.lean_text.as_deref().expect("lean text"));
    assert!(body.chars().count() <= max, "{}", body.chars().count());
}

#[test]
fn a_dict_of_many_small_lists_loses_trailing_keys_not_their_rows() {
    let temp = tempfile::tempdir().expect("tempdir");
    let code = "{'file_' + str(i): [i, i] for i in range(2000)}";
    for lean in [true, false] {
        let out = execute_script(&cut_request(code, 2000, lean, temp.path()), &mock_backend);
        assert_eq!(out.status, ExecuteStatus::Ok, "{out:?}");
        let value = out
            .value
            .as_ref()
            .and_then(Value::as_object)
            .expect("object");
        assert!(value.len() > 10 && value.len() < 2000, "{}", value.len());
        for (key, list) in value {
            let i: i64 = key.trim_start_matches("file_").parse().expect("index");
            assert_eq!(list, &json!([i, i]), "{key}");
        }
        assert_eq!(
            value_note(&out),
            format!(
                "value cut to fit 2000 chars: {} of 2000 entries shown (dropped {} +{} more); narrow with limit=, path_prefix= or slicing.",
                value.len(),
                {
                    let mut keys: Vec<String> = (0..2000).map(|i| format!("file_{i}")).collect();
                    keys.sort();
                    keys.swap_remove(value.len())
                },
                2000 - value.len() - 1
            )
        );
    }
}

#[test]
fn a_cut_single_line_value_is_counted_in_chars() {
    let temp = tempfile::tempdir().expect("tempdir");
    for lean in [true, false] {
        let out = execute_script(
            &cut_request("'x' * 5000", 2000, lean, temp.path()),
            &mock_backend,
        );
        assert_eq!(out.status, ExecuteStatus::Ok, "{out:?}");
        let kept = out.value.as_ref().and_then(Value::as_str).expect("string");
        assert!(kept.len() > 1900 && kept.len() < 5000, "{}", kept.len());
        assert_eq!(
            out.notes,
            vec![format!(
                "value cut to fit 2000 chars: {} of 5000 chars shown; narrow with limit=, path_prefix= or slicing.",
                kept.len()
            )]
        );
    }
}

#[test]
fn a_cut_single_line_stdout_is_counted_in_chars() {
    let temp = tempfile::tempdir().expect("tempdir");
    for lean in [true, false] {
        let out = execute_script(
            &cut_request("print('y' * 5000)\n'done'", 2000, lean, temp.path()),
            &mock_backend,
        );
        assert_eq!(out.status, ExecuteStatus::Ok, "{out:?}");
        assert_eq!(out.value, Some(json!("done")));
        let shown = out.stdout.chars().count();
        assert!(shown > 1000 && shown < 2000, "{shown}");
        assert_eq!(
            out.notes,
            vec![format!(
                "stdout cut to fit 2000 chars: {shown} of 5001 chars shown."
            )]
        );
    }
}

#[test]
fn stubs_and_idioms_stay_in_exact_lockstep_with_registered_ops() {
    assert_eq!(CODE_READ_OPS.len(), 16);
    let index = render_stubs(None, None);
    let idioms = render_idioms();

    for desc in CODE_READ_OPS {
        assert_eq!(CodeReadOp::from_name(desc.name), Some(desc.op));
        let sig = desc.op.signature_one_liner();
        assert!(
            index.contains(&sig),
            "empty-query stub index missing signature `{sig}`"
        );
        assert!(
            idioms.contains(&sig),
            "idioms guide missing signature `{sig}`"
        );

        let detailed = render_stubs(Some(desc.name), Some(3));
        assert!(
            detailed.contains("TypedDict") && detailed.contains(&sig),
            "detailed stub for `{}` missing TypedDict or signature:\n{detailed}",
            desc.name
        );
    }

    // Mutating tools must never appear in the sandbox catalog.
    for forbidden in [
        "symforge_edit",
        "replace_symbol_body",
        "edit_within_symbol",
        "insert_symbol",
        "delete_symbol",
        "batch_edit",
        "batch_insert",
        "batch_rename",
        "index_folder",
        "checkpoint_now",
        "curate_knowledge",
        "secret_remediate",
        "analyze_file_impact",
    ] {
        assert_eq!(
            CodeReadOp::from_name(forbidden),
            None,
            "mutating tool `{forbidden}` must not be representable in CodeReadOp"
        );
    }
}

#[test]
fn spill_ring_evicts_oldest_files_beyond_32_and_respects_allow_spill_files_false() {
    let temp = tempfile::tempdir().expect("tempdir");

    // 1. Remote/shared lane (`allow_spill_files = false`) truncates inline without writing disk files.
    let no_spill_req = ExecuteRequest {
        code: "{'big': 'z' * 2000}".to_owned(),
        limits: CodeModeLimits {
            max_output_chars: 256,
            allow_spill_files: false,
            ..CodeModeLimits::default()
        },
        spill_dir: Some(temp.path().to_path_buf()),
    };
    let no_spill_out = execute_script(&no_spill_req, &mock_backend);
    assert_eq!(no_spill_out.status, ExecuteStatus::Ok);
    assert_eq!(no_spill_out.truncated, Some(true));
    assert!(
        no_spill_out.spill_path.is_none(),
        "allow_spill_files=false must not emit a spill_path"
    );
    assert!(no_spill_out.total_bytes.unwrap_or(0) >= 2000);
    assert_eq!(
        std::fs::read_dir(temp.path()).unwrap().count(),
        0,
        "allow_spill_files=false must write zero files"
    );

    // 2. Local lane (`allow_spill_files = true`): writing 36 spills evicts the oldest so <= 32 remain.
    let mut recorded_paths = Vec::new();
    for idx in 0..36 {
        let req = ExecuteRequest {
            code: format!("{{'idx': {idx}, 'pad': 'x' * 2000}}"),
            limits: CodeModeLimits {
                max_output_chars: 256,
                allow_spill_files: true,
                ..CodeModeLimits::default()
            },
            spill_dir: Some(temp.path().to_path_buf()),
        };
        let out = execute_script(&req, &mock_backend);
        assert_eq!(out.status, ExecuteStatus::Ok);
        let p = out.spill_path.expect("spill_path created");
        assert!(
            p.contains("symforge-code-spill-") && p.ends_with(".json"),
            "unexpected spill filename: {p}"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "spill file must be owner-only 0o600");
        }
        recorded_paths.push(p);
    }

    let remaining_in_dir = std::fs::read_dir(temp.path()).unwrap().count();
    assert!(
        remaining_in_dir <= 32,
        "spill ring buffer must cap retained spill files at <= 32, found {remaining_in_dir}"
    );
    assert!(
        !std::path::Path::new(&recorded_paths[0]).exists(),
        "oldest spill file should have been evicted"
    );
    assert!(
        std::path::Path::new(recorded_paths.last().unwrap()).exists(),
        "newest spill file must still exist"
    );
}

#[test]
fn local_backend_serves_unknown_kwargs_and_invalid_enum_or_range_values_with_notes() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    std::fs::write(
        dir.path().join("src/lib.rs"),
        "pub fn sample_target() -> usize { 7 }\n",
    )
    .unwrap();

    let backend =
        symforge::codemode::LocalCodeBackend::open_read_only(dir.path()).expect("open backend");
    let runner = CodeModeRunner::default();

    for (label, snippet, expected_substr) in [
        (
            "unknown_top_level_kwarg",
            r#"search_symbols(query="sample", bogus=1)"#,
            "Ignored \"bogus\": not an argument",
        ),
        (
            "unknown_find_references_kwarg",
            r#"find_references(name="sample_target", file="zz-secret")"#,
            "Ignored \"file\": not an argument; valid arguments: ",
        ),
        (
            "invalid_repo_map_detail_enum",
            r#"repo_map(detail="zz-secret")"#,
            "not one of \"compact\", \"full\", \"tree\"",
        ),
        (
            "invalid_find_references_mode_enum",
            r#"find_references(name="sample_target", mode="zz-secret")"#,
            "not one of \"references\", \"implementations\"",
        ),
        (
            "invalid_file_context_section",
            r#"file_context(path="src/lib.rs", sections=["git"])"#,
            "\"outline\", \"imports\", \"consumers\"",
        ),
        (
            "zero_limit_raised_to_minimum",
            r#"search_symbols(query="sample", limit=0)"#,
            "\"limit\" = 0 is below its minimum of 1; 1 was used.",
        ),
        (
            "context_above_maximum_find_references",
            r#"find_references(name="sample_target", context=21)"#,
            "\"context\" = 21 is above its maximum of 20; 20 was used.",
        ),
        (
            "context_above_maximum_search_text",
            r#"search_text(query="sample_target", context=21)"#,
            "\"context\" = 21 is above its maximum of 20; 20 was used.",
        ),
    ] {
        let out = runner.execute(snippet, &backend);
        assert_eq!(
            out.status,
            ExecuteStatus::Ok,
            "case `{label}` must return a value, got {out:?}"
        );
        assert_eq!(out.failed_calls, 0, "case `{label}`: {out:?}");
        let note = out.notes.join("\n");
        assert!(
            out.notes.len() == 1 && note.contains(expected_substr),
            "case `{label}` expected `{expected_substr}` in `{note}`"
        );
        assert!(
            !note.contains("zz-secret") && !note.contains("invalid_request"),
            "case `{label}` must not echo a string value: `{note}`"
        );
    }
}

#[test]
fn local_backend_returns_numbered_source_windows_around_reference_and_text_hits() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    std::fs::write(
        dir.path().join("src/target.rs"),
        "pub fn hit_target() -> usize {\n    7\n}\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("src/lib.rs"),
        "pub fn a() -> usize { hit_target() }\npub fn b() -> usize {\n    1\n}\npub fn c() -> usize { hit_target() }\npub fn d() -> usize {\n    2\n}\npub fn e() -> usize { hit_target() }\n",
    )
    .unwrap();
    let backend =
        symforge::codemode::LocalCodeBackend::open_read_only(dir.path()).expect("open backend");
    let runner = CodeModeRunner::default();
    let run = |snippet: &str| {
        let out = runner.execute(snippet, &backend);
        assert_eq!(out.status, ExecuteStatus::Ok, "{snippet}: {out:?}");
        out.value.expect("value")
    };

    let lines = [
        "pub fn a() -> usize { hit_target() }",
        "pub fn b() -> usize {",
        "    1",
        "}",
        "pub fn c() -> usize { hit_target() }",
        "pub fn d() -> usize {",
        "    2",
        "}",
        "pub fn e() -> usize { hit_target() }",
    ];
    let window = |from: usize, to: usize| {
        (from..=to)
            .map(|n| format!("{n}: {}", lines[n - 1]))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let expected_windows = [window(1, 3), window(3, 7), window(7, 9)];

    for (plain, zero, two) in [
        (
            r#"find_references(name="hit_target")"#,
            r#"find_references(name="hit_target", context=0)"#,
            r#"find_references(name="hit_target", context=2)"#,
        ),
        (
            r#"search_text(query="hit_target()", path_prefix="src/lib.rs")"#,
            r#"search_text(query="hit_target()", path_prefix="src/lib.rs", context=0)"#,
            r#"search_text(query="hit_target()", path_prefix="src/lib.rs", context=2)"#,
        ),
    ] {
        let plain_rows = run(plain);
        assert_eq!(run(zero), plain_rows, "{zero}");
        let plain_rows = plain_rows.as_array().expect("rows").clone();
        assert_eq!(plain_rows.len(), 3, "{plain}: {plain_rows:?}");
        assert!(plain_rows.iter().all(|row| row.get("context").is_none()));

        let rows = run(two).as_array().expect("rows").clone();
        assert_eq!(rows.len(), 3, "{two}: {rows:?}");
        for ((row, plain_row), expected) in rows.iter().zip(&plain_rows).zip(&expected_windows) {
            let mut stripped = row.as_object().expect("row object").clone();
            assert_eq!(
                stripped.remove("context"),
                Some(Value::String(expected.clone())),
                "{two}"
            );
            assert_eq!(&Value::Object(stripped), plain_row, "{two}");
        }
    }
}

#[test]
fn notes_stop_at_ten_lines_and_each_line_is_capped() {
    let backend = |_op: CodeReadOp, kw: Map<String, Value>| -> Result<Value, CodeBackendError> {
        let name = kw.get("name").and_then(Value::as_str).unwrap_or("");
        Err(CodeBackendError::refusal(
            "not_found",
            format!("{name} {}; pass `path`", "x".repeat(400)),
        ))
    };
    let out = CodeModeRunner::default().execute(
        "[symbol_context(name='s' + str(i)) for i in range(12)]",
        &backend,
    );
    assert_eq!(out.status, ExecuteStatus::Ok, "{out:?}");
    assert_eq!(out.notes.len(), 11, "{:?}", out.notes);
    assert_eq!(out.notes[10], "+2 more notes");
    assert!(
        out.notes[..10]
            .iter()
            .all(|note| note.chars().count() == 245
                && note.contains("x ... x")
                && note.ends_with("; pass `path`")),
        "{:?}",
        out.notes
    );
}

const FRICTION_LIB: &str = "pub fn sample_target() -> usize { 7 }\npub fn caller_one() -> usize { sample_target() }\npub trait Shape { fn area(&self) -> usize; }\npub struct Square;\nimpl Shape for Square { fn area(&self) -> usize { sample_target() } }\n";

fn friction_backend() -> (tempfile::TempDir, symforge::codemode::LocalCodeBackend) {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    std::fs::write(dir.path().join("src/lib.rs"), FRICTION_LIB).unwrap();
    let backend =
        symforge::codemode::LocalCodeBackend::open_read_only(dir.path()).expect("open backend");
    (dir, backend)
}

fn served(backend: &symforge::codemode::LocalCodeBackend, snippet: &str) -> (Value, Vec<String>) {
    let out = CodeModeRunner::default().execute(snippet, backend);
    assert_eq!(out.status, ExecuteStatus::Ok, "{snippet}: {out:?}");
    assert_eq!(out.failed_calls, 0, "{snippet} must be served: {out:?}");
    (out.value.expect("value"), out.notes)
}

#[test]
fn unknown_argument_is_ignored_with_a_did_you_mean_note() {
    let (_dir, backend) = friction_backend();
    let (value, notes) = served(
        &backend,
        r#"search_text(query="sample_target", file_glob="*.rs")"#,
    );
    assert!(!value.as_array().expect("rows").is_empty(), "{value}");
    assert_eq!(
        notes,
        vec![
            r#"call 1 search_text: Ignored "file_glob": not an argument; did you mean "glob"?"#
                .to_owned()
        ]
    );
}

#[test]
fn an_unreadable_optional_argument_is_dropped_with_a_note_naming_it() {
    let (_dir, backend) = friction_backend();
    for limit in [r#""abc""#, "2.7"] {
        let (value, notes) = served(
            &backend,
            &format!(r#"search_text(query="sample_target", limit={limit})"#),
        );
        assert!(!value.as_array().expect("rows").is_empty(), "{value}");
        assert_eq!(
            notes,
            vec![
                r#"call 1 search_text: Ignored "limit": not an integer; the default was used."#
                    .to_owned()
            ],
            "{limit}"
        );
    }
}

#[test]
fn an_unknown_key_that_sorts_before_a_wrong_type_still_leaves_the_call_served() {
    let (_dir, backend) = friction_backend();
    for (snippet, unknown, dropped) in [
        (
            r#"search_text(query="sample_target", ignore_case=True, limit="all")"#,
            "ignore_case",
            "limit",
        ),
        (
            r#"search_text(aaa=1, query="sample_target", limit=[1])"#,
            "aaa",
            "limit",
        ),
        (
            r#"search_text(query="sample_target", max_per_file="x", limt=3)"#,
            "limt",
            "max_per_file",
        ),
    ] {
        let (value, notes) = served(&backend, snippet);
        assert!(
            !value.as_array().expect("rows").is_empty(),
            "{snippet}: {value}"
        );
        assert!(
            notes
                .iter()
                .any(|note| note.contains(&format!("Ignored \"{unknown}\": not an argument"))),
            "{snippet}: {notes:?}"
        );
        assert!(
            notes.iter().any(|note| note.contains(&format!(
                "Ignored \"{dropped}\": not an integer; the default was used."
            ))),
            "{snippet}: {notes:?}"
        );
    }
}

#[test]
fn a_wrong_type_next_to_an_unknown_key_is_named_and_the_key_still_noted() {
    let (_dir, backend) = friction_backend();
    let (value, notes) = served(
        &backend,
        r#"search_text(query="sample_target", limt=5, limit=[1])"#,
    );
    assert!(!value.as_array().expect("rows").is_empty(), "{value}");
    assert_eq!(
        notes,
        vec![
            r#"call 1 search_text: Ignored "limt": not an argument; did you mean "limit"?"#
                .to_owned(),
            r#"call 1 search_text: Ignored "limit": not an integer; the default was used."#
                .to_owned(),
        ]
    );
}

#[test]
fn two_unreadable_optional_arguments_with_the_same_error_are_both_dropped() {
    let (_dir, backend) = friction_backend();
    let (value, notes) = served(
        &backend,
        r#"search_text(query="sample_target", limit="abc", max_per_file="abc")"#,
    );
    assert!(!value.as_array().expect("rows").is_empty(), "{value}");
    assert_eq!(
        notes,
        vec![
            r#"call 1 search_text: Ignored "limit": not an integer; the default was used."#
                .to_owned(),
            r#"call 1 search_text: Ignored "max_per_file": not an integer; the default was used."#
                .to_owned(),
        ]
    );
}

#[test]
fn a_list_of_dicts_with_a_bad_entry_is_refused_with_the_decoder_reason() {
    let (_dir, backend) = friction_backend();
    let out = CodeModeRunner::default().execute(
        r#"get_symbol(targets=[{"name": "sample_target"}])"#,
        &backend,
    );
    assert_eq!(out.failed_calls, 1, "{out:?}");
    assert_eq!(out.notes.len(), 1, "{out:?}");
    let note = &out.notes[0];
    assert!(note.contains(r#""targets""#), "{note}");
    assert!(note.contains("missing field `path`"), "{note}");
    assert!(!note.contains("the default was used"), "{note}");
    assert!(!note.contains("requires `name`"), "{note}");
}

#[test]
fn a_lone_dict_for_a_list_of_dicts_is_read_as_a_one_entry_list() {
    let (_dir, backend) = friction_backend();
    let (value, notes) = served(
        &backend,
        r#"get_symbol(targets={"path": "src/lib.rs", "name": "sample_target"})"#,
    );
    assert!(
        value.to_string().contains("pub fn sample_target"),
        "{value}"
    );
    assert!(notes.is_empty(), "{notes:?}");
}

#[test]
fn a_script_whose_only_call_is_outside_code_mode_is_not_reported_found() {
    let (_dir, backend) = friction_backend();
    let out = CodeModeRunner::default().execute("health()", &backend);
    assert_eq!(out.status, ExecuteStatus::Ok, "{out:?}");
    assert_eq!(out.calls, 1, "{out:?}");
    assert_eq!(out.failed_calls, 1, "{out:?}");
    assert_eq!(
        out.outcome_class(),
        symforge::protocol::result_status::OutcomeClass::InvalidRequest,
        "{out:?}"
    );
}

#[test]
fn a_script_whose_every_call_missed_is_not_reported_found() {
    use symforge::protocol::result_status::OutcomeClass;

    let (_dir, backend) = friction_backend();
    let out = CodeModeRunner::default().execute(r#"get_symbol(name="qqzzxx_absent")"#, &backend);
    assert_eq!(out.status, ExecuteStatus::Ok, "{out:?}");
    assert_eq!(out.outcome_class(), OutcomeClass::NotFound, "{out:?}");
    let out = CodeModeRunner::default().execute(
        r#"[get_symbol(name="qqzzxx_absent"), search_text(query="sample_target")]"#,
        &backend,
    );
    assert_eq!(out.outcome_class(), OutcomeClass::Found, "{out:?}");
    let out = CodeModeRunner::default().execute(r#"search_text(query="qqzzxx_absent")"#, &backend);
    assert_eq!(out.outcome_class(), OutcomeClass::EmptyResult, "{out:?}");
    let out = CodeModeRunner::default().execute(
        r#"[search_text(query="qqzzxx_absent"), inspect_match(path="src/lib.rs")]"#,
        &backend,
    );
    assert_eq!(out.failed_calls, 1, "{out:?}");
    assert_eq!(out.outcome_class(), OutcomeClass::EmptyResult, "{out:?}");

    let (_empty, backend) = repo_backend(&[]);
    let out = CodeModeRunner::default().execute(
        r#"[search_symbols(query="main"), search_text(query="main"), repo_map()]"#,
        &backend,
    );
    assert_eq!(out.status, ExecuteStatus::Ok, "{out:?}");
    assert_eq!(out.outcome_class(), OutcomeClass::EmptyResult, "{out:?}");
    let out = CodeModeRunner::default().execute(
        r#"[search_symbols(query="main"), get_symbol(name="main"), file_content(path="x.rs"), repo_map()]"#,
        &backend,
    );
    assert_eq!(out.outcome_class(), OutcomeClass::NotFound, "{out:?}");
}

#[test]
fn an_integer_out_of_its_field_range_is_noted_with_the_range_reason_not_its_type() {
    let (_dir, backend) = friction_backend();
    let out = CodeModeRunner::default().execute("detect_impact(depth=300)", &backend);
    assert!(
        out.notes.contains(
            &r#"call 1 detect_impact: "depth" = 300 is above its maximum of 5; 5 was used."#
                .to_owned()
        ),
        "{out:?}"
    );
    let (value, notes) = served(
        &backend,
        r#"inspect_match(path="src/lib.rs", line=1, context=99999999999)"#,
    );
    assert!(value.get("excerpt").is_some(), "{value}");
    assert!(notes.is_empty(), "{notes:?}");
    let (value, notes) = served(&backend, r#"what_changed(since=999999999999999999999999)"#);
    assert_eq!(value["paths"], json!([]), "{value}");
    assert!(notes.is_empty(), "{notes:?}");
    let (value, notes) = served(
        &backend,
        r#"inspect_match(path="src/lib.rs", line=99999999999)"#,
    );
    assert!(value.get("excerpt").is_some(), "{value}");
    assert_eq!(
        notes,
        vec![
            r#"call 1 inspect_match: "line" = 99999999999 is past the end of src/lib.rs (5 lines); 5 was used."#
                .to_owned()
        ]
    );
    let (value, notes) = served(&backend, r#"inspect_match(path="src/lib.rs", line=-1)"#);
    assert!(value.get("excerpt").is_some(), "{value}");
    assert_eq!(
        notes,
        vec![
            r#"call 1 inspect_match: "line" = -1 is below its minimum of 1; 1 was used."#
                .to_owned()
        ]
    );
}

#[test]
fn a_negative_line_on_an_empty_file_never_claims_a_minimum_of_zero() {
    let (_dir, backend) =
        repo_backend(&[("src/lib.rs", "pub fn sample() {}\n"), ("src/empty.rs", "")]);
    let notes = noted(&backend, r#"inspect_match(path="src/empty.rs", line=-1)"#);
    assert!(!format!("{notes:?}").contains("minimum of 0"), "{notes:?}");
    assert_eq!(
        notes.first().map(String::as_str),
        Some(r#"call 1 inspect_match: "line" = -1 is below its minimum of 1; 1 was used."#),
        "{notes:?}"
    );
}

#[test]
fn a_negative_optional_integer_falls_back_to_its_default() {
    let (_dir, backend) = friction_backend();
    let (_value, notes) = served(
        &backend,
        r#"inspect_match(path="src/lib.rs", line=1, sibling_limit=-1)"#,
    );
    assert_eq!(
        notes,
        vec![
            r#"call 1 inspect_match: Ignored "sibling_limit": below its minimum of 0; the default was used."#
                .to_owned()
        ]
    );
    let notes = noted(&backend, r#"what_changed(since="-99999999999999999999")"#);
    assert!(!format!("{notes:?}").contains("minimum of 0"), "{notes:?}");
    assert!(
        notes.contains(
            &r#"call 1 what_changed: Ignored "since": below its minimum of -9223372036854775808; the default was used."#
                .to_owned()
        ),
        "{notes:?}"
    );
}

#[test]
fn an_integer_above_u64_is_capped_not_dropped() {
    let (_dir, backend) = friction_backend();
    let (value, notes) = served(
        &backend,
        r#"inspect_match(path="src/lib.rs", line=1, context=10**20)"#,
    );
    assert!(value.get("excerpt").is_some(), "{value}");
    assert!(notes.is_empty(), "{notes:?}");
}

#[test]
fn a_note_folded_across_functions_names_each_function() {
    let (_dir, backend) = friction_backend();
    let (_value, notes) = served(
        &backend,
        r#"[search_text("sample_target"), search_symbols("sample_target"), search_text("sample")]"#,
    );
    assert_eq!(
        notes,
        vec![
            r#"call 1 search_text (+2 more calls, also search_symbols): Bound positional arguments to "query"."#
                .to_owned(),
        ],
        "{notes:?}"
    );
}

#[test]
fn symforge_mcp_tools_outside_code_mode_name_their_real_route() {
    let (_dir, backend) = friction_backend();
    let out = CodeModeRunner::default().execute(
        "[status()[\"error\"], symforge_edit()[\"error\"], index_folder()[\"error\"]]",
        &backend,
    );
    assert_eq!(out.status, ExecuteStatus::Ok, "{out:?}");
    assert_eq!(
        out.notes,
        vec![
            "status is not a code-mode function; call status outside code_execute.".to_owned(),
            "symforge_edit is not a code-mode function; edit with symforge_edit outside code_execute."
                .to_owned(),
            "index_folder is an MCP tool, not a code-mode function; call it outside code_execute."
                .to_owned(),
        ],
        "{out:?}"
    );
}

#[test]
fn a_missing_required_argument_is_named_with_the_signature() {
    let (_dir, backend) = friction_backend();
    for (snippet, argument) in [
        ("file_content()", r#""path""#),
        ("search_text()", r#""query""#),
        ("find_references()", r#""name""#),
        ("symbol_context()", r#""name""#),
        ("search_files()", r#""query""#),
    ] {
        let out = CodeModeRunner::default().execute(snippet, &backend);
        let message = out
            .value
            .as_ref()
            .map(|v| v.to_string())
            .unwrap_or_default()
            + &out.notes.join("\n");
        assert!(
            message.contains(&format!("needs {argument}")) && message.contains("Signature: "),
            "{snippet}: {out:?}"
        );
        assert!(
            !message.contains("missing field") && !message.contains("EmptyQueryOrTerms"),
            "{snippet}: {out:?}"
        );
    }
}

#[test]
fn unknown_argument_without_a_near_name_lists_the_valid_names() {
    let (_dir, backend) = friction_backend();
    let (value, notes) = served(
        &backend,
        r#"find_references(name="sample_target", file="src/lib.rs")"#,
    );
    assert!(!value.as_array().expect("rows").is_empty(), "{value}");
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(
        notes[0].starts_with(
            r#"call 1 find_references: Ignored "file": not an argument; valid arguments: "#
        ) && notes[0].contains("path")
            && !notes[0].contains("did you mean")
            && !notes[0].contains("src/lib.rs"),
        "{notes:?}"
    );
}

#[test]
fn unknown_nested_key_is_ignored() {
    let (_dir, backend) = friction_backend();
    let (value, notes) = served(
        &backend,
        r#"get_symbol(targets=[{"path": "src/lib.rs", "name": "sample_target", "zz": 1}])"#,
    );
    assert_eq!(value[0]["name"], "sample_target", "{value}");
    assert!(value[0]["source"].as_str().is_some(), "{value}");
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].contains("\"targets.0.zz\""), "{notes:?}");
}

#[test]
fn limit_above_the_cap_is_used_at_the_cap_with_a_note() {
    let (_dir, backend) = friction_backend();
    let (value, notes) = served(&backend, r#"search_symbols(query="a", limit=500)"#);
    assert!(value.as_array().expect("rows").len() <= 100);
    assert_eq!(
        notes,
        vec![
            r#"call 1 search_symbols: "limit" = 500 is above its maximum of 100; 100 was used."#
                .to_owned()
        ]
    );
}

#[test]
fn context_above_20_uses_20() {
    let (_dir, backend) = friction_backend();
    for snippet in [
        r#"search_text(query="sample_target", context=40)"#,
        r#"find_references(name="sample_target", context=40)"#,
    ] {
        let (value, notes) = served(&backend, snippet);
        assert!(value[0]["context"].as_str().is_some(), "{snippet}: {value}");
        assert_eq!(notes.len(), 1, "{snippet}: {notes:?}");
        assert!(
            notes[0].ends_with(r#""context" = 40 is above its maximum of 20; 20 was used."#),
            "{snippet}: {notes:?}"
        );
    }
}

#[test]
fn zero_based_start_line_is_read_as_1() {
    let (_dir, backend) = friction_backend();
    let (value, notes) = served(
        &backend,
        r#"file_content(path="src/lib.rs", start_line=0, end_line=3)"#,
    );
    let content = value["content"].as_str().expect("content");
    assert!(
        content.contains("sample_target() -> usize")
            && content.contains("pub trait Shape")
            && !content.contains("pub struct Square"),
        "{content}"
    );
    assert_eq!(
        notes,
        vec![
            r#"call 1 file_content: "start_line" = 0 is below its minimum of 1; 1 was used."#
                .to_owned()
        ]
    );
}

#[test]
fn search_text_limit_over_10000_is_capped_not_refused() {
    let (_dir, backend) = friction_backend();
    let (value, notes) = served(
        &backend,
        r#"search_text(query="sample_target", limit=20000)"#,
    );
    assert!(!value.as_array().expect("rows").is_empty());
    assert_eq!(
        notes,
        vec![
            r#"call 1 search_text: "limit" = 20000 is above its maximum of 500; 500 was used."#
                .to_owned()
        ]
    );
}

#[test]
fn an_argument_dropped_for_its_mode_gets_only_the_ignored_note() {
    let (_dir, backend) = friction_backend();
    for (snippet, expected) in [
        (
            r#"get_symbol(symbol_line=0, targets=[{"path": "src/lib.rs", "name": "sample_target"}])"#,
            r#"call 1 get_symbol: Ignored "symbol_line": not used when "targets" is given."#,
        ),
        (
            r#"find_references(name="Shape", mode="implementations", context=40)"#,
            r#"call 1 find_references: Ignored "context": not used when mode is "implementations"."#,
        ),
    ] {
        let (_value, notes) = served(&backend, snippet);
        assert_eq!(notes, vec![expected.to_owned()], "{snippet}");
    }
}

fn noted(backend: &symforge::codemode::LocalCodeBackend, snippet: &str) -> Vec<String> {
    let out = CodeModeRunner::default().execute(snippet, backend);
    assert_eq!(out.status, ExecuteStatus::Ok, "{snippet}: {out:?}");
    out.notes
}

#[test]
fn a_failed_call_keeps_the_notes_of_its_adjusted_arguments() {
    let (_dir, backend) = friction_backend();
    let notes = noted(&backend, r#"file_content(path="src/nope.rs", end_linee=3)"#);
    assert_eq!(notes.len(), 2, "{notes:?}");
    assert_eq!(
        notes[0],
        r#"call 1 file_content: Ignored "end_linee": not an argument; did you mean "end_line"?"#
    );
    assert!(
        notes[1].starts_with("call 1 file_content: not_found: File not found: src/nope.rs"),
        "{notes:?}"
    );
}

#[test]
fn numbers_outside_the_field_type_are_set_to_the_nearest_bound() {
    let (_dir, backend) = friction_backend();
    let (value, notes) = served(&backend, r#"search_symbols(query="sample", limit=-1)"#);
    assert!(!value.as_array().expect("rows").is_empty(), "{value}");
    assert_eq!(
        notes,
        vec![
            r#"call 1 search_symbols: "limit" = -1 is below its minimum of 1; 1 was used."#
                .to_owned()
        ]
    );
    let (value, notes) = served(
        &backend,
        r#"file_content(path="src/lib.rs", start_line=99999999999)"#,
    );
    assert!(
        value["content"]
            .as_str()
            .is_some_and(|content| content.contains("exceeds file length")),
        "{value}"
    );
    assert!(notes.is_empty(), "{notes:?}");
}

#[test]
fn did_you_mean_skips_a_name_the_call_already_gives() {
    let (_dir, backend) = friction_backend();
    let (_value, notes) = served(
        &backend,
        r#"search_text(query="sample_target", query_regex=True)"#,
    );
    assert_eq!(
        notes,
        vec![
            r#"call 1 search_text: Ignored "query_regex": not an argument; did you mean "regex"?"#
                .to_owned()
        ]
    );
}

#[test]
fn a_blank_name_refusal_names_the_near_miss_key() {
    let (_dir, backend) = friction_backend();
    let notes = noted(
        &backend,
        r#"get_symbol(path="src/lib.rs", nme="sample_target")"#,
    );
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(
        notes[0].contains(r#"requires a non-empty "name""#)
            && notes[0].contains(r#""nme" is not an argument; did you mean "name"?"#),
        "{notes:?}"
    );
}

#[test]
fn a_top_level_kind_beside_targets_gets_only_the_ignored_note() {
    let (_dir, backend) = friction_backend();
    let (_value, notes) = served(
        &backend,
        r#"get_symbol(kind="zz", targets=[{"path": "src/lib.rs", "name": "sample_target"}])"#,
    );
    assert_eq!(
        notes,
        vec![r#"call 1 get_symbol: Ignored "kind": not used when "targets" is given."#.to_owned()]
    );
}

#[test]
fn count_grouping_serves_context_with_a_note() {
    let (_dir, backend) = friction_backend();
    let (plain, _) = served(
        &backend,
        r#"search_text(query="sample_target", group_by="count")"#,
    );
    let (value, notes) = served(
        &backend,
        r#"search_text(query="sample_target", group_by="count", context=2)"#,
    );
    assert_eq!(value, plain);
    assert_eq!(
        notes,
        vec![
            r#"call 1 search_text: Ignored "context": not used when group_by is "count"."#
                .to_owned()
        ]
    );
}

#[test]
fn unknown_arguments_without_a_near_name_share_one_note() {
    let (_dir, backend) = friction_backend();
    let (_value, notes) = served(
        &backend,
        r#"find_references(name="sample_target", zzzzzz=1, yyyyyy=2)"#,
    );
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(
        notes[0].starts_with(
            r#"call 1 find_references: Ignored "yyyyyy", "zzzzzz": not arguments; valid arguments: "#
        ),
        "{notes:?}"
    );
}

#[test]
fn glob_and_exclude_glob_narrow_search_text() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    std::fs::write(dir.path().join("src/alpha.rs"), "pub fn glob_probe() {}\n").unwrap();
    std::fs::write(dir.path().join("src/beta.rs"), "pub fn glob_probe_b() {}\n").unwrap();
    let backend =
        symforge::codemode::LocalCodeBackend::open_read_only(dir.path()).expect("open backend");
    let paths = |snippet: &str| -> Vec<String> {
        let (value, notes) = served(&backend, snippet);
        assert!(notes.is_empty(), "{snippet}: {notes:?}");
        let mut paths: Vec<String> = value
            .as_array()
            .expect("rows")
            .iter()
            .map(|row| row["path"].as_str().expect("path").to_owned())
            .collect();
        paths.dedup();
        paths
    };
    assert_eq!(
        paths(r#"search_text(query="glob_probe")"#),
        vec!["src/alpha.rs", "src/beta.rs"]
    );
    assert_eq!(
        paths(r#"search_text(query="glob_probe", glob="src/a*.rs")"#),
        vec!["src/alpha.rs"]
    );
    assert_eq!(
        paths(r#"search_text(query="glob_probe", exclude_glob="src/a*.rs")"#),
        vec!["src/beta.rs"]
    );
}

#[test]
fn inspect_match_past_the_end_is_clamped_to_the_last_line() {
    let (_dir, backend) = friction_backend();
    let (value, notes) = served(&backend, r#"inspect_match(path="src/lib.rs", line=900)"#);
    assert_eq!(value["line"], 5, "{value}");
    assert_eq!(
        notes,
        vec![
            r#"call 1 inspect_match: "line" = 900 is past the end of src/lib.rs (5 lines); 5 was used."#
                .to_owned()
        ]
    );
}

#[test]
fn unknown_enum_value_uses_the_default_and_never_echoes_it() {
    let (_dir, backend) = friction_backend();
    let (default_map, _) = served(&backend, "repo_map()");
    let (value, notes) = served(&backend, r#"repo_map(detail="secret-ish")"#);
    assert_eq!(value, default_map);
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(
        notes[0].starts_with(
            r#"call 1 repo_map: Ignored "detail": not one of "compact", "full", "tree""#
        ) && !notes[0].contains("secret-ish"),
        "{notes:?}"
    );
}

#[test]
fn path_beside_targets_is_ignored_with_one_note() {
    let (_dir, backend) = friction_backend();
    let (value, notes) = served(
        &backend,
        r#"get_symbol(path="src/lib.rs", name="caller_one", targets=[{"path": "src/lib.rs", "name": "sample_target"}])"#,
    );
    let rows = value.as_array().expect("rows");
    assert_eq!(rows.len(), 1, "{value}");
    assert_eq!(rows[0]["name"], "sample_target");
    assert_eq!(
        notes,
        vec![
            r#"call 1 get_symbol: Ignored "path", "name": not used when "targets" is given."#
                .to_owned()
        ]
    );
}

#[test]
fn depth_with_detail_full_is_ignored_with_a_note() {
    let (_dir, backend) = friction_backend();
    let (full, _) = served(&backend, r#"repo_map(detail="full")"#);
    let (value, notes) = served(&backend, r#"repo_map(detail="full", depth=3)"#);
    assert_eq!(value, full);
    assert_eq!(
        notes,
        vec![r#"call 1 repo_map: Ignored "depth": not used when detail is "full"."#.to_owned()]
    );
}

#[test]
fn file_context_unknown_section_is_dropped() {
    let (_dir, backend) = friction_backend();
    let (value, notes) = served(
        &backend,
        r#"file_context(path="src/lib.rs", sections=["git", "outline"])"#,
    );
    assert_eq!(value["selected_sections"], json!(["outline"]), "{value}");
    assert!(
        value["rendered"]
            .as_str()
            .is_some_and(|text| text.contains("sample_target")),
        "{value}"
    );
    assert_eq!(
        notes,
        vec![
            r#"call 1 file_context: Ignored "sections.0": not one of "outline", "imports", "consumers"; it was dropped."#
                .to_owned()
        ]
    );
    let (_value, notes) = served(
        &backend,
        r#"file_context(path="src/lib.rs", sections=["bogus", "git", "outline"])"#,
    );
    assert_eq!(
        notes,
        vec![
            r#"call 1 file_context: Ignored "sections.0", "sections.1": not one of "outline", "imports", "consumers"; they were dropped."#
                .to_owned()
        ]
    );
}

#[test]
fn implementations_mode_ignores_context_with_a_note() {
    let (_dir, backend) = friction_backend();
    let (plain, _) = served(
        &backend,
        r#"find_references(name="Shape", mode="implementations")"#,
    );
    let (value, notes) = served(
        &backend,
        r#"find_references(name="Shape", mode="implementations", context=2)"#,
    );
    assert_eq!(value, plain);
    assert_eq!(
        notes,
        vec![
            r#"call 1 find_references: Ignored "context": not used when mode is "implementations"."#
                .to_owned()
        ]
    );
}

#[test]
fn targets_over_the_cap_serve_the_first_ones() {
    let (_dir, backend) = friction_backend();
    let (value, notes) = served(
        &backend,
        r#"len(get_symbol(targets=[{"path": "src/lib.rs", "name": "sample_target"}] * 10001))"#,
    );
    assert_eq!(value, json!(10_000));
    assert_eq!(
        notes,
        vec![
            r#"call 1 get_symbol: "targets" has 10001 entries, above its maximum of 10000; the first 10000 were served."#
                .to_owned()
        ]
    );
}

#[test]
fn empty_targets_list_is_treated_as_absent() {
    let (_dir, backend) = friction_backend();
    let (value, notes) = served(
        &backend,
        r#"get_symbol(path="src/lib.rs", name="sample_target", targets=[])"#,
    );
    assert_eq!(value[0]["name"], "sample_target", "{value}");
    assert!(notes.is_empty(), "{notes:?}");
}

#[test]
fn target_without_name_or_start_byte_is_a_refusal_row() {
    let (_dir, backend) = friction_backend();
    let (value, notes) = served(
        &backend,
        r#"get_symbol(targets=[{"path": "src/lib.rs"}, {"path": "src/lib.rs", "name": "sample_target"}])"#,
    );
    assert_eq!(value[0]["refusal"], "invalid_request", "{value}");
    assert_eq!(value[1]["name"], "sample_target", "{value}");
    assert_eq!(
        notes,
        vec![
            r#"call 1 get_symbol: "targets.0" needs "name" or "start_byte"; returned a refusal row."#
                .to_owned()
        ]
    );
}

#[test]
fn blank_required_name_is_a_value_not_an_abort() {
    let (_dir, backend) = friction_backend();
    let out = CodeModeRunner::default().execute(r#"find_references(name=" ")"#, &backend);
    assert_eq!(out.status, ExecuteStatus::Ok, "{out:?}");
    assert_eq!(out.value, Some(json!([])));
    assert_eq!(out.notes.len(), 1, "{:?}", out.notes);
    assert!(
        out.notes[0].starts_with("call 1 find_references: invalid_request: ")
            && out.notes[0].contains("\"name\""),
        "{:?}",
        out.notes
    );
}

#[test]
fn secret_in_reference_query_is_a_value_and_one_safe_note() {
    let (_dir, backend) = friction_backend();
    let canary = "synthetic-canary-data";
    let query = format!(
        "-----BEGIN {kind} KEY-----\n{canary}\n-----END {kind} KEY-----",
        kind = "PRIVATE"
    );
    let script = format!(
        "[find_references(path=\"src/lib.rs\", name={}), 42]",
        json!(query)
    );
    let out = CodeModeRunner::default().execute(&script, &backend);
    assert_eq!(out.status, ExecuteStatus::Ok);
    assert_eq!(out.failed_calls, 1);
    assert_eq!(
        out.notes,
        vec![
            "call 1 find_references: policy_withheld: sensitive query rejected by repository safety policy"
        ]
    );
    assert!(!serde_json::to_string(&out).unwrap().contains(canary));
    assert_eq!(out.value, Some(json!([[], 42])));
}

#[test]
fn search_text_matches_secret_values_and_keeps_pattern_failures_safe() {
    let canary = "synthetic-canary-data";
    let query = format!(
        "-----BEGIN {kind} KEY----- {canary} -----END {kind} KEY-----",
        kind = "PRIVATE"
    );
    let source = format!("# {query}\ndef callback():\n    return 42\n");
    let (_dir, backend) = repo_backend(&[("src/key.py", &source)]);
    let script = format!(
        "[search_text(query={}), search_text(query={}, regex=True), search_text(query='callback', glob={}), 42]",
        json!(query),
        json!(format!("{query}[")),
        json!(format!("!{query}["))
    );
    let out = CodeModeRunner::default().execute(&script, &backend);
    assert_eq!(out.status, ExecuteStatus::Ok);
    assert_eq!(out.failed_calls, 2);
    assert!(!serde_json::to_string(&out).unwrap().contains(canary));
    assert_eq!(
        out.notes,
        [
            "call 2 search_text: invalid_request: Search pattern is invalid; pattern details were omitted.",
            "call 3 search_text: Treated the negated glob as an exclude_glob.",
            "call 3 search_text: invalid_request: Invalid glob for `exclude_glob`; pattern details were omitted."
        ]
    );
    let value = out.value.expect("search results");
    assert_eq!(value[0][0]["path"], "src/key.py");
    assert!(value[0][0]["preview"].as_str().unwrap().contains('*'));
    assert_eq!(value[1], json!([]));
    assert_eq!(value[2], json!([]));
    assert_eq!(value[3], 42);
}

fn repo_backend(
    files: &[(&str, &str)],
) -> (tempfile::TempDir, symforge::codemode::LocalCodeBackend) {
    let dir = tempfile::tempdir().expect("tempdir");
    for (path, text) in files {
        let full = dir.path().join(path);
        std::fs::create_dir_all(full.parent().expect("parent")).unwrap();
        std::fs::write(full, text).unwrap();
    }
    let backend =
        symforge::codemode::LocalCodeBackend::open_read_only(dir.path()).expect("open backend");
    (dir, backend)
}

fn row_places(value: &Value) -> Vec<(String, u64)> {
    value
        .as_array()
        .expect("rows")
        .iter()
        .map(|row| {
            (
                row["path"].as_str().expect("path").to_owned(),
                row["start_line"].as_u64().expect("start_line"),
            )
        })
        .collect()
}

const TWO_MAKES: &str = "pub struct A;\nimpl A {\n    pub fn make() {}\n}\npub struct B;\nimpl B {\n    pub fn make() {}\n}\n";

#[test]
fn get_symbol_ambiguous_returns_ranked_rows() {
    let (_dir, backend) = repo_backend(&[
        ("src/a.rs", "pub fn new() {}\n"),
        ("src/b/c.rs", "pub fn new() {}\n"),
        ("src/x/y/z.rs", "pub fn new() {}\n"),
        ("tests/t.rs", "pub fn new() {}\n"),
        ("tests/deep/u.rs", "pub fn new() {}\n"),
        ("vendor/v.rs", "pub fn new() {}\n"),
        ("vendor/w.rs", "pub fn new() {}\n"),
    ]);
    let (value, notes) = served(&backend, r#"get_symbol(name="new")"#);
    let paths: Vec<String> = row_places(&value)
        .into_iter()
        .map(|(path, _)| path)
        .collect();
    assert_eq!(
        paths,
        vec![
            "src/a.rs",
            "src/b/c.rs",
            "src/x/y/z.rs",
            "tests/t.rs",
            "tests/deep/u.rs"
        ],
        "{value}"
    );
    assert!(
        value
            .as_array()
            .expect("rows")
            .iter()
            .all(|row| row["refusal"].is_null() && row["source"].is_string()),
        "{value}"
    );
    assert_eq!(
        notes,
        vec![
            r#"call 1 get_symbol: "new" has 7 definitions; showing 5 (source first, then tests, then vendor). Pass path= to choose."#
                .to_owned()
        ]
    );
}

#[test]
fn get_symbol_same_name_twice_in_one_file_returns_both_rows() {
    let (_dir, backend) = repo_backend(&[("src/lib.rs", TWO_MAKES)]);
    for snippet in [
        r#"get_symbol(name="make")"#,
        r#"get_symbol(path="src/lib.rs", name="make")"#,
    ] {
        let (value, notes) = served(&backend, snippet);
        assert_eq!(
            row_places(&value),
            vec![("src/lib.rs".to_owned(), 3), ("src/lib.rs".to_owned(), 7)],
            "{snippet}: {value}"
        );
        assert_eq!(
            notes,
            vec![
                r#"call 1 get_symbol: "make" has 2 definitions in src/lib.rs. Pass symbol_line= to choose."#
                    .to_owned()
            ],
            "{snippet}"
        );
    }
}

#[test]
fn symbol_context_ambiguous_answers_the_top_definition_and_names_the_others() {
    let (_dir, backend) = repo_backend(&[
        ("src/b.rs", "pub fn shared() {}\n"),
        ("src/a.rs", "pub fn shared() {}\n"),
        ("src/c/d.rs", "pub fn shared() {}\n"),
        ("tests/t.rs", "pub fn shared() {}\n"),
        ("vendor/v.rs", "pub fn shared() {}\n"),
    ]);
    let (value, notes) = served(&backend, r#"symbol_context(name="shared")"#);
    assert_eq!(value["path"], "src/a.rs", "{value}");
    assert_eq!(
        notes,
        vec![
            r#"call 1 symbol_context: "shared" is defined in 5 files; answered for src/a.rs:1. Others: src/b.rs, src/c/d.rs, tests/t.rs, +1 more. Pass path= to choose."#
                .to_owned()
        ]
    );

    let (_dir, backend) = repo_backend(&[("src/lib.rs", TWO_MAKES)]);
    let (value, notes) = served(
        &backend,
        r#"symbol_context(name="make", path="src/lib.rs")"#,
    );
    assert_eq!(value["path"], "src/lib.rs", "{value}");
    assert!(
        value["body"]
            .as_str()
            .is_some_and(|body| body.contains("make")),
        "{value}"
    );
    assert_eq!(
        notes,
        vec![
            r#"call 1 symbol_context: "make" is defined 2 times in src/lib.rs; answered for src/lib.rs:3. Others: src/lib.rs:7. Pass symbol_line= to choose."#
                .to_owned()
        ]
    );
}

#[test]
fn symbol_context_not_found_lists_near_symbols() {
    let (_dir, backend) = repo_backend(&[("src/a.rs", "pub struct Foo;\n")]);
    let out = CodeModeRunner::default().execute(r#"symbol_context(name="Fooo")"#, &backend);
    assert_eq!(out.status, ExecuteStatus::Ok, "{out:?}");
    let value = out.value.expect("value");
    assert_eq!(value["error"], "not_found", "{value}");
    let message = value["message"].as_str().expect("message");
    assert!(message.contains("Near: Foo (src/a.rs:1)"), "{message}");
    assert_eq!(
        out.notes,
        vec![format!("call 1 symbol_context: not_found: {message}")]
    );
}

#[test]
fn symbol_context_without_path_applies_line_and_kind_before_choosing_a_file() {
    let (_dir, backend) = repo_backend(&[
        ("src/a.rs", "pub fn new() {}\n"),
        ("src/b/c.rs", "pub struct S;\n\npub fn new() {}\n"),
    ]);
    let (value, notes) = served(&backend, r#"symbol_context(name="new", symbol_line=3)"#);
    assert_eq!(value["path"], "src/b/c.rs", "{value}");
    assert!(notes.is_empty(), "{notes:?}");

    let (_dir, backend) = repo_backend(&[
        ("src/a.rs", "pub fn shared() {}\n"),
        ("src/b.rs", "pub struct shared;\n"),
        ("src/c.rs", "pub struct shared;\n"),
    ]);
    let (value, notes) = served(
        &backend,
        r#"symbol_context(name="shared", symbol_kind="struct")"#,
    );
    assert_eq!(value["path"], "src/b.rs", "{value}");
    assert_eq!(
        notes,
        vec![
            r#"call 1 symbol_context: "shared" is defined in 2 files; answered for src/b.rs:1. Others: src/c.rs. Pass path= to choose."#
                .to_owned()
        ]
    );
}

#[test]
fn get_symbol_serves_every_definition_that_shares_a_start_line() {
    let (_dir, backend) = repo_backend(&[(
        "src/lib.rs",
        "pub struct A; impl A { pub fn make() {} } pub struct B; impl B { pub fn make() {} }\n",
    )]);
    for snippet in [
        r#"get_symbol(name="make")"#,
        r#"get_symbol(path="src/lib.rs", name="make")"#,
    ] {
        let (value, notes) = served(&backend, snippet);
        assert_eq!(
            row_places(&value),
            vec![("src/lib.rs".to_owned(), 1), ("src/lib.rs".to_owned(), 1)],
            "{snippet}: {value}"
        );
        assert_eq!(
            notes,
            vec![r#"call 1 get_symbol: "make" has 2 definitions in src/lib.rs."#.to_owned()],
            "{snippet}"
        );
    }
}

#[test]
fn symbol_context_answers_the_first_of_definitions_that_share_a_start_line() {
    let (_dir, backend) = repo_backend(&[(
        "src/lib.rs",
        "pub struct A; impl A { pub fn make() {} } pub struct B; impl B { pub fn make() {} }\n",
    )]);
    for snippet in [
        r#"symbol_context(name="make")"#,
        r#"symbol_context(name="make", path="src/lib.rs")"#,
    ] {
        let (value, notes) = served(&backend, snippet);
        assert_eq!(value["path"], "src/lib.rs", "{snippet}: {value}");
        assert!(
            value["body"]
                .as_str()
                .is_some_and(|body| body.contains("make")),
            "{snippet}: {value}"
        );
        assert_eq!(
            notes,
            vec![
                r#"call 1 symbol_context: "make" is defined 2 times on src/lib.rs:1; answered for the first."#
                    .to_owned()
            ],
            "{snippet}"
        );
    }
}

#[test]
fn symbol_context_in_several_files_also_counts_the_chosen_file() {
    let (_dir, backend) = repo_backend(&[
        ("src/a.rs", TWO_MAKES),
        ("src/b/c.rs", "pub fn make() {}\n"),
    ]);
    let (value, notes) = served(&backend, r#"symbol_context(name="make")"#);
    assert_eq!(value["path"], "src/a.rs", "{value}");
    assert_eq!(
        notes,
        vec![
            r#"call 1 symbol_context: "make" is defined in 2 files, 2 times in src/a.rs; answered for src/a.rs:3. Others: src/b/c.rs. Pass path= to choose."#
                .to_owned()
        ]
    );
}

#[test]
fn get_symbol_ranks_definitions_and_masks_secret_values() {
    let canary = format!("{}{:08X}!", "synthetic-canary-".repeat(4), 10_374_321);
    let secret_bearing = format!("def callback():\n    password = \"{canary}\"\n    return 42\n");
    let (_dir, backend) = repo_backend(&[
        ("a.py", secret_bearing.as_str()),
        ("p/b.py", "def callback():\n    return 1\n"),
        ("p/c.py", "def callback():\n    return 1\n"),
        ("p/d.py", "def callback():\n    return 1\n"),
        ("p/e.py", "def callback():\n    return 1\n"),
        ("p/f.py", "def callback():\n    return 1\n"),
    ]);
    let out = CodeModeRunner::default().execute(r#"get_symbol(name="callback")"#, &backend);
    assert_eq!(out.status, ExecuteStatus::Ok);
    assert_eq!(out.failed_calls, 0);
    let value = out.value.expect("value");
    assert!(
        !value.to_string().contains(&canary),
        "get_symbol exposed a synthetic secret"
    );
    let paths: Vec<String> = row_places(&value)
        .into_iter()
        .map(|(path, _)| path)
        .collect();
    assert_eq!(paths, vec!["a.py", "p/b.py", "p/c.py", "p/d.py", "p/e.py"]);
    let source = value[0]["source"].as_str().expect("highest-ranked source");
    assert!(source.contains(&format!("password = \"{}\"", "*".repeat(canary.len()))));
    assert!(source.contains("return 42"));
}

#[test]
fn a_text_search_serves_documentation_and_templates_by_default() {
    let (_dir, backend) = repo_backend(&[
        ("src/lib.rs", "pub fn sample() {}\n"),
        ("CLAUDE.md", "# Rules\n\n## Documentation hygiene\n"),
        ("templates/shape.rs.in", "fn template_marker() {}\n"),
    ]);
    let out = CodeModeRunner::default().execute(
        r#"[
    [row["path"] for row in search_text(query="Documentation hygiene")],
    [row["path"] for row in search_text(query="Documentation hygiene", path_prefix="CLAUDE.md")],
    [row["path"] for row in search_text(query="template_marker")],
    [row["path"] for row in search_text(query="sample")],
]"#,
        &backend,
    );
    assert_eq!(out.status, ExecuteStatus::Ok, "{out:?}");
    assert_eq!(
        out.value,
        Some(json!([
            ["CLAUDE.md"],
            ["CLAUDE.md"],
            ["templates/shape.rs.in"],
            ["src/lib.rs"]
        ])),
        "{out:?}"
    );
    assert!(out.notes.is_empty(), "{out:?}");
    let (value, notes) = served(
        &backend,
        r#"[row["path"] for row in search_text(query="Documentation hygiene", include_tests=False)]"#,
    );
    assert_eq!(value, json!(["CLAUDE.md"]));
    assert!(notes.is_empty(), "{notes:?}");
}

#[test]
fn a_search_with_rows_names_the_matching_files_it_left_out() {
    let (_dir, backend) = repo_backend(&[
        ("docs/a.md", "needle_word\n"),
        ("docs/b.generated.md", "needle_word\n"),
        ("docs/c.generated.md", "other\n"),
        ("vendor/x.rs", "fn needle_word() {}\n"),
    ]);
    for query in [
        r#"query="needle_word""#,
        r#"query="needle_w.rd", regex=True"#,
        r#"query="needle_word", group_by="count""#,
    ] {
        let (value, notes) = served(
            &backend,
            &format!(r#"[row["path"] for row in search_text({query})]"#),
        );
        assert_eq!(value, json!(["docs/a.md"]), "{query}");
        assert_eq!(
            notes,
            vec![
                "call 1 search_text: 2 matching file(s) left out: docs/b.generated.md, \
                 vendor/x.rs. To include: include_generated=True, include_vendor=True."
            ],
            "{query}"
        );
    }
    let (_, notes) = served(
        &backend,
        r#"search_text(query="needle_word", include_generated=False, include_vendor=True)"#,
    );
    assert!(notes.is_empty(), "the caller chose this: {notes:?}");
}

#[test]
fn a_literal_search_serves_tests_by_default_and_widens_to_vendor_on_miss() {
    let (_dir, backend) = repo_backend(&[
        ("src/lib.rs", "pub fn sample() {}\n"),
        ("tests/x.rs", "fn only_in_tests_marker() {}\n"),
        ("vendor/x.rs", "fn only_in_vendor_marker() {}\n"),
    ]);
    let (value, notes) = served(
        &backend,
        r#"[row["path"] for row in search_text(query="only_in_tests_marker")]"#,
    );
    assert_eq!(value, json!(["tests/x.rs"]));
    assert!(notes.is_empty(), "{notes:?}");
    let (value, notes) = served(
        &backend,
        r#"search_text(query="only_in_tests_marker", include_tests=False)"#,
    );
    assert_eq!(value, json!([]));
    assert!(notes.is_empty(), "{notes:?}");
    let (value, notes) = served(
        &backend,
        r#"[row["path"] for row in search_text(query="only_in_vendor_marker")]"#,
    );
    assert_eq!(value, json!(["vendor/x.rs"]));
    assert_eq!(
        notes,
        vec!["call 1 search_text: Rows matched after including generated or vendored files."]
    );
    let (value, notes) = served(
        &backend,
        r#"search_text(query="only_in_vendor_marker", include_vendor=False)"#,
    );
    assert_eq!(value, json!([]));
    assert!(notes.is_empty(), "{notes:?}");
    let (value, notes) = served(&backend, r#"search_text(query="no_such_marker_anywhere")"#);
    assert_eq!(value, json!([]));
    assert!(notes.is_empty(), "{notes:?}");
}

#[test]
fn a_documentation_match_still_counts_withheld_code_files() {
    let oversized = " ".repeat(4 * 1024 * 1024 + 1);
    let (_dir, backend) = repo_backend(&[
        ("a.py", oversized.as_str()),
        ("src/lib.rs", "pub fn sample() {}\n"),
        ("CLAUDE.md", "# Rules\n\n## Documentation hygiene\n"),
    ]);
    let out = CodeModeRunner::default().execute(
        r#"[row["path"] for row in search_text(query="Documentation hygiene")]"#,
        &backend,
    );
    assert_eq!(out.status, ExecuteStatus::Ok, "{out:?}");
    assert_eq!(out.value, Some(json!(["CLAUDE.md"])), "{out:?}");
    let notices = serde_json::to_value(&out.notices).unwrap();
    assert_eq!(notices[0]["withheld_files"], 1, "{notices}");
    assert_eq!(
        notices[0]["withheld_listed"][0]["path"], "a.py",
        "{notices}"
    );
    assert_eq!(
        notices[0]["withheld_listed"][0]["reason"], "oversized",
        "{notices}"
    );
}

#[test]
fn a_text_match_under_tests_still_counts_withheld_code_files() {
    let oversized = " ".repeat(4 * 1024 * 1024 + 1);
    let (_dir, backend) = repo_backend(&[
        ("a.py", oversized.as_str()),
        ("src/lib.rs", "pub fn sample() {}\n"),
        (
            "tests/fixtures/t/path_absent.rs.in",
            "use x;\n\nfn forbidden_path_marker() {}\n",
        ),
    ]);
    let out = CodeModeRunner::default().execute(
        r#"[row["path"] for row in search_text(query="forbidden_path_marker")]"#,
        &backend,
    );
    assert_eq!(out.status, ExecuteStatus::Ok, "{out:?}");
    assert_eq!(
        out.value,
        Some(json!(["tests/fixtures/t/path_absent.rs.in"])),
        "{out:?}"
    );
    let notices = serde_json::to_value(&out.notices).unwrap();
    assert_eq!(notices[0]["withheld_files"], 1, "{notices}");
    assert_eq!(
        notices[0]["withheld_listed"][0]["path"], "a.py",
        "{notices}"
    );
    assert_eq!(
        notices[0]["withheld_listed"][0]["reason"], "oversized",
        "{notices}"
    );
}

#[test]
fn text_search_returns_and_counts_documentation_and_code_matches_together() {
    let (_dir, backend) = repo_backend(&[
        (
            "src/lib.rs",
            "pub const RULE: &str = \"Documentation hygiene\";\n",
        ),
        ("CLAUDE.md", "# Rules\n\n## Documentation hygiene\n"),
    ]);
    let (value, notes) = served(
        &backend,
        r#"[row["path"] for row in search_text(query="Documentation hygiene")]"#,
    );
    assert_eq!(value, json!(["CLAUDE.md", "src/lib.rs"]));
    assert!(notes.is_empty(), "{notes:?}");
    let (value, notes) = served(
        &backend,
        r#"search_text(query="Documentation hygiene", group_by="count")"#,
    );
    assert_eq!(
        value,
        json!([{"path": "CLAUDE.md", "count": 1}, {"path": "src/lib.rs", "count": 1}])
    );
    assert!(notes.is_empty(), "{notes:?}");
    let (_value, notes) = served(&backend, r#"search_text(query="pub const")"#);
    assert!(notes.is_empty(), "{notes:?}");
}

#[test]
fn a_text_file_under_tests_is_served_never_a_silent_empty() {
    let (_dir, backend) = repo_backend(&[
        ("src/lib.rs", "pub fn sample() {}\n"),
        (
            "tests/fixtures/t/path_absent.rs.in",
            "use x;\n\nfn forbidden_path_marker() {}\n",
        ),
    ]);
    let (value, notes) = served(
        &backend,
        r#"[[row["path"], row["line"]] for row in search_text(query="forbidden_path_marker")]"#,
    );
    assert_eq!(
        value,
        json!([["tests/fixtures/t/path_absent.rs.in", 3]]),
        "{notes:?}"
    );
    assert!(notes.is_empty(), "{notes:?}");
    let (value, notes) = served(
        &backend,
        r#"[[row["path"] for row in search_text(query="forbidden_path_marker", path_prefix="tests/fixtures/t/")], [row["path"] for row in search_text(query="forbidden_path_marker", glob="tests/**/*.rs.in")]]"#,
    );
    assert_eq!(
        value,
        json!([
            ["tests/fixtures/t/path_absent.rs.in"],
            ["tests/fixtures/t/path_absent.rs.in"]
        ]),
        "{notes:?}"
    );
    assert!(notes.is_empty(), "{notes:?}");
}

#[test]
fn text_search_returns_dual_target_and_scoped_text_files_without_duplicate_notes() {
    let (_dir, backend) = repo_backend(&[
        ("src/lib.rs", "pub fn sample() {}\n"),
        (
            "Cargo.toml",
            "[package]\nname = \"demo\"\nedition = \"2021\"\n",
        ),
        ("docs/a.rs", "pub const RULE: &str = \"hygiene rule\";\n"),
        ("docs/b.md", "# hygiene rule\n"),
    ]);
    let (value, notes) = served(
        &backend,
        r#"[[row["path"] for row in search_text(query="edition = ", glob="Cargo.toml")], [row["path"] for row in search_text(query="edition = ", path_prefix="Cargo.toml")], [row["path"] for row in search_text(query="edition = ")]]"#,
    );
    assert_eq!(
        value,
        json!([["Cargo.toml"], ["Cargo.toml"], ["Cargo.toml"]]),
        "{notes:?}"
    );
    assert!(notes.is_empty(), "{notes:?}");
    let (value, notes) = served(
        &backend,
        r#"[row["path"] for row in search_text(query="hygiene rule", path_prefix="docs/")]"#,
    );
    assert_eq!(value, json!(["docs/a.rs", "docs/b.md"]));
    assert!(notes.is_empty(), "{notes:?}");
}

#[test]
fn identical_notices_of_repeated_calls_fold_into_one_with_a_count() {
    let canary = format!("{}{:08X}!", "synthetic-canary-".repeat(4), 10_374_321);
    let secret_bearing = format!("password = \"{canary}\"\ntarget = 1\n");
    let (_dir, backend) = repo_backend(&[
        ("a.py", secret_bearing.as_str()),
        ("p/b.py", "def target():\n    return 1\n"),
    ]);
    let out = CodeModeRunner::default().execute(
        r#"
capped = [len(search_text(query="target", limit=1)) for _ in range(5)]
paths = sorted([row["path"] for row in search_text(query="target")])
[capped, paths]
"#,
        &backend,
    );
    assert_eq!(out.status, ExecuteStatus::Ok);
    assert_eq!(
        out.value,
        Some(json!([[1, 1, 1, 1, 1], ["a.py", "p/b.py"]]))
    );
    let notices = serde_json::to_value(&out.notices).unwrap();
    assert_eq!(out.notices.len(), 1);
    assert_eq!(notices[0]["call"], 1);
    assert_eq!(notices[0]["more_calls"], 4);
    assert_eq!(notices[0]["omitted_rows"], 1);
    assert_eq!(notices[0]["omitted_rows_each"], true);
    assert_eq!(notices[0]["withheld_files"], 0);
}

#[test]
fn not_found_near_matches_skip_a_sensitive_name() {
    let canary = ["runtime", "-", "canary", "-", "segment"].concat();
    let (_dir, backend) = repo_backend(&[("docs/a.md", &format!("# token {canary}\n\ntext\n"))]);
    let (_value, notes) = served(&backend, &format!(r#"get_symbol(name="token {canary}x")"#));
    assert!(
        notes.iter().any(|note| note.contains("Near: ")),
        "{notes:?}"
    );
    let (_value, notes) = served(&backend, &format!(r#"get_symbol(name="token={canary}")"#));
    assert!(notes.is_empty(), "{notes:?}");
}

#[test]
fn not_found_under_a_filter_names_the_filter() {
    let (_dir, backend) = repo_backend(&[("src/a.rs", "pub struct Foo;\n")]);
    for (snippet, expected) in [
        (
            r#"get_symbol(name="Foo", kind="enum")"#,
            r#"call 1 get_symbol: "Foo" (kind=enum) not found. Near: Foo (src/a.rs:1)"#,
        ),
        (
            r#"get_symbol(name="Foo", symbol_line=9)"#,
            r#"call 1 get_symbol: "Foo" (symbol_line=9) not found. Near: Foo (src/a.rs:1)"#,
        ),
    ] {
        let (_value, notes) = served(&backend, snippet);
        assert_eq!(notes, vec![expected.to_owned()], "{snippet}");
    }
    let out = CodeModeRunner::default().execute(
        r#"symbol_context(name="Foo", symbol_kind="enum")"#,
        &backend,
    );
    let value = out.value.expect("value");
    assert_eq!(value["error"], "not_found", "{value}");
    assert!(
        value["message"]
            .as_str()
            .is_some_and(|m| m.starts_with("Symbol 'Foo' (kind=enum) not found in index")),
        "{value}"
    );
}

#[test]
fn near_symbols_fall_back_to_edit_distance_when_the_search_finds_nothing() {
    let (_dir, backend) = friction_backend();
    for name in ["sample", "smaple_target"] {
        let out = CodeModeRunner::default()
            .execute(&format!(r#"symbol_context(name="{name}")"#), &backend);
        let value = out.value.expect("value");
        assert!(
            value["message"]
                .as_str()
                .is_some_and(|m| m.contains("Near: sample_target (src/lib.rs:1)")),
            "{name}: {value}"
        );
    }
    let out = CodeModeRunner::default().execute(r#"get_symbol(name="smaple_target")"#, &backend);
    assert_eq!(out.value.expect("value")[0]["refusal"], "not_found");
    assert_eq!(
        out.notes,
        vec![
            r#"call 1 get_symbol: "smaple_target" not found. Near: sample_target (src/lib.rs:1)"#
                .to_owned()
        ]
    );
}

#[test]
fn file_content_missing_path_is_not_found_with_near_paths() {
    let (_dir, backend) = friction_backend();
    let out = CodeModeRunner::default().execute(r#"file_content(path="src/lib.r")"#, &backend);
    assert_eq!(out.status, ExecuteStatus::Ok, "{out:?}");
    let value = out.value.expect("value");
    assert_eq!(value["error"], "not_found", "{value}");
    let message = value["message"].as_str().expect("message");
    assert!(
        message.contains("src/lib.rs") && !message.contains("invalid_path"),
        "{message}"
    );
}

#[test]
fn inspect_match_and_file_context_missing_file_give_not_found_values_with_near_paths() {
    let (_dir, backend) = friction_backend();
    for snippet in [
        r#"inspect_match(path="src/lib.r", line=1)"#,
        r#"file_context(path="src/lib.r")"#,
    ] {
        let out = CodeModeRunner::default().execute(snippet, &backend);
        assert_eq!(out.status, ExecuteStatus::Ok, "{out:?}");
        let value = out.value.expect("value");
        assert_eq!(value["error"], "not_found", "{snippet}: {value}");
        assert!(
            value["message"]
                .as_str()
                .is_some_and(|m| m.contains("Did you mean: src/lib.rs")),
            "{snippet}: {value}"
        );
    }
}

#[test]
fn find_dependents_missing_path_returns_empty_list_and_a_near_note() {
    let (_dir, backend) = friction_backend();
    let out = CodeModeRunner::default().execute(r#"find_dependents(path="src/lib.r")"#, &backend);
    assert_eq!(out.status, ExecuteStatus::Ok, "{out:?}");
    assert_eq!(out.value, Some(json!([])));
    assert_eq!(out.notes.len(), 1, "{:?}", out.notes);
    assert!(
        out.notes[0].starts_with("call 1 find_dependents: not_found: ")
            && out.notes[0].contains("Did you mean: src/lib.rs"),
        "{:?}",
        out.notes
    );
}

#[test]
fn no_message_prints_the_kind_twice() {
    let (_dir, backend) = friction_backend();
    for snippet in [
        r#"find_references(name=" ")"#,
        r#"symbol_context(name=" ")"#,
        r#"get_symbol(targets="src/lib.rs")"#,
        r#"search_text(query="sample_target", terms="x")"#,
    ] {
        let out = CodeModeRunner::default().execute(snippet, &backend);
        assert_eq!(out.status, ExecuteStatus::Ok, "{snippet}: {out:?}");
        let rendered = format!("{:?} {:?}", out.value, out.notes);
        assert!(
            !rendered.contains("invalid_request: invalid_request"),
            "{snippet}: {rendered}"
        );
        if let Some(message) = out.value.as_ref().and_then(|v| v["message"].as_str()) {
            assert!(
                !message.starts_with("invalid_request:"),
                "{snippet}: {message}"
            );
        }
    }
    let error = CodeBackendError::invalid_args("invalid_request: get_symbol requires a name.");
    assert_eq!(error.message, "get_symbol requires a name.");
    assert_eq!(
        error.to_string(),
        "invalid_request: get_symbol requires a name."
    );
}

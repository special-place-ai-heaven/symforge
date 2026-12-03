# CI fix ledger for PR #985

The diagnostic run tested `8196a8f3` with `ci-full` applied before the push. It completed with five distinct failing tests across ten test and job pairs. Four test jobs failed, and `ci-result` reported their failure. The 12 other active jobs passed. The scheduled or opt-in serial suite and performance smoke skipped as designed. [Diagnostic run](https://github.com/special-place-ai-heaven/symforge/actions/runs/47075225585)

The test and runner errors below come from each failed job's Actions logs. Repeated attempts for the same test and job share one row. The Windows shard 3 summary counted the update grandchild-pipe test as one leaky pass.

## Code Mode search scope

Literal and regex search include tests by default. An explicit `include_tests=False` excludes them, and structural search keeps its code scope. Rows and omitted-row counts describe observed hits. The catalog paths in these assertions are oversized files that could not be scanned. A successfully scanned file remains searchable with its secret values masked and does not count as withheld.

Updated the four assertions that pinned the superseded default exclusion. The empty and count case now checks both default scope and explicit exclusion. The row, cap, scalar, empty-list and CLI JSON assertions still check the same output contracts. All four original assertions failed locally on Windows and passed after the update. Fix `af7ca6d0`.

| Job | Test | Location | Observed failure |
| --- | --- | --- | --- |
| test | `empty_and_count_searches_report_scoped_catalog_withholding_without_rows` | `tests/codemode_search_completeness.rs:145` | Empty and count notices each observed two oversized paths. The old expectation was one. |
| windows-native (3/3) | `empty_and_count_searches_report_scoped_catalog_withholding_without_rows` | `tests/codemode_search_completeness.rs:145` | Empty and count notices each observed two oversized paths. The old expectation was one. |
| test | `line_and_structural_caps_include_rows_in_files_after_the_limit` | `tests/codemode_search_completeness.rs:167` | Literal and structural notices observed two and one oversized paths respectively. The old expectation was one for both. |
| windows-native (1/3) | `line_and_structural_caps_include_rows_in_files_after_the_limit` | `tests/codemode_search_completeness.rs:167` | Literal and structural notices observed two and one oversized paths respectively. The old expectation was one for both. |
| test | `scalar_and_bare_empty_list_both_keep_notices` | `tests/codemode_search_completeness.rs:412` | The empty-list notice observed two oversized paths. The old expectation was one. |
| windows-native (3/3) | `scalar_and_bare_empty_list_both_keep_notices` | `tests/codemode_search_completeness.rs:412` | The empty-list notice observed two oversized paths. The old expectation was one. |
| test | `q_keeps_rows_and_reports_completeness_on_json_stdout` | `tests/codemode_search_completeness.rs:470` | JSON stdout listed two oversized paths. The old expectation was one. |
| windows-native (2/3) | `q_keeps_rows_and_reports_completeness_on_json_stdout` | `tests/codemode_search_completeness.rs:470` | JSON stdout listed two oversized paths. The old expectation was one. |

## Read-gate call-site guard

Only the bounded disk-read lane may reread recorded evidence lines. The assertion pinned the name of the superseded lane after the bounded path was introduced. Pin the actual sole caller, `disk_read_recording_with_limit`, and keep the scan of all call sites. The old assertion failed and the new assertion passed locally on Windows. Fix `3e02d9da`.

| Job | Test | Location | Observed failure |
| --- | --- | --- | --- |
| test | `recorded_line_reread_is_called_only_from_the_disk_read_lane` | `src/protocol/read_gate.rs:460` | Caller equality expected `disk_read_recording`. The source scan found `disk_read_recording_with_limit`. |
| windows-native (3/3) | `recorded_line_reread_is_called_only_from_the_disk_read_lane` | `src/protocol/read_gate.rs:460` | Caller equality expected `disk_read_recording`. The source scan found `disk_read_recording_with_limit`. |

## CI cancellation and workflow guard

All 16 cancellation steps honor the PR's `ci-full` label. The no-doctest guard pins the workflows' LF-normalized FNV-1a fingerprints and exact Cargo line census. Two Windows Cargo environment lines had already been removed from CI. The guard now pins the resulting 98 lines and 48 distinct lines and passes locally. Fix `8196a8f3`.

| Job or audit item | Test or gate | Location | Observation and resolution |
| --- | --- | --- | --- |
| Prior cancelled run `47070789600`, test | `no_gate_builds_doctests` | `tests/preventive_runtime_dark_v11.rs:2943` | The pinned census still expected the two removed Windows environment lines. |
| Prior cancelled run `47070789600`, windows-native (3/3) | `no_gate_builds_doctests` | `tests/preventive_runtime_dark_v11.rs:2943` | The pinned census still expected the two removed Windows environment lines. |
| Audit `47b12408` | Serial suite and performance smoke | `.github/workflows/ci.yml:836`, `:879` | Intended. Keep the scheduled runs and default-off manual dispatch input. |
| Audit `eb3d4e9b` | Serial suite and performance smoke integration | `.github/workflows/ci.yml:836`, `:879` | Intended. Preserve the same gate policy on the release branch. |

## Exact-path masking proof

An admitted file's ordinary content and masked assignment remain searchable. An oversized lockfile that could not be scanned still reports the observed safety limit through Code Mode. The restored regression proves both rows of the sensitive-path fixture are served, the matched value is masked byte for byte, and the admitted file does not raise a withheld count. The named Windows test passed. Fix `98561334`.

| Audit item | Test | Location | Observation and resolution |
| --- | --- | --- | --- |
| `9e14f49f` | `search_text_reads_only_an_explicit_admitted_lockfile` | `src/codemode/backend.rs:4806` | The benign `.env` probe left exact-path credential masking unasserted. Restore that coverage alongside the oversized lockfile case. Generate the fixture value at runtime. |

## Recognized provider IDs in warnings

Keep recognized provider IDs masked and report IDs outside AWS key fields even when their tier is low and no higher-tier finding exists. Render their observed count and location without key-name metadata, which can overlap masked data. The missing-warning regression and metadata regression each failed before their fixes and passed locally afterward. Fix `c2c9fb93`.

| Audit item | Test | Location | Observation and resolution |
| --- | --- | --- | --- |
| `d6fc4808` | `masking_provider_aws_key_ids_without_key_context_stay_masked_at_low_tier` | `src/knowledge/provider_tokens.rs:98`, `src/knowledge/mask_report.rs:67` | The low-tier rule retained masking but left these IDs out of warnings. Include them at their existing tier, with location-only examples and runtime-generated regression fixtures. |

## Daemon wire compatibility

`origin/main` at `bb81ca4fbe203d293662f10e6b47147bbd9ab712` advertises wire revision 5. The release consolidates its unreleased wire changes into revision 6. At `fe916d6c`, the release advertised revision 8 and all three revised compatibility tests failed. The same tests pass after restoring revision 6, accepting 6 and rejecting 5, 7, and 8. The tested `src/daemon.rs` blob is `716c6716917f1019ec24c5aa6b6954e327c00b60`.

| Audit item | Tests | Location | Observation and resolution |
| --- | --- | --- | --- |
| `ac488113` | `same_identity_cli_and_stdio_attach_require_the_code_revision`, `code_query_success_requires_current_revision_before_decoding_completeness`, `current_router_refuses_legacy_and_mismatched_code_query_requests` | `src/daemon.rs:1182` | Validates CLI and stdio attach, client response decoding, and the daemon router. |

## Lifecycle call boundary

Code Mode uses the protocol facade for spelling suggestions. Remove the runner's file-wide lifecycle exception and route the call through the existing re-export. The named guard rejected the former direct call and passed after the fix. The sandbox also verified that a failed call returns a value with a one-line note and the script finishes. Fix `c6328d83`.

| Audit item | Test | Location | Observation and resolution |
| --- | --- | --- | --- |
| `660e6d05` | `dark_call_edges_appear_only_in_the_wired_roster` | `tests/preventive_runtime_dark_v11.rs:501` | A file-wide exception allowed a direct lifecycle dependency. Remove the entry and use the protocol re-export. |

## Health fixture collision

The warning must never expose matched values. The test scans the full response for four-byte fixture windows. The earlier failed assertion matched a lowercase hexadecimal window from the generated private-key fixture. Health also emits unrelated hexadecimal IDs and digests. The diagnostic run passed this test. Updated the runtime-generated fixtures to avoid that format and retained the full-response assertion without printing the window on failure. The old seeds failed the fixture precondition, and both named tests using the fixture passed with the replacement seeds. Fix `ec3deed5`.

| Job | Test | Location | Observed failure |
| --- | --- | --- | --- |
| Prior cancelled run `47070789600`, test | `headline_appears_only_for_provider_or_likely` | `tests/secret_masking.rs:88` | A four-byte test fixture window appeared in compact health output. The fixture allowed an unrelated hexadecimal metadata match. |

## Job-level errors derived from the failed tests

The runner errors report the test failures above. The aggregate gate reports the two failed job groups. Resolving the two test root causes is the fix for these errors.

| Job | Step | Location | Observed error |
| --- | --- | --- | --- |
| test | Run tests (process-per-test) | Job log line 7497 | Test run failed. |
| test | Run tests (process-per-test) | Job log line 7498 | Process completed with exit code 100. |
| windows-native (1/3) | Run Rust tests (process-per-test) | Job log line 3053 | Test run failed. |
| windows-native (1/3) | Run Rust tests (process-per-test) | Job log line 3054 | Process completed with exit code 1. |
| windows-native (2/3) | Run Rust tests (process-per-test) | Job log line 3051 | Test run failed. |
| windows-native (2/3) | Run Rust tests (process-per-test) | Job log line 3052 | Process completed with exit code 1. |
| windows-native (3/3) | Run Rust tests (process-per-test) | Job log line 3132 | Test run failed. |
| windows-native (3/3) | Run Rust tests (process-per-test) | Job log line 3133 | Process completed with exit code 1. |
| ci-result | Require every job to pass or be skipped | Job log line 128 | Jobs that did not pass were `test-build` and `windows-native`. |
| ci-result | Require every job to pass or be skipped | Job log line 129 | Process completed with exit code 1. |

## Code Mode batch verification (as_of 2026-12-03)

The run at `eacce728` finished with two distinct failing tests across four test and job pairs. Three test jobs failed, `ci-result` reported the aggregate failure, 13 jobs passed, and the two scheduled or opt-in jobs skipped. The failures below were read from the per-job Actions logs. [CI run](https://github.com/special-place-ai-heaven/symforge/actions/runs/47087483439)

### Structured output on the retired granular listing

Both assertions expected `health` in the Full `tools/list` after IX-16 replaced that listing with Code Mode. Both failures reproduced locally. The revised tests check advertised `status` output schemas by protocol revision and retain version-aware structured response checks for direct `status` and `health` calls. Both named tests passed on Windows after the fix. All ten source-pin checks passed with and without blessing.

| Jobs | Test | Location at `eacce728` | Observed failure |
| --- | --- | --- | --- |
| test and windows-native (2/3) | `structured_output_is_served_only_to_revisions_that_define_it` | `src/protocol/deferred_stdio.rs:1415` | The schema map lacked an advertised `health` entry. |
| test and windows-native (1/3) | `multi_repo_server_view_returns_structured_content_where_schema_listed` | `src/server/serve.rs:1501` | Full tool discovery omitted `health` at protocol revision `2026-07-28`. |

The Linux nextest step exited 100 and both Windows shard steps exited 1. The aggregate gate exited 1 after reporting `test-build` and `windows-native` as failed job groups. [Linux test](https://github.com/special-place-ai-heaven/symforge/actions/runs/47087483439/job/144187466597), [Windows shard 2](https://github.com/special-place-ai-heaven/symforge/actions/runs/47087483439/job/144187466730), [Windows shard 1](https://github.com/special-place-ai-heaven/symforge/actions/runs/47087483439/job/144187466838), [Aggregate gate](https://github.com/special-place-ai-heaven/symforge/actions/runs/47087483439/job/144197850159)

### Reservation process retry on Windows

The first attempt of `real_process_race_and_crashed_claim_fail_closed` on Windows shard 1 failed at `src/idempotency.rs:1514` because a reservation child exited unsuccessfully. The child diagnostic streams were suppressed. Nextest passed the second attempt, and eight isolated local runs passed. The child failure remains unexplained. [Windows shard 1](https://github.com/special-place-ai-heaven/symforge/actions/runs/47087483439/job/144187466838)

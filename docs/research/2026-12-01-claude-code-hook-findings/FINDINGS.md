# SymForge findings from a Claude Code hook check (2026-12-01)

This investigation measured why Claude Code refused some `Read` calls and why sessions sometimes bypassed SymForge. The measurements below are from SymForge 12.5.1 before the fixes on `fix/llm-feedback-hooks`. Each section distinguishes the observations from the behavior on that branch.

## Setup

- SymForge 12.5.1, installed through npm at 08:03 local time on 2026-12-01. The comparison checkout was SymForge `main` at `3085fd36`.
- Windows 11, Claude Code in its REPL harness, and SymForge serving the code surface.
- The daemon started at 08:13. `GET /health` returned HTTP 200 in 3 ms.
- The primary test checkout had an active Claude Code session. The hook adoption log contained 8,823 lines.
- The original `symforge init` settings ran `hook pre-tool` on `Grep|Read|Glob|Edit` with a 2 s limit, manually raised to 10 s during the investigation. The settings ran `hook` on `Read|Edit|Write|Grep`, `hook session-start`, and `hook prompt-submit` with 5 s limits.

Current `symforge init` installs one async PostToolUse entry for `Read|Edit|Write|Grep` with `hook --background` and a 10 s default timeout. Network budgets are 1 s for a background Read or Grep and 8 s for a background Edit or Write. PostToolUse invocations without `--background` get 300 ms. SessionStart and UserPromptSubmit have 500 ms network budgets and 5 s entry timeouts by default. The longer PostToolUse budgets depend on Claude Code honoring `async: true`. See [Claude Code hook time budgets](../../solutions/claude-code-hook-budgets.md).

## 1. Post-edit impact missed the hook deadline

**Measured.** The Edit probe called `/impact`, logged `daemon HTTP request failed — liveness=alive, attempting alternate daemon session` and then `daemon fallback unavailable`, and returned empty context. A Read probe on the same file returned an outline hint.

Direct requests to the authenticated daemon endpoints gave these results:

| Endpoint | HTTP status | Time |
|---|---|---|
| `/outline` | 200 | 6 ms, 6 ms, 6 ms |
| `/impact` | 200 | 763 ms, 133 ms, 87 ms |

The released `src/cli/hook.rs` contained a 50 ms HTTP timeout and a 500 ms daemon fallback deadline. The original probes inferred which limit applied from the source, timings, and verbose output. They did not establish why the first impact request took 763 ms.

**Adoption log.** Five project roots recorded 1,030, 53, 31, 12, and 6 `post-edit-impact | sidecar-error | http_failure` rows, respectively. Only two post-edit impact rows were routed in the last 3,000 lines.

**Branch behavior.** The hook sends its remaining time as `budget_ms` after reserving 25 ms for the response. The daemon checks the file size before reading and hashing on a blocking thread. When the bytes are published, the hook endpoint computes impact from the published index and its pre-edit baseline. When the bytes are unpublished, the endpoint starts single-file admission and waits for publication within the request budget. These waits have their own daemon request governor. The MCP `analyze_file_impact` tool retains its separate refresh path.

If publication misses the budget, the endpoint returns HTTP 202 with an empty body. The hook records `impact_pending` and adds no context. Health reports pending rows within the routed count. A subsequent eligible reply for the same Claude Code session and project can carry the impact once the bytes are published and the baseline is still available. A follow-up can be lost when the reply carrying it reaches the hook after its deadline.

For changed symbols, the callers list excludes imports. For removed symbols, it keeps imports and re-exports, marks them as imports, and puts them after call sites within the five-line cap.

The branch's [synthetic benchmark](../../solutions/claude-code-hook-budgets.md#re-reading-an-unchanged-file-publishes-nothing) used a debug build with 2,000 files and 60,000 symbols. It measured 24–30 ms before and 1.7–2.9 ms after for an unchanged file, 26–45 ms before and 2.5–4.8 ms after for a published edit, and 71–87 ms before and 71–140 ms after for an edit still awaiting publication. The original checkout measurements above were taken separately.

## 2. A live daemon's slow response looked like a missing sidecar

**Measured.** The Edit probe advised configuring SymForge as an MCP server or running `symforge init`. It recorded `post-edit-impact | no-sidecar | sidecar_port_stale` with `suggestion=restart_sidecar`. The active session recorded similar failures as `sidecar-error | http_failure`. The daemon continued to answer `/health` in 3 ms. The two misleading labels obscured at least 1,100 post-edit failures in the original log.

**Branch behavior.** A request that was sent and exceeded its deadline records `timeout` with its endpoint, elapsed time, and actual request budget. A connection that never succeeds is classified as unreachable. `budget_spent_before_request` covers an unsent request, and `daemon_list_unusable` covers an unanswered, failed, or unreadable project list. A live endpoint's response timeout does not trigger missing-server advice.

## 3. Read failures in the SymForge checkout

**Adoption log.** The SymForge checkout recorded 868 `source-read | sidecar-error | http_failure` rows. Across all roots, 34 source reads were routed and 368 used daemon fallback.

**Open question.** The primary test checkout returned an outline in 6 ms, so the failure in the SymForge checkout was not reproduced. The old 50 ms timeout was a candidate explanation. The branch raises the Read budget and distinguishes request failures, but the original failure rate has not been re-measured here.

## 4. PreToolUse could block otherwise valid tool calls

**Measured on 12.5.1.** The registered limit was 2 s. A call took 150–900 ms in a running shell or 1,381 ms cold. Starting a fresh Git Bash as Claude Code did took 600–1,700 ms on a quiet machine. `symforge --version` alone took about 290 ms. Under load, Claude Code refused `Read` when the hook failed to finish. This happened repeatedly in one session and twice in the checking session.

The hook suppressed its hint whenever it found an active sidecar. A source `Read` and a `Grep` probe both returned empty output in a served checkout. In an unindexed folder, editing a settings file produced the hint `SymForge MCP is connected` even though the hook had found no sidecar. The old workflow treated every `Edit` as a source edit.

**Branch behavior.** Init and update remove SymForge's PreToolUse registrations, preserve other hooks even when they share the same matcher entry, and retain raised timeouts when replacing the remaining SymForge hook registrations. The legacy `hook pre-tool` command returns immediately without output for installations whose settings have yet to be updated.

## 5. Shell reads bypass the hook matchers

**Measured.** One REPL session made 257 `Bash` calls, 10 `Read` calls, 4 `Grep` calls, and 8 SymForge calls. The text `git grep` appeared 126 times in its record. The harness searched or read code through `rg`, `cat`, and `git grep`.

**Branch behavior.** The managed code-mode guidance now maps shell reads of indexed source to `search_text`, `file_context`, and `get_symbol`. The hook matchers still exclude Bash. The measured session also relied on the shell to examine a withheld file, as described below.

## 6. A single policy match withholds a whole file

**Measured with `symforge q`.**

- `file_context` returned `policy_withheld` after one `secret.context-assignment` match at line 1,023 of a 1,317-line Python file. The file held 53 call sites the session needed to map. The session fell back to `git grep`.
- `search_symbols` and `search_text` reported `withheld_files: 89` for the checkout. The notice gave a count.
- `search_files` returned the matching file as `metadata_only` without a reason. The measured CLI exposed no operation to list withheld files.

The other 88 files' matching rules were not checked. The investigation did not read the flagged value.

**Proposed follow-up.** Evaluate whether the unflagged parts can be indexed safely. Expose the withholding reason on metadata-only results and provide a way to list withheld files with their rule and line number.

## 7. A snapshot format change forced a rebuild

**Measured.** Following the upgrade at 08:03, the daemon quarantined a 47.6 MB snapshot at 08:14 with `version-mismatch` (version 12, expected 13). The quarantine held seven snapshots totaling 203 MB, four for `source-identity-mismatch` and three for `version-mismatch`. The log recorded eight `prompt-context | sidecar-error | index_not_ready` rows during the rebuild. The daemon used about 1,670 CPU-seconds in its first 55 minutes and 2,160 CPU-seconds in 72 minutes. It was idle at the final sample. The investigation did not attribute that CPU time to the rebuild or live file churn.

**Branch behavior.** The two newest quarantined snapshots per reason are retained. The local loader can rebind a valid snapshot when the same checkout moves to a different source state, subject to integrity and identity checks. Files the restore cannot verify are rechecked in the background. Incompatible snapshot formats still require recovery.

## 8. Adoption logging, project routing, and startup

**Measured on 12.5.1.** The adoption log had eight tab-separated fields and no timestamp or Claude Code session correlation. Prompt context logged 46 `root_conflict` errors for one checkout and 3 for SymForge. Post-edit impact logged 4 root conflicts for another checkout. Worktrees also appeared as roots. Hooks fired outside a project recorded several hundred `no-sidecar | sidecar_port_missing` rows, one per call.

**Branch behavior.**

- Rows carry a Unix millisecond timestamp and, when valid, a Claude Code session identifier. File requests can route to the listed project that contains the file, including listed nested checkouts. Session routing can resolve an enclosing listed project from a subfolder.
- When no sidecar and no daemon session are available, the hook records one `sidecar_port_missing` row per session if it can claim a marker using a valid identifier. Calls without a usable identifier or writable marker still record a row. When a reachable daemon lists no project for the request, the hook records no missing-server row.
- The watcher ignores directory change events before file admission. This prevents a directory event from being catalogued as an unreadable file and producing a false index staleness warning.
- SessionStart checks every 100 ms for up to 2 s for a server that is starting, then uses its 500 ms request budget. If it had to wait, the adoption row records `waited_ms` separately from the request's `elapsed_ms`.

## Re-measuring

In a served checkout, invoke the installed hook with verbose logging and a PostToolUse payload for a known source file. Run one probe with `tool_name` set to `Read` and another with it set to `Edit`. Use `symforge hook --background` for the installed async entry's budget and `symforge hook` for the foreground budget. To compare direct endpoint latency, time three authenticated requests each to `/outline` and `/impact` for the same source file. Record HTTP status and total time.

To summarize the adoption log across checkouts without printing roots or session identifiers, run this from a shell with `awk`:

```bash
awk -F '\t' '{ reason = ""; for (i = 4; i <= NF; i++) if ($i ~ /^reason=/) reason = $i; print $2 " | " $3 " | " reason }' ~/.symforge/hook-adoption.log |
  sort | uniq -c | sort -rn
```

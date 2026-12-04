# Work ledger: findings of 2026-12-01

This ledger tracks every finding from the 2026-12-01 review of SymForge, from report to merge. It is the list to take work from. EverOS (project SYMFORGE) mirrors each state change as it happens; this file is the durable record and is updated in the same pull request as the work it describes.

Release status as of 2026-12-04.

## How to use it

| State | Meaning |
|---|---|
| Open | Found and agreed, nobody is working on it. |
| In flight | Taken out for coding. The Lane column names the branch or workflow that holds it. |
| In review | Built and tested on its branch, waiting for review fixes, the full gate or merge. |
| Done | Merged to main. The Evidence column names the test that proves it. |
| Released in 13.0.0 | Shipped in release PR #985. The evidence records the commits and any checks still owed. |
| Fixed, 13.0.1 | Fixed and verified for the 13.0.1 patch. |
| Refuted | The reported behavior did not reproduce. The evidence records the check. |
| On main (#N) | Merged to main in the cited pull request. Landed has the same meaning. |
| Next release | Scheduled after the current fix release ships. |
| Parked | Waiting for an owner decision. The row says which decision. |
| Dropped | Not doing it. The row says why. |

- **Taking an item:** set it to In flight, fill in Lane, and save a `[SYMFORGE][…][STATE]` entry to EverOS naming the item id.
- **Finishing an item:** set it to In review when its branch has the code and passing tests, and to Done when the pull request merges. Record the proving test by name. For a release status update, cite the committing change and merged pull request where applicable. Record any checks still owed.
- **New findings** get the next id in their group and start as Open.
- No secret values, private repository names or private paths go in this file.

## Owner rulings that govern this work

- R1. SymForge is a tool for models like any other they use. It must never be stricter or less useful than plain Read and Grep. Blocking a model drives it away; format the output to help it instead.
- R2. Secrets: search finds every secret, and output masks the value. Same rules as the agents follow: name and location, shape at most, whole value masked. Placeholders are not secrets. Hardcoded secrets must stand out so the user can act on them.
- R3. Whatever the model's own file tools find, SymForge finds too, and faster.
- R4. Code mode is the product surface, with MCP skills that teach the workflows. Classic MCP with a daemon relaying calls is not the design target; token savings depend on code mode.
- R5. The index is a database: many readers and writers at once, each write copying only what it changes. Full copies are not acceptable.
- R6. North star: a server that indexes any directory once and serves it in memory to any model, from any repo or worktree, at any time, with accuracy.
- R7. Choose today's best engine for each layer; the current form is not a constraint.
- R8. Hooks never refuse or slow a tool call. Changes are net wins and on by default.

## Code-mode feedback from a field session (LF)

| Id | Item | State | Lane | Evidence or next step |
|---|---|---|---|---|
| LF-1 | search_text ignored the caller's max_per_file and limit; a hidden pass kept 10 rows per file and 20 files | Released in 13.0.0 | fix/llm-feedback-search | `126cc137`. `search_text_rows_follow_the_script_caps_not_a_hidden_per_file_or_file_cap` checks the caller's caps. |
| LF-2 | Notices gave only a count of withheld files | Released in 13.0.0 | fix/llm-feedback-search | `bb129ff8`, `b092f843`, `70c475f8`. Notices name masked values per file. Withheld notices cover files the index could not read or scan. |
| LF-3 | The completeness notice is glued to the script value in text output | Released in 13.0.0 | fix/llm-feedback-search | `bb129ff8`. The structured result also carries notices in `_meta`. |
| LF-4 | No operation lists withheld files; search_files rows gave no reason | Released in 13.0.0 | fix/llm-feedback-search | `6fbf13b6`, `e14017b9`. Withheld-file entries carry reasons. The secret listing reports masked values separately. |
| LF-5 | group_by values other than count were silently ignored | Released in 13.0.0 | fix/llm-feedback-search | `8343fa25`, `07332c33`. Supported grouping modes work. An unknown value uses the default with a note in Code Mode. |
| LF-6 | find_references had no include_tests | Released in 13.0.0 | fix/llm-feedback-search | `456269ee`, `68adfdbd`. Tests are included by default. The exclusion is named when no reference survives. |
| LF-7 | Ready (stale) named no cause in status | Released in 13.0.0 | fix/llm-feedback-health | `b695d3c1`, `7f439a46`, `3d49b77a`. Status reports observed staleness reasons and the hook shares the wording. |
| LF-8 | No tool showed the git HEAD the index observed | Released in 13.0.0 | fix/llm-feedback-health | `b695d3c1`, `3d49b77a`. Status distinguishes the Git HEAD read from the indexed root from the HEAD recorded at publication. |
| LF-9 | Hook anchor hint repeated a location and never led with the definition | Released in 13.0.0 | fix/llm-feedback-health | `5a9dffae`. `test_symbol_context_anchors_lead_with_definition_and_skip_repeated_lines` checks anchor order and deduplication. |
| LF-10 | The team export does not say which files it withheld | Released in 13.0.0 | fix/llm-feedback-search | `ea812b1c`, `17b0a813`. The export receipt lists up to ten withheld paths with reasons and applicable rule IDs. `artifact.json` carries only the count. Scannable files with masked values stay in the export. |

## Claude Code hooks (HK)

| Id | Item | State | Lane | Evidence or next step |
|---|---|---|---|---|
| HK-1 | After-edit hook used a 50 ms network limit; /impact never answered in time | Released in 13.0.0 | fix/llm-feedback-hooks | `108df0fb`, `644393b4`, `549c008e`. Hooks get per-workflow budgets, with longer budgets reserved for the installed async entry. Impact uses the remaining budget. |
| HK-2 | A timeout against a live daemon was logged as a missing or stale sidecar | Released in 13.0.0 | fix/llm-feedback-hooks | `108df0fb`, `14e589f5`, `7fcc4731`. A sent request that times out records the endpoint, elapsed time and deadline. Unreachable and unsent requests have their own reasons. |
| HK-3 | After-read hook failed most of the time on the symforge repo | Released in 13.0.0 | fix/llm-feedback-hooks | `644393b4`, `59c2ab4e`. The branch raises the background Read budget and distinguishes request failures. The investigation did not reproduce the original failure rate, and the branch report records no remeasurement. |
| HK-4 | init wrote a 2 s before-tool hook that Claude Code turned into refused Reads; its hint never showed in served sessions | Released in 13.0.0 | fix/llm-feedback-hooks | `b8caa84d`, `4f08ce56`. Init removes the blocking hook, preserves other hooks in shared entries and keeps raised timeouts. |
| HK-5 | Nothing steered shell searches of indexed source to the index | Released in 13.0.0 | fix/llm-feedback-hooks | `15408273`. Managed guidance points shell searches of indexed source to Code Mode. |
| HK-6 | Set-aside index snapshots piled up | Released in 13.0.0 | fix/llm-feedback-hooks | `3238dada`, `9cc0a9fc`. Keep the two newest quarantined snapshots per reason. |
| HK-7 | A checkout moving to a new commit discarded the snapshot | Released in 13.0.0 | fix/llm-feedback-hooks | `f2091b04`, `a77b8193`. A verified snapshot can rebind after the same checkout moves, and stale files are reread. |
| HK-8 | Hook log rows had no timestamps; files outside the session folder were answered from the wrong project | Released in 13.0.0 | fix/llm-feedback-hooks | `61715340`, `7ba916a2`. Adoption rows carry timestamps and file requests route to the project that owns the file. |
| HK-9 | Background hook delivery never observed in a real Claude Code run | Released in 13.0.0 | fix/llm-feedback-hooks | `644393b4`, `8804e363`. The async hook shipped after the plain Claude Code replay in `64c2d155`. On 2026-12-04 Claude Code 2.1.336 registered one background hook after a native edit on the Code Mode surface. The client made another model request while the hook was outstanding, issued a post-edit `code_execute` call, and attached the impact follow-up once in the same session. |
| HK-10 | /impact takes 2 to 20 s on a large repo because each call republishes under the write lock | Released in 13.0.0 | fix/llm-feedback-hooks | `549c008e`, `ffdd3198`, `e1ca079f`. Impact uses published data and returns pending within budget when it must wait. A later hook can deliver the result once to the editing session. `59c2ab4e` records synthetic timing. Blocked: The original large December 1 index and its knowledge state are unavailable. |
| HK-11 | Hooks fired outside any project log a no-sidecar row on every call | Released in 13.0.0 | fix/llm-feedback-hooks | `629d3eea`. The missing-server row is recorded once per Claude Code session. |
| HK-12 | Every answer on a fresh 5-file repo starts with an index-may-be-stale banner although nothing was unreadable | Released in 13.0.0 | fix/llm-feedback-hooks | `a894cbb0`, `3d49b77a`. Directory events no longer create unreadable-file entries, and the hook names observed staleness reasons. |
| HK-13 | Impact callers list an import line as a call | Released in 13.0.0 | fix/llm-feedback-hooks | `a2627472`, `2e86e304`. Changed-symbol callers exclude imports. Removed-symbol imports are labeled and appear after call sites. |
| HK-14 | On a cold start the session-start hook runs before the server is ready, so the first session gets no repo map | Released in 13.0.0 | fix/llm-feedback-hooks | `7e74f1d7`, `06cb240a`. Session start waits briefly for a starting server and records `waited_ms`. |
| HK-15 | The impact worker await can exceed `budget_ms` when the blocking pool is full | Fixed, 13.0.1 | Next release | Apply the request deadline to publication and test a queued worker. |
| HK-16 | An impact worker that starts just before the deadline can keep rendering past the request budget | Open | — | Bound rendering and test a worker that starts just before the deadline. |

## Secrets (SC)

| Id | Item | State | Lane | Evidence or next step |
|---|---|---|---|---|
| SC-1 | Placeholders withheld whole files: bracketed redaction text, tag-style markers, dollar references, auth-header placeholders | Released in 13.0.0 | fix/llm-feedback-detector | `7cabdc35`, `fb79625f`. `src/knowledge/placeholder_form_tests.rs` covers placeholder forms the detector used to flag. |
| SC-2 | Review found a placeholder glued to an opening quote lets the next literal through | Released in 13.0.0 | release/llm-feedback | `943caba6`, `81829bb2`. The detector separates a completed placeholder from the next literal and handles quoted fallback values. |
| SC-3 | Replace whole-file withholding with output masking; index and search every file | Released in 13.0.0 | release/llm-feedback | `b092f843`, `d6fc4808`, `98561334`. Scannable files remain indexed and searchable with same-length value masking. The exact-path regression also covers the oversized-file notice. |
| SC-4 | Confidence tiers: provider formats and private keys always; random values only outside tests, fixtures, docs, examples and i18n; placeholders never | Released in 13.0.0 | release/llm-feedback | `7afda588`, `a0742f71`, `c2c9fb93`. The detector ranks findings by confidence, applies path rules to random values and reports recognized low-tier provider IDs by location. |
| SC-5 | Edits over masked values: keep, replace, never write a mask to disk | Released in 13.0.0 | release/llm-feedback | `3c447877`, `c42cd305`. Edits can keep or replace masked values, reject partial masks and roll back to the original bytes. |
| SC-6 | Secret listing operation, WARNING headline in status and session start, warning ahead of any result with a masked value | Released in 13.0.0 | release/llm-feedback | `e14017b9`, `be346219`, `70c475f8`. The findings operation and status, session-start and result warnings report masked findings. `c2c9fb93` covers provider IDs observed outside their usual fields. |
| SC-7 | Team export and anything committable carry only masked content | Released in 13.0.0 | release/llm-feedback | `2e7a75b4`, `4c839c3b`, `17b0a813`. Team artifacts carry masked content and its digest, and the export test covers withheld-file receipts. |
| SC-8 | Parity with ripgrep: same secret locations, faster | Released in 13.0.0 | feat/search-batch | `fac7b576`. `secret_detector_locations_match_ripgrep_on_synthetic_fixtures` covers detector location parity. Listing parity and speed still need measurement. |
| SC-9 | Security-review MCP skill built on the secret listing | Released in 13.0.0 | release/llm-feedback | `203c9e96`, `b055a379`. The skill uses metadata-only findings and requires access to the nested findings operation. |
| SC-10 | JSON5 single-quoted strings skip masking of escape-equivalent values | Fixed, 13.0.1 | Next release | Decode single-quoted strings with source byte spans and cover cold and incremental indexing. |
| SC-11 | Masking scales quadratically on large arrays repeating one escaped known value | Fixed, 13.0.1 | Next release | Build line offsets once and cache dismissal digests per line. |
| SC-12 | Git errors can carry config text into startup tracing and both health views | Fixed, 13.0.1 | Next release | Final review of #985. Emit fixed refusal codes and safe destination labels. |
| SC-13 | A single-quoted JSON5 assignment with an escaped apostrophe near the start can have no origin span, leaving the value and an escaped copy visible | Open | — | Preserve the origin span and cover masking of both forms. |
| SC-14 | The hidden-value pass compares spans across the whole file, taking quadratic time on arrays that repeat an escaped value | Open | — | Measure the pass on growing arrays and bound the span comparison work. |

## Friction audit: places SymForge blocks a model (FR)

| Id | Item | State | Lane | Evidence or next step |
|---|---|---|---|---|
| FR-1 | One failing call discards the whole code_execute script and every earlier result | Released in 13.0.0 | fix/llm-friction | `2987ad51`, `c6328d83`. Failed calls produce a value and a note while the script continues. |
| FR-2 | Unknown argument names refuse the call instead of running and noting what was ignored | Released in 13.0.0 | fix/llm-friction | `451c9815`, `e4810da7`. Unknown arguments are ignored with a note that names the argument. |
| FR-3 | glob "*.rs" silently matches only root files | Released in 13.0.0 | fix/llm-friction | `c6033e2d`, `07f79f45`. Slashless globs match at any depth and leading slashes anchor to the root. |
| FR-4 | Ambiguous get_symbol and symbol_context raise with an unranked path list | Released in 13.0.0 | fix/llm-friction | `bbce55a0`, `b5d85bda`. Ambiguous symbol requests return ranked definitions or a selected definition with alternatives. |
| FR-5 | Not-found raises without near matches, and inconsistently across functions | Released in 13.0.0 | fix/llm-friction | `bbce55a0`, `c6328d83`. Supported not-found responses carry near symbols or paths. |
| FR-6 | Out-of-range numbers refused instead of capped with a note (context, limit, start_line 0) | Released in 13.0.0 | fix/llm-friction | `07332c33`, `2f6948d5`, `429f0cb0`. Contract caps emit notes. A cap at the integer type maximum can be silent. |
| FR-7 | Arguments outside their mode are refused although the handler ignores them | Released in 13.0.0 | fix/llm-friction | `07332c33`. Out-of-mode arguments are ignored and the note gives the reason. |
| FR-8 | Code mode drops the notes that say a limit was cut | Released in 13.0.0 | fix/llm-friction | `07332c33`, `055d3f80`, `e65fd075`. Cut notes survive Code Mode and repeated notes preserve omitted-row counts. |
| FR-9 | Output over 32k characters loses its readable form and points at a file | Released in 13.0.0 | fix/llm-friction | `95343263`, `39af0fc9`, `7d7e1922`. Lean output stays readable by cutting at whole rows and naming the cut, including on stopped scripts. |
| FR-10 | Index loading or empty fails the script as an internal failure | Released in 13.0.0 | fix/llm-friction | `2987ad51`, `4291042d`, `64a66bf2`. Loading gets a bounded wait. An empty index returns an empty value and an observation note. |
| FR-11 | The 64 host-call cap discards everything collected | Released in 13.0.0 | fix/llm-friction | `2987ad51`, `a1b0f077`. Calls past the cap return empty values or error values, and the results already collected remain available. |
| FR-12 | Calling a tool the surface does not expose gives a generic message | Released in 13.0.0 | fix/llm-friction | `22828454`, `85bf5141`. A refused tool names the matching Code Mode function or the nearest tool. |
| FR-13 | Error kind printed twice | Released in 13.0.0 | fix/llm-friction | `bbce55a0`, `0d5ce15c`. The renderer avoids adding an error kind to a message that already starts with that kind. |
| FR-14 | Positional arguments raise TypeError instead of binding to the parameter order | Released in 13.0.0 | fix/llm-friction | `979acec8`. Positional arguments bind in parameter order and produce a note. |
| FR-15 | Calling a function code mode lacks (health() and the other non-code tools) stops the script with a bare NameError | Released in 13.0.0 | fix/llm-friction | `979acec8`, `85bf5141`, `f9bf3b87`. Recognized names receive routing guidance or run as Code Mode functions. |
| FR-16 | A wrong-type or missing argument refuses the call with a message that does not name the argument (Rust enum names leak) | Released in 13.0.0 | fix/llm-friction | `d5428f5d`, `e4810da7`, `3fa0c8b6`. Argument notes name the missing or unreadable argument and how it was handled. |
| FR-17 | An empty index answers [] as found with no note | Released in 13.0.0 | fix/llm-friction | `4291042d`, `7e5be378`, `64a66bf2`. An empty index explains what it observed and an unanswered script reports an empty or not-found outcome. |
| FR-18 | A long script repeats the same notice once per call | Released in 13.0.0 | fix/llm-friction | `0dc163bd`, `e65fd075`. Repeated notices fold while preserving the number of omitted rows. |
| FR-19 | search_files limit: code mode still clamps to 50 at src/live_index/query.rs:2523 while the note says 100 was used | Released in 13.0.0 | fix/llm-friction | `8aa4f045`. `search_files_serves_the_rows_its_limit_and_cap_note_name` checks the Code Mode limit of 100. |
| FR-20 | search_text returns a silent empty for text in .md files and .rs.in files that rg finds | Released in 13.0.0 | fix/llm-friction | `1d674bda`, `bb5c58c2`, `541d3b6e`. Text-file matches are served, including when code matches exist. |
| FR-21 | get_symbol for a name defined only in a withheld file answers not_found with near names and does not say the file is withheld | Released in 13.0.0 | release/llm-feedback | `7be18d6b`. A lookup with an unresolved name and withheld scope reports incomplete coverage. |
| FR-22 | Full suite red: surface_probe full_surface_tools_list_under_byte_budget at 63602 B against 63500 B | Released in 13.0.0 | fix/llm-friction | `b19de002`, `f9bf3b87`, `f185422f`. The initial glob text reduction was followed by the four-tool listing, which has its own size and listing checks. |
| FR-23 | detect_impact runs 60-98 s in a debug build against its stated 30000 ms limit; the limit is not enforced while the call runs, and the timeout error can carry a 20 KB partial | Released in 13.0.0 | release/llm-feedback | `f5a74ae0`. Measured 2026-12-04 on release v13.0.1. The large case timed out in 30,064 ms locally and 30,004 ms through the daemon. The respective errors were 499 and 409 bytes with zero partials and spills. With a 90 s wall budget the case completed in 38,680 ms and 36,232 ms. The daemon served the next read in 299 ms. The small control completed in both lanes at both budgets. |
| FR-24 | Every completeness notice lists withheld file paths, about 2 KB per notice | Released in 13.0.0 | release/llm-feedback | `fa876d82`. Completeness reports the exact observed count and shares ten path examples across the script. |
| FR-25 | Files indexed as metadata only (Cargo.lock) answer search_text with a silent empty even when the caller names the file; rg finds the line | Released in 13.0.0 | feat/search-batch | `5874877f`, `98561334`. `search_text_reads_only_an_explicit_admitted_lockfile` covers exact paths, caps and read limits. The masking regression covers searchable admitted files. |
| FR-26 | When code rows exist, matching doc and test files are only mentioned in a note, not served; rg returns them all | Released in 13.0.0 | feat/search-batch | `541d3b6e`, `af7ca6d0`. `text_search_includes_documentation_and_tests_with_ripgrep_parity` checks mixed results, documentation-only results and explicit test exclusion. CI fixtures follow the same defaults. |
| FR-27 | `edit_plan` reports `Found` for a missing target | Fixed, 13.0.1 | Next release | Carry the typed `NotFound` status through daemon and Code Mode responses. |
| FR-28 | Structural rewrite glob compatibility lacks a behavior test | Refuted | Next release | A baseline structural rewrite preview with a backslash glob included `src/picked/nested/yes.rs` and excluded `src/else/no.rs`. The unrestricted control included both, and neither file was written. |
| FR-29 | The nested backslash glob in a structural rewrite preview needs regression coverage | Open | — | Verify a matching path is included, a nonmatching path is excluded, and an unrestricted preview includes both. |

## Index engine (IX)

| Id | Item | State | Lane | Evidence or next step |
|---|---|---|---|---|
| IX-1 | Every publication copies the whole index (about 30 sites in src/live_index/store.rs), even when nothing changed | Released in 13.0.0 | fix/llm-feedback-hooks | `c05a8f8c`, `50800b3d`. Unchanged hash-skip paths avoid copying and publishing the index. Full copies on changed publications remain for IX-15. |
| IX-2 | Choose today's best engine per layer | Next release | — | Survey verdict: shared memory-mapped store with one writer for state, durability and sharing (LMDB through heed, SQLite WAL as the control); keep and fix trigram search and content-hash reuse; keep tree-sitter. Next: spike three backends behind CodeReadBackend and benchmark cold open, regex, edit commit, memory of four clients |
| IX-3 | A session is bound to one folder; other folders get 409 root_conflict | Done | feat/ix-batch1 | `ce5a5de6`, `be455aac`, `63eebe54`. Daemon-backed MCP, daemonless CLI and stdio tests routed an absolute read to a sibling and kept relative reads on HOME. Regression tests covered nested and linked checkouts, fixed HTTP scope, protected-root isolation, close during read-only admission, and sidecar caller-root routing with separate impact authority. |
| IX-4 | Worktrees of one repo never share an index | Next release | — | Shared base per repository and commit, overlay per worktree |
| IX-5 | No record of what changed, who changed it and when | Next release | — | Append-only, hash-chained change log with periodic snapshots |
| IX-6 | Parsed files are not stored by content, so unchanged files are parsed again | Next release | — | Content-addressed parsed store keyed by git object id where possible |
| IX-7 | Answers do not all state their freshness against disk | Done | feat/ix-batch1 | `314e46af`, `dc77cc84`, `753046d2`. Per-call receipts name the captured publication. Exact-file and search-row tests confirmed unchanged bytes and qualified same-mtime replacement, deletion and rename. Search misses report snapshot scope. Fixed HTTP fan-out identified the selected zero-hit project and its captured generation. |
| IX-8 | The snapshot holds full file contents; periodic checkpoint is off by default; a format change throws it away | Next release | — | — |
| IX-9 | Code-mode processes should read one shared index with no daemon on the read path | Next release | — | Question put to the engine survey |
| IX-10 | Tokens per task are not measured for changes | Next release | — | Use research/token-benchmark before and after |
| IX-11 | Without a daemon, every symforge code run takes 7 to 13 s and about 450 MB before its first query, because each process rebuilds or decodes the whole index | Next release | — | Target under 100 ms cold open; profile the phases of open_read_only first |
| IX-12 | Regex search_text never uses the trigram index and scans every file | Released in 13.0.0 | feat/search-batch | `b109f5b0`. `regex_trigram_candidates_preserve_results_and_narrow_scans` compares indexed and full-scan results. The p50 target under 50 ms still needs measurement. |
| IX-13 | The base-plus-overlay view in src/live_index/view.rs is carried but found redundant by its own decision record | Done | feat/ix-batch1 | `ab6d50c6`. The watcher-refresh parity test retained symbol, text and reference results, ordering, project attribution and deletion behavior after removing the empty session overlay. |
| IX-14 | The compact map fix measured at 36 s to 69 ms was pending merge | Landed | main | On main (#945) at `f2e97d64`. Compact maps skip ranking key types the output budget would hide. |
| IX-15 | Engine spike: every candidate on one benchmark, judged by code and measurement only | Next release | — | Fixed-snapshot control, heed/LMDB, SQLite WAL, redb 5.x, fjall, Turso, own segments; text search: own trigram planner, xgrep-search, reflex-search, csearch-rs. Profile open_read_only and one publication first |
| IX-16 | Every capability reachable from code mode, then retire the separate 40-tool listing | Released in 13.0.0 | release/llm-feedback | `f9bf3b87`, `3f59734c`. Fifteen Code Mode functions cover the 13 capability groups. Default and Full advertise four tools. Full keeps legacy direct dispatch for clients that already know the names. |
| IX-17 | No baseline for tokens per task | Next release | — | Owner approved 2026-12-01: pilot first (12 sessions, at most 36 USD), then the full run. Free scripted run on every pull request and paid three-arm run at each phase end. The runner needs subscription-token support before the pilot. |
| IX-18 | Checkpoint verification can accept a fallback team artifact after a reset | Fixed, 13.0.1 | Next release | This race predates PR #985. Verify the written path and digest under the snapshot lock and test a post-write reset. |
| IX-19 | An empty `.symforge/.gitignore` makes checkpointing fail instead of using private storage | Fixed, 13.0.1 | Next release | Resolve a private state placement and use it for checkpoint, restore, and verification. |
| IX-20 | Standalone stdio can report healthy persistence after a periodic checkpoint is refused | Fixed, 13.0.1 | Next release | Final review of #985. Record the periodic refusal in shared persistence health. |
| IX-21 | Checkpoint visibility checks reload the Git index about six times per checkpoint | Fixed, 13.0.1 | Next release | Final review of #985. Share the Git index within each admission phase and retain the final check before rename. |
| IX-22 | Periodic checkpoint capture can delay a standalone `code_execute` call while dismissals are reconciled under the activation lock | Open | Next release | Review of 13.0.1 at head. Reconcile dismissals after the lock is released, or bound the work done under it. Medium. |
| IX-23 | A busy activation lock skips the whole periodic checkpoint interval, so steady nested tool traffic can starve periodic snapshots | Open | Next release | Review of 13.0.1 at head. Retry within the interval instead of skipping it. Medium. |
| IX-24 | An older periodic checkpoint result can overwrite the health a newer manual checkpoint recorded on the same binding | Open | Next release | Review of 13.0.1 at head. Order health updates by checkpoint start, not by finish. Medium. |
| IX-25 | Checkpoint verification can leave a snapshot it already rejected at the active path until a later restore quarantines it | Open | Next release | Review of 13.0.1 at head. Quarantine the rejected snapshot at verification time. Low. |

## MCP surface (MCP)

| Id | Item | State | Lane | Evidence or next step |
|---|---|---|---|---|
| MCP-1 | SymForge skills (SEP-2640) do not reach Claude Code when telemetry is off | Next release | — | Measured 2026-12-04 with telemetry disabled. Claude Code 2.1.336 listed and invoked the installed Code Mode workflow once. The raw MCP control returned four skills. The client showed no namespaced native SymForge skill or observed `skills/list` request. The first `code_search` call included workflow guidance. See MCP-7 for the fallback. |
| MCP-8 | After an upgrade, harness guidance stays stale until someone runs symforge update | Released in 13.0.0 | release/llm-feedback | `10d81e37`. Session start checks the version stamp and refreshes only outdated managed guidance and skills. |
| MCP-7 | Deliver the same skills without relying on client feature flags | Released in 13.0.0 | release/llm-feedback | `65cd9518`. Init installs the served skill texts as filesystem skills, and the first `code_search` explains the workflows. |
| MCP-2 | Skill texts are stale: they recommend group_by "symbol" (does nothing), and omit completeness notices, limits (timeout, 64 calls, spill past 32k characters, rows per file), symforge_edit apply and if_match | Released in 13.0.0 | release/llm-feedback | `00089e3b`, `f2752bf2`. Skill texts and init guidance explain current Code Mode limits, notices and edit preconditions. |
| MCP-3 | Tasks never declared on the code surface; the existing index_folder task uses a 5-minute lifetime and 1 s polling | Released in 13.0.0 | release/llm-feedback | `6a0b1a41`, `5bcfbd7b`. The index-folder task was retired. The synchronous operation remains. |
| MCP-4 | No in-call confirmation for large edits or huge index roots | Released in 13.0.0 | release/llm-feedback | `999c3ac8`, `22581a81`. Large edits and index requests can ask for confirmation, including destructive edits whose previous scope cannot be measured. |
| MCP-5 | Skill names repeat the server name (symforge:symforge-code-mode) | Released in 13.0.0 | release/llm-feedback | `5c75bbf3`, `b5892c26`. The listing uses short skill names and retains legacy URI aliases. |
| MCP-6 | Unknown skill file returns -32002 to older clients instead of -32602 | Released in 13.0.0 | release/llm-feedback | `b41a57a8`. An unknown skill file returns invalid params on every supported protocol revision. |
| MCP-9 | A checkpoint in bound `MemoryOnly` placement reports `internal_failure` instead of `applied=false` with a reason | Fixed, 13.0.1 | Next release | Cover bound and absent placements in direct MCP and Code Mode. |
| MCP-10 | Guidance examples name calls the Code Mode surface cannot run | Fixed, 13.0.1 | Next release | Render examples for the active surface and execute a recommended follow-up in a test. |
| MCP-11 | A same-root `index_folder` refresh still trips the routing fence | Fixed, 13.0.1 | Next release | Compare project IDs after successful opens and cover both refresh and root-switch behavior. |
| MCP-12 | The `analyze_file_impact` example from `edit_plan` is refused by the default Code Mode policy | Open | — | Offer a read-only follow-up and verify it under the default policy. |
| MCP-13 | `what_changed` reports `total_paths: 1` with an empty `paths` list when the only change is an untracked document, and says nothing about why the path is omitted | Open | Next release | Dogfood of 13.0.0 on this repository. The count and the list must agree, or the result must name what it left out. |

## Operations (OPS)

| Id | Item | State | Lane | Evidence or next step |
|---|---|---|---|---|
| OPS-1 | The repo CLAUDE.md says rmcp 3.5.0 (vendored copy is 3.10.0) and its architecture section predates this plan | Released in 13.0.0 | release/llm-feedback | `f9bf3b87`, `f2752bf2`. `CLAUDE.md` records vendored rmcp 3.10.0 and the Code Mode architecture. |
| OPS-2 | Commit the hook findings report without private details | Released in 13.0.0 | release/llm-feedback | `59c2ab4e`. The hook findings report is committed under `docs/research/2026-12-01-claude-code-hook-findings/`. |
| OPS-3 | 738 MB of set-aside snapshots in the symforge repo's quarantine | Next release | — | Blocked: Operator policy refused a verified checkpoint. The read-only inventory on 2026-12-04 found seven complete pairs totaling 308,246,105 bytes. |
| OPS-4 | A superseded local branch from the earlier index-speed campaign | Parked | — | Owner approves deleting it |
| OPS-5 | Full gate, one pull request per batch with separate commits per lane | Released in 13.0.0 | release/llm-feedback | `8196a8f3`, `b3ebd686`, `125a2caa`, `3f59734c`. The PR carries the batch and CI follow-ups. `ci-fix-ledger.md` records the later failing batch run and local proof for the fixes. A complete gate on the current head remains unverified. |
| OPS-6 | Embed link fixtures assume Windows symlink creation is available | Open | — | On 2026-12-04 five existing fixtures failed at symlink creation with Windows error 1314. The standalone creation control reproduced the error. The fixture code is unchanged from main. |

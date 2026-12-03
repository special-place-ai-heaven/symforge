# Work ledger: findings of 2026-12-01

This ledger tracks every finding from the 2026-12-01 review of SymForge, from report to merge. It is the list to take work from. EverOS (project SYMFORGE) mirrors each state change as it happens; this file is the durable record and is updated in the same pull request as the work it describes.

## How to use it

| State | Meaning |
|---|---|
| Open | Found and agreed, nobody is working on it. |
| In flight | Taken out for coding. The Lane column names the branch or workflow that holds it. |
| In review | Built and tested on its branch, waiting for review fixes, the full gate or merge. |
| Done | Merged to main. The Evidence column names the test that proves it. |
| Parked | Waiting for an owner decision. The row says which decision. |
| Dropped | Not doing it. The row says why. |

- **Taking an item:** set it to In flight, fill in Lane, and save a `[SYMFORGE][…][STATE]` entry to EverOS naming the item id.
- **Finishing an item:** set it to In review when its branch has the code and passing tests, and to Done when the pull request merges. Record the proving test by name. Do not write commit hashes, PR numbers or CI states here; `scripts/campaign-state.ps1` reports those.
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
| LF-1 | search_text ignored the caller's max_per_file and limit; a hidden pass kept 10 rows per file and 20 files | In review | fix/llm-feedback-search | tests/codemode_search_completeness.rs search_text_rows_follow_the_script_caps_not_a_hidden_per_file_or_file_cap; tests/search_compaction.rs |
| LF-2 | Notices gave only a count of withheld files | In review | fix/llm-feedback-search | Reshaped by SC-3 and SC-6: notices list masked values per file |
| LF-3 | The completeness notice is glued to the script value in text output | In review | fix/llm-feedback-search | Notices also in the result _meta |
| LF-4 | No operation lists withheld files; search_files rows gave no reason | In review | fix/llm-feedback-search | Becomes the secret listing of SC-6 |
| LF-5 | group_by values other than count were silently ignored | In review | fix/llm-feedback-search | Now refused with the valid value named; revisit under FR-2 (accept and note instead) |
| LF-6 | find_references had no include_tests | In review | fix/llm-feedback-search | Default keeps tests; review fix names the exclusion when nothing survives |
| LF-7 | Ready (stale) named no cause in status | In review | fix/llm-feedback-health | Review findings being fixed in the round-2 workflow |
| LF-8 | No tool showed the git HEAD the index observed | In review | fix/llm-feedback-health | Review finding on the generation wording being fixed |
| LF-9 | Hook anchor hint repeated a location and never led with the definition | In review | fix/llm-feedback-health | — |
| LF-10 | The team export does not say which files it withheld | In flight | round-2 workflow on fix/llm-feedback-search | Report lists path and rule ids; metadata file carries only the count |

## Claude Code hooks (HK)

| Id | Item | State | Lane | Evidence or next step |
|---|---|---|---|---|
| HK-1 | After-edit hook used a 50 ms network limit; /impact never answered in time | In review | fix/llm-feedback-hooks | One per-workflow budget; long budgets only when init marks the hook as background |
| HK-2 | A timeout against a live daemon was logged as a missing or stale sidecar | In review | fix/llm-feedback-hooks | Timeouts named with endpoint and elapsed time |
| HK-3 | After-read hook failed most of the time on the symforge repo | In review | fix/llm-feedback-hooks | Not reproduced; most logged failures were status answers, not timeouts. Confirm after HK-10 |
| HK-4 | init wrote a 2 s before-tool hook that Claude Code turned into refused Reads; its hint never showed in served sessions | In review | fix/llm-feedback-hooks | Before-tool hook no longer installed; raised timeouts kept |
| HK-5 | Nothing steered shell searches of indexed source to the index | In review | fix/llm-feedback-hooks | Guidance names the code-mode call |
| HK-6 | Set-aside index snapshots piled up | In review | fix/llm-feedback-hooks | Keep the two newest |
| HK-7 | A checkout moving to a new commit discarded the snapshot | In review | fix/llm-feedback-hooks | Dedicated review of the trust change in flight |
| HK-8 | Hook log rows had no timestamps; files outside the session folder were answered from the wrong project | In review | fix/llm-feedback-hooks | — |
| HK-9 | Background hook delivery never observed in a real Claude Code run | In flight | hook round-2 workflow | Live check with claude -p and a scratch settings file, plain and code mode |
| HK-10 | /impact takes 2 to 20 s on a large repo because each call republishes under the write lock | In flight | hook round-2 workflow | Answer from already published data; pending answer within budget |
| HK-11 | Hooks fired outside any project log a no-sidecar row on every call | Open | — | — |

## Secrets (SC)

| Id | Item | State | Lane | Evidence or next step |
|---|---|---|---|---|
| SC-1 | Placeholders withheld whole files: bracketed redaction text, tag-style markers, dollar references, auth-header placeholders | In review | fix/llm-feedback-detector | src/knowledge/placeholder_form_tests.rs; census over 6 local repos: 616 files withheld before, all confirmed false alarms by the owner |
| SC-2 | Review found a placeholder glued to an opening quote lets the next literal through | In flight | round-2 workflow | Test-first fix with withheld control rows |
| SC-3 | Replace whole-file withholding with output masking; index and search every file | In flight | round-2 workflow | Same-length whole-value mask on every output path |
| SC-4 | Confidence tiers: provider formats and private keys always; random values only outside tests, fixtures, docs, examples and i18n; placeholders never | In flight | round-2 workflow | Shell defaults such as a dollar-brace NAME colon-dash default are judged by the default value like any other value: placeholder defaults pass, random-looking defaults are masked and listed |
| SC-5 | Edits over masked values: keep, replace, never write a mask to disk | In flight | round-2 workflow | Only partial or moved masks refused, with an exact instruction |
| SC-6 | Secret listing operation, WARNING headline in status and session start, warning ahead of any result with a masked value | In flight | round-2 workflow | — |
| SC-7 | Team export and anything committable carry only masked content | In flight | round-2 workflow | — |
| SC-8 | Parity with ripgrep: same secret locations, faster | In flight | feat/search-batch | `secret_detector_locations_match_ripgrep_on_synthetic_fixtures` covers the detector. Listing and speed acceptance remain after SC-3 to SC-6. |
| SC-9 | Security-review MCP skill built on the secret listing | Open | — | After SC-6 and MCP-1 |

## Friction audit: places SymForge blocks a model (FR)

| Id | Item | State | Lane | Evidence or next step |
|---|---|---|---|---|
| FR-1 | One failing call discards the whole code_execute script and every earlier result | Open | fix/llm-friction (queued) | src/codemode/runner.rs |
| FR-2 | Unknown argument names refuse the call instead of running and noting what was ignored | Open | fix/llm-friction (queued) | src/codemode/backend.rs decode_op_args |
| FR-3 | glob "*.rs" silently matches only root files | Open | fix/llm-friction (queued) | src/live_index/search.rs |
| FR-4 | Ambiguous get_symbol and symbol_context raise with an unranked path list | Open | fix/llm-friction (queued) | — |
| FR-5 | Not-found raises without near matches, and inconsistently across functions | Open | fix/llm-friction (queued) | — |
| FR-6 | Out-of-range numbers refused instead of capped with a note (context, limit, start_line 0) | Open | fix/llm-friction (queued) | — |
| FR-7 | Arguments outside their mode are refused although the handler ignores them | Open | fix/llm-friction (queued) | — |
| FR-8 | Code mode drops the notes that say a limit was cut | Open | fix/llm-friction (queued) | — |
| FR-9 | Output over 32k characters loses its readable form and points at a file | Open | fix/llm-friction (queued) | — |
| FR-10 | Index loading or empty fails the script as an internal failure | Open | fix/llm-friction (queued) | — |
| FR-11 | The 64 host-call cap discards everything collected | Open | fix/llm-friction (queued) | — |
| FR-12 | Calling a tool the surface does not expose gives a generic message | Open | fix/llm-friction (queued) | — |
| FR-13 | Error kind printed twice | Open | fix/llm-friction (queued) | — |
| FR-25 | Files indexed as metadata only (Cargo.lock) answer search_text with a silent empty even when the caller names the file; rg finds the line | In flight | feat/search-batch | `search_text_reads_only_an_explicit_admitted_lockfile` covers exact paths, caps, ordinary queries, and policy refusal. |
| FR-26 | When code rows exist, matching doc and test files are only mentioned in a note, not served; rg returns them all | In flight | feat/search-batch | `text_search_includes_documentation_and_tests_with_ripgrep_parity` checks mixed results, documentation-only results, and explicit test exclusion. |

## Index engine (IX)

| Id | Item | State | Lane | Evidence or next step |
|---|---|---|---|---|
| IX-1 | Every publication copies the whole index (about 30 sites in src/live_index/store.rs), even when nothing changed | In flight | hook round-2 workflow | Skip publications that change nothing. The imbl map conversion is dropped on the advisor's advice: the readers it rewrites are replaced by IX-2 |
| IX-2 | Choose today's best engine per layer | Open | — | Survey verdict: shared memory-mapped store with one writer for state, durability and sharing (LMDB through heed, SQLite WAL as the control); keep and fix trigram search and content-hash reuse; keep tree-sitter. Next: spike three backends behind CodeReadBackend and benchmark cold open, regex, edit commit, memory of four clients |
| IX-3 | A session is bound to one folder; other folders get 409 root_conflict | Open | — | Route by the path a request names |
| IX-4 | Worktrees of one repo never share an index | Open | — | Shared base per repository and commit, overlay per worktree |
| IX-5 | No record of what changed, who changed it and when | Open | — | Append-only, hash-chained change log with periodic snapshots |
| IX-6 | Parsed files are not stored by content, so unchanged files are parsed again | Open | — | Content-addressed parsed store keyed by git object id where possible |
| IX-7 | Answers do not all state their freshness against disk | Open | — | Zero stale answers served as current in an edit-and-query race |
| IX-8 | The snapshot holds full file contents; periodic checkpoint is off by default; a format change throws it away | Open | — | — |
| IX-9 | Code-mode processes should read one shared index with no daemon on the read path | Open | — | Question put to the engine survey |
| IX-10 | Tokens per task are not measured for changes | Open | — | Use research/token-benchmark before and after |
| IX-11 | Without a daemon, every symforge code run takes 7 to 13 s and about 450 MB before its first query, because each process rebuilds or decodes the whole index | Open | — | Target under 100 ms cold open; profile the phases of open_read_only first |
| IX-12 | Regex search_text never uses the trigram index and scans every file | In flight | feat/search-batch | `regex_trigram_candidates_preserve_results_and_narrow_scans` compares indexed and full-scan results. Measure the p50 target under 50 ms separately. |
| IX-13 | The base-plus-overlay view in src/live_index/view.rs is carried but found redundant by its own decision record | Open | — | Remove or repurpose as the per-process dirty-file patch |
| IX-14 | A map fix measured at 36 s to 69 ms sits on local branches and is not on main | Open | — | Check whether newer work superseded it; land or drop with evidence |
| IX-15 | Engine spike: every candidate on one benchmark, judged by code and measurement only | Open | — | Fixed-snapshot control, heed/LMDB, SQLite WAL, redb 5.x, fjall, Turso, own segments; text search: own trigram planner, xgrep-search, reflex-search, csearch-rs. Profile open_read_only and one publication first |
| IX-16 | Every capability reachable from code mode, then retire the separate 40-tool listing | Open | next build lane, after FR-1..FR-13 | Owner approved 2026-12-01: write code-mode functions for the 13 tools without one (health, checkpoint_now, explore, validate_file_syntax, review_knowledge, curate_knowledge, analyze_file_impact, index_folder, secret_remediate, ask, conventions, context_inventory, batch edits), then retire the separate listing. Sequential in one lane with the friction fixes |
| IX-17 | No baseline for tokens per task | Open | — | Owner approved 2026-12-01: pilot first (12 sessions, at most 36 USD), then the full run. Free scripted run on every pull request; paid three-arm run at each phase end. Blocked on a runner change: this machine has no API key and no headless subscription token, so the runner must accept a subscription token; the owner then creates one with claude setup-token |

## MCP surface (MCP)

| Id | Item | State | Lane | Evidence or next step |
|---|---|---|---|---|
| MCP-1 | SymForge skills (SEP-2640) do not reach Claude Code when telemetry is off | Open | — | Server matches the spec. Claude Code's docs say MCP skills need feature-flag fetching, which DISABLE_TELEMETRY turns off; confirm with /status or a debug log. The owner keeps telemetry off on purpose, so the skills must reach models another way: see MCP-7 |
| MCP-8 | After an upgrade, harness guidance stays stale until someone runs symforge update | Open | — | Owner: init owns the CLAUDE.md and AGENTS.md managed blocks. The session-start hook checks the block's version stamp and refreshes only SymForge-managed content (guidance block, skill files) so the next launch sees the change |
| MCP-7 | Deliver the same skills without relying on client feature flags | Open | — | One source of truth for the skill texts: served over MCP where the client allows it, written by init as filesystem skills (init already has an opt-in for one code-mode skill), and summarised in code_search output so a model learns the workflows from its first call |
| MCP-2 | Skill texts are stale: they recommend group_by "symbol" (does nothing), and omit completeness notices, limits (timeout, 64 calls, spill past 32k characters, rows per file), symforge_edit apply and if_match | Open | — | Same advice also in src/cli/init.rs guidance; update with this batch |
| MCP-3 | Tasks never declared on the code surface; the existing index_folder task uses a 5-minute lifetime and 1 s polling | Open | — | Declare on the code surface or remove; lifetime at least 1 h, polling 10 s |
| MCP-4 | No in-call confirmation for large edits or huge index roots | Open | — | MCP Elicitation as an extra check; never replaces the operator gate on secret dismissals |
| MCP-5 | Skill names repeat the server name (symforge:symforge-code-mode) | Open | — | Rename to code-mode, safe-refactor, triage-debug |
| MCP-6 | Unknown skill file returns -32002 to older clients instead of -32602 | Open | — | Map to invalid params for every revision |

## Operations (OPS)

| Id | Item | State | Lane | Evidence or next step |
|---|---|---|---|---|
| OPS-1 | The repo CLAUDE.md says rmcp 3.5.0 (vendored copy is 3.10.0) and its architecture section predates this plan | Open | — | Owner approved the update; lands with the batch |
| OPS-2 | Commit the hook findings report without private details | Open | — | Lands with the hook branch |
| OPS-3 | 738 MB of set-aside snapshots in the symforge repo's quarantine | Open | — | Clear after HK-6 merges |
| OPS-4 | A superseded local branch from the earlier index-speed campaign | Parked | — | Owner approves deleting it |
| OPS-5 | Full gate, one pull request per batch with separate commits per lane | Open | — | fmt, clippy (both cells), suite, bench smoke, release build, embed test |

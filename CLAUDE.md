# CLAUDE.md — SymForge

You are the architect — minimize your own token volume. Delegate all implementation through the orchestration skill's routing table (never type code yourself), label each delegation with its model, delegate broad codebase exploration to cheap read-only agents, verify evidence before accepting any lane's report, and get a fable-advisor review before reporting any deliverable done.

## Verification (symforge)
- Backend: `cargo fmt --check`, `cargo check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --lib --bins --tests -- --test-threads=1`, `cargo bench --bench observed_refresh_gate_v1 -- --test`, `cargo build --release`
- Embed cell clippy (CI `embed-build`; default-feature clippy cannot see embed-only modules): `cargo clippy --no-default-features --features embed,__test-internals --lib -- -D warnings`
- (as_of 2026-08-19, C7) the suite selects `--lib --bins --tests`, NOT `--all-targets`: the trailing libtest flag is forwarded to every selected binary and the criterion bench target (`observed_refresh_gate_v1`, harness = false) rejects `--test-threads`. The bench is smoked separately in criterion's `--test` mode (one pass per campaign).
- `npm/` only: `cd npm && npm test`
- Writing or deleting tests: follow [docs/testing.md](docs/testing.md).
- Mixed: run both before reporting success

**The default-feature gates cannot catch a feature-gated `cfg` mistake.** CI's
`embed-build` job runs `cargo test --no-default-features --features embed --lib --
--test-threads=1`, where the lib tests still compile but every
`#[cfg(feature = "server")]` module (`watcher`, `daemon`, `protocol`, `sidecar`,
`server`, `cli`, …) is absent. A `#[cfg(test)]` item whose only consumer lives behind
`server` is therefore an unused import there, and `-D warnings` fails the build — while
every default-feature gate above passes. Run that exact command before pushing
anything that adds a `#[cfg(test)]` helper. Found the slow way on 2026-08-12: green
locally and on the `rust` job, red on `embed-build`.

**But that gate only catches unused *imports*, not unused *items* (as_of
2026-08-23).** `src/lib.rs:4` carries
`#![cfg_attr(not(feature = "server"), allow(dead_code))]`, so under the embed cell
`dead_code` is blanket-allowed crate-wide. A non-`cfg(test)` item -- an ordinary
`pub(crate) fn` -- whose only caller lives in a `server`-gated module therefore
passes `embed-build` silently. `unused_imports` is a separate lint and stays armed,
which is why the import case above really does go red. Do not read a green embed
cell as proof that a newly server-only-consumed item is still reachable; it cannot
observe that. Measured on 2026-08-23 while landing seam 3a, whose
`latch_observer_gap` is exactly this shape.

When such a helper's consumer is server-only, gate it on
`#[cfg(all(test, feature = "server"))]`. The Feature 020 retirement census
understands cfg predicates: `all(..)` is test-only when any conjunct is, `any(..)`
only when every disjunct is, and `not(..)` never. An earlier amendment matched only a
literal `#[cfg(test)]`, which forced a stacked-attribute workaround; that is no longer
needed and the plain `all` form is the supported spelling.

### Long builds must not run through the Bash tool (as_of 2026-08-12)

The Bash tool's `timeout` maxes at **600000 ms**, and `run_in_background` is subject
to the same ceiling. A cold `cargo test --all-targets` here takes ~25 minutes, so it
is killed at 10 -- **mid-write**. That is not a lost result, it is a corrupted
`target/`: one kill produced `error[E0786]: found invalid metadata files`, the next a
rustc `internal compiler error: no type-dependent def for method call`, the next
`error[E0463]: can't find crate for symforge`. Each looks like a code failure and none
of them is one.

Run anything that can exceed ten minutes through Terminal Commander instead
(`run_and_watch`, then poll `command_status` by `job_id`). Its daemon owns the
process, so the job's lifetime is independent of the tool call. Interleaving feature
sets in one target dir (`--all-targets` then `--no-default-features --features embed`)
causes the same `E0786` without any kill; run them one at a time.

**Windows commit-limit corruption (as_of 2026-08-19).** Two suite builds died
mid-compile to `0xc000012d` (STATUS_COMMITMENT_LIMIT — virtual-memory commit
exhaustion) under default 16-way parallel rustc + linkers, corrupting emitted
artifacts (the E0786 cascade below, plus one rustc ICE and `only metadata stub
found for rlib dependency core/std` on the NEXT cold build). Cap build
parallelism with `-j 8` on this machine for heavy `cargo test`/`bench`/`build`
runs; the capped builds completed where the default died twice.

Recovery, cheapest first: delete `target/debug/incremental`; then
`cargo clean -p symforge`; then a full `cargo clean`. Do not diagnose a rustc ICE or a
missing-crate error as a code defect until the build directory is known clean.

### Windows build cache (disk)

- Artifacts: repo `.cargo/config.toml` sets `target-dir = "target"`, i.e. artifacts land **beside the checkout, on whatever drive the repo is on** (gitignored). The comment in that file and this line both used to say "on **E:**", which was only ever true while the checkout lived there; as_of 2026-08-12 the repo is on **C:** with no E: drive present, and `target/` had reached **180 GB** on C:. Do **not** pass `CARGO_TARGET_DIR=...` on the command line (older handoffs suggested `C:/symforge-target` — that filled **C:**).
- **Agent discipline**: OK to run full `cargo` gates locally; **clean up after yourself** — when you finish a heavy local session (`test --all-targets`, `build --release`), run `cargo clean` before ending so debug artifacts do not accumulate. If `target/debug` is already large before your gate, `cargo clean` first.

## CI Gates

- PR CI (as_of 2026-12-03) runs version sync and npm tests. Code changes also run
  `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, the Rust
  suite through nextest, and `cargo build --release`.
- In CI and Release (as_of 2026-12-04), jobs routed through the Linux runner plan get twice the timeout on GitHub-hosted Linux and keep their original timeout on self-hosted Linux.
- The former `rust` job was compile-dominated in measurements on 2026-08-05
  (~25 min wall, including ~3.5 min for tests). **Do not re-add the four-key
  `Swatinem/rust-cache` configuration** — it was tried and MEASURED SLOWER, then reverted. Warm
  restore: `rust` 24m57s -> 25m36s, `darwin-serve-port` 2m59s -> 4m13s,
  `embed-build` 2m43s -> 2m52s, `embed-musl` flat. Four jobs, all
  neutral-to-worse.
  **The measurement stands; the explanation originally written here did not.**
  It claimed archive I/O simply exceeds the compile it avoids. The action's own
  README says caches are capped at **10 GB repo-wide, and exceeding that evicts
  older entries** — and the reverted config used FOUR distinct `shared-key`s
  (`symforge-rust`, `-embed`, `-embed-musl`, `-darwin`). Four dependency caches
  for this dep tree plausibly blew that cap, so every run paid the save cost
  while often getting a miss. That fits the data better than the original claim.
  Also worth knowing before re-testing: rust-cache does **not** cache workspace
  crates (it prunes them and sets `CARGO_INCREMENTAL=0` itself), so it caches
  only dependencies — which here is the expensive part (25 tree-sitter C
  grammars, vendored libgit2 via cmake, bundled sqlite).
  **Untested and possibly viable:** a single shared-key across the ubuntu jobs,
  or `cache-targets: false` (registry only). Neither was measured.
- CI (as_of 2026-12-03) runs `clippy --all-targets` WITHOUT a preceding `cargo check`: clippy is a
  strict superset (same rustc checks, more lints, more targets) and cannot reuse
  a `cargo check` pass, so running both compiled the graph twice for one answer.
- `cargo build --release` is NOT droppable from PR CI: the tool-correctness
  harness runs `verify-tools.cjs --bin target/release/symforge`.
- **`ci.yml` push trigger is `branches: [main]` alongside `pull_request` (as_of
  2026-12-03).** Every merge to `main` gets a push CI run, so the
  `Validate pushed commit subjects` step (`conventional_commits.py
  check-push-range`) is armed. Feature branches get CI only through their PR
  (or `workflow_dispatch`); a branch pushed without a PR gets no CI run.

  History: before `aaab84e1` (2026-10-22) a tag-filter-only push trigger made
  push CI unreachable (0 push runs). `aaab84e1` armed it with `branches: ["**"]`,
  which ran the full CI twice per PR push — `push` (group `refs/heads/<branch>`)
  and `pull_request` (`refs/pull/<N>/merge`) never cancel each other. Narrowed to
  `[main]` on 2026-11-05 to drop that duplicate. A PR update should produce one
  CI run.
- The `Cancel run after failure` step requests cancellation of the whole run
  after a job step fails (as_of 2026-12-03). Add `ci-full` to the PR before
  triggering the run to skip cancellation and let eligible jobs finish. The
  condition reads the labels captured in the pull-request event.
- `serial-suite` and `performance-smoke` run on the schedule or on manual
  dispatch with `full_suite: true` (as_of 2026-12-03).
- Windows jobs always use GitHub-hosted runners (`windows-latest` in
  `execution/ci_plan.py`, as_of 2026-12-03).
- Full real-repo coupling calibration is operator-triggered with
  `SYMFORGE_CALIBRATION_REPOS`; standard CI must not depend on local paths.

## Merging PRs (release-please visibility — verified 2026-07-26)

Verified directly against `googleapis/release-please-action@v5` source
(`manifest.ts`, `github.ts`, `commit.ts`) and live CI logs on this repo
(`prepare-release` job). The previous guidance in this section was wrong and
had made several real, merged, CI-green `fix:` commits invisible to
release-please for a full day (stuck at 8.16.3).

**What release-please actually does:** its commit walker reads `main`'s
history backward from HEAD via GitHub's GraphQL `history` connection,
stopping the instant it reaches the SHA already recorded as the last release
for this package. Every commit it visits before that cutoff — merge commits
*and*, depending on git-graph shape, a merged branch's own inner commits —
becomes a parse candidate. For each candidate, it parses that commit's own
raw git message (subject + body as committed, not the PR description) and
`git log --no-merges` at the CI gate doesn't change what release-please
sees — that flag only governs `execution/conventional_commits.py`'s own
subject-format validation, a separate, unrelated check.

Two failure modes, both confirmed from real history on this repo:

- **Double-count (the original real bug):** GitHub's *default* `--merge`
  commit body is the PR title (already conventional here). release-please's
  parser splits a commit's message on any blank-line boundary where the next
  paragraph itself looks conventional, and counts that paragraph as an
  independent commit *attributed to the merge commit's own SHA*. If the
  underlying branch's own inner commit (same conventional message) is *also*
  swept into that release cycle's candidate window — which happens whenever
  the previous release boundary sits far enough back in history — you get
  the exact same changelog line twice, once per SHA. This really happened:
  8.16.2's CHANGELOG has duplicate "bind upserts to reviewed actions" and
  "reauthorize pending replay writes" entries (one via the merge commit,
  one via the inner commit).
- **Total invisibility (the regression the old guidance caused):**
  overriding the merge commit's *body* to non-conventional text
  (`--body "PR #<N>"`) while leaving the *subject* as GitHub's generic
  `Merge pull request #N from ...` means NEITHER the subject NOR the body is
  parseable. There is no other fallback. Once the underlying branch's inner
  commits also miss the candidate window (graph-shape dependent, and NOT
  reliable — it silently failed here), the whole PR contributes zero
  changelog entries and zero version bump, forever, with no error raised.
  This is what actually happened to PRs #470, #471, #472, #475.

**The fix — default to squash-merge, and ALWAYS pass an explicit safe body
(as_of 2026-08-17, measured on #582):**

```
gh pr merge <N> --squash --delete-branch --subject "<conventional PR title> (#<N>)" --body "<one short paragraph, no parentheses, no colon-bearing prose lines>"
```

`gh`'s default squash subject is the PR title + `(#N)`; this repo's own CI
(`.github/workflows/ci.yml` `conventional-commits` job) already enforces
that every PR title is conventional before merge, so the resulting squash
commit's subject is automatically valid. A squash commit has no second
parent and no reachable inner commits at all, so there is nothing left for
either failure mode above to act on — deterministically, not by graph-shape
luck. This does trade away per-commit granularity/bisectability inside a
single PR on `main`; the full inner-commit history remains visible on the
(closed) PR itself via the GitHub API/UI indefinitely.

**Why the explicit `--body` is mandatory, not hygiene:** gh's DEFAULT squash
BODY is the concatenated list of every inner commit message. release-please
parses the whole squash message, and any inner-body prose line shaped like
`word: text` starts a new conventional-parse unit — on #582 the line
`hook:PreTool is still ingress - PreToolUse ran and the process returned
Ok(())...` impersonated a header and its `Ok(())` broke the parser
(`unexpected token '(' at 287:4`). ONE parse error makes the ENTIRE squash
commit invisible: release-please reported "No user facing commits found",
the owed 10.6.1 release PR was never created, and the workflow's "Prove
that no release was owed" gate (correctly) went red. PR3's identical-shape
default body survived by luck, not by design. The changelog line for a
parsed-away commit is recoverable only by landing a new parseable `fix:`
commit that names it.

If a PR's inner-commit history must stay reachable on `main` (rare — e.g. a
deliberately staged multi-commit landing), use `--merge` but give the merge
commit's own SUBJECT the real conventional message (not just the body):

```
gh pr merge <N> --merge --delete-branch --subject "fix(scope): description (#<N>)" --body "PR #<N>"
```

This is parsed directly off the header with no split needed, so it's
reliable — but it does not fully eliminate the double-count risk above if
history later happens to also sweep in that PR's inner commits, so prefer
squash unless there's a specific reason not to.

Release PRs themselves stay `--merge` (the workflow's auto-merge). With
`skip-github-release: true`, release-please then aborts with "untagged,
merged release PRs outstanding" until this workflow creates the tag. The
"Prove that no release was owed" step must not treat that abort as a silent
parse-away: counting feat/fix since the *previous* tag blocks tagging.
That is how v10.2.0 never landed after #561 merged (as_of 2026-08-13).
If HEAD has already moved past the untagged release commit, create `vX.Y.Z`
at that merge SHA and label the PR `autorelease: tagged` — do not tag HEAD.
Helper: `execution/prove_release_owed.py`.

## Architecture

Rust MCP server for symbol-aware code navigation, repository knowledge, and editing. IX-16 retired the granular `tools/list` (as_of 2026-12-03). The default `code` profile and `SYMFORGE_SURFACE=full` advertise four tools (`code_search`, `code_execute`, `symforge_edit`, and `status`), pinned by `code_surface_advertises_four_tools_under_4800_bytes_and_gates_legacy_tools` in [`tests/codemode_mcp_surface.rs`](tests/codemode_mcp_surface.rs) and `surface_full_advertises_code_mode` in [`tests/surface_default.rs`](tests/surface_default.rs). The `full` compatibility profile still accepts granular calls by name. The profile tests in [`src/protocol/surface_probe.rs`](src/protocol/surface_probe.rs) pin `core` at 13 tools, `compact` at three, and `meta` at one. `SYMFORGE_TOOLS` advertises only the selected tools and authorizes nested writes only when both `code_execute` and the operation are allowed. The internal router and client permission registry retain 44 names, pinned by `all_expected_tools_are_registered` and `no_unexpected_tools_registered` in [`tests/conformance.rs`](tests/conformance.rs) and `test_client_allow_lists_match_registered_tool_surface` in [`src/cli/init.rs`](src/cli/init.rs). Resources, prompts, and skills are first-class protocol surfaces.

Protocol (as_of 2026-12-03, spec 025) uses vendored rmcp 3.10.0, as pinned in `Cargo.lock`, to serve MCP 2026-07-28 alongside every legacy revision; the advertised set is a frozen allow-list in `supported_protocol_versions()` (`src/protocol/mod.rs`) — extend deliberately, never let a dependency bump widen it. rmcp is vendored with a lifecycle patch (`vendor/rmcp/SYMFORGE-PATCH.md`: discover-then-initialize sessions no longer demand per-request `_meta`), and because `[patch]` is ignored by crates.io installs, `cargo install symforge` keeps that bug until upstream ships the fix. Static list surfaces carry SEP-2549 cache hints (1h, `Public`); `resources/read` is pinned `ttl_ms=0`/`Private` (INV-4). **Mixed-surface deployment warning (FR-311c)**: `CacheScope::Public` on `tools/list` assumes ONE surface configuration per HTTP origin — operators serving different profiles or allow-lists under one HTTP origin must use separate public caches so clients receive the tools for their connection. Legacy roots binding (`bind_workspace_from_client_roots`) is on a deletion clock: when rmcp removes the deprecated Roots API (`Peer::list_roots`), that function is deleted and clients are directed to `index_folder`.

Key source files:
- `src/protocol/tools.rs` — Tool handlers, input structs, tests
- `src/protocol/read_gate.rs` — The single admission gate for raw-disk content
  reads. Every lane that reopens a file from disk (rather than serving bytes
  already in the in-memory index) routes through `admit_disk_read`, which owns
  the read and returns the buffer only on a permit verdict.
- `src/protocol/repeat.rs` — Feature 032 repeat-call notice (as_of 2026-09-02): the
  `call_tool` seam fingerprints five index-determined read tools (`search_symbols`,
  `search_text`, `get_repo_map`, `find_references`, `find_dependents`) and, on the 3rd
  identical serve in one stdio session with typed project evidence AND a rendered-body
  digest equal across the run, appends the contract text plus `_meta["symforge/repeat_notice"]`.
  The HTTP `/mcp` lane is stateless by construction (`mcp_http.rs` pins
  `legacy_session_mode == false`) and never accumulates; any incarnation change
  (daemon reconnect, degraded flip, local reload) clears the tracker. Contract:
  `specs/032-repeat-call-breaker/contracts/repeat-notice.md`.
  **The notice text is retrospective only — do not re-add a forward claim.** An
  earlier revision ended with "the result cannot differ until the index changes",
  which is unobservable in principle: `search_text`'s zero-hit untracked sweep and
  `find_references`'s disk fallback render from state the index never publishes, so
  the next serve really can differ with no publication in between. Withholding the
  notice on those lanes (review round 2) preserved the sentence and cost the feature
  its primary case, an agent looping on a query that finds nothing. Round 3 deleted
  the sentence instead and bumped `contract_version` to 2. The rendered-body digest,
  not any eligibility rule, is what keeps this honest: a serve whose bytes differ
  restarts the run. See the contract's "Why there is no unfenced input bullet".
  **The closing sentence must not prescribe a remedy either** (round 4). Telling the
  agent to change project state nudged it, from a read-only condition, toward creating
  what it had failed to find; telling it to change the request is wrong inside the
  watcher publication window, where three identical serves off one bundle mean the edit
  simply has not been published yet and retrying the SAME request shortly is correct.
  No prescription is right on both lanes, so the notice reports and stops.
  **Reach limit worth knowing**: the feature is inert on the compact surface —
  `enforce_compact_surface` rejects every tool outside `COMPACT_TOOL_NAMES` before the
  repeat key is minted, and none of `symforge`/`symforge_edit`/`status` is eligible, so
  `SYMFORGE_SURFACE=compact` never emits a notice.
- `src/protocol/format.rs` — Output formatters
- `src/daemon.rs` — Daemon proxy with backward-compat aliases
- `src/cli/init.rs` — Tool name list for client init
- `src/live_index/query.rs` — Index query functions
- `src/protocol/resources.rs` — MCP resource handlers
- `src/protocol/prompts.rs` — MCP prompt handlers
- `src/protocol/result_status.rs` — Machine-readable outcome metadata

## Reporting invariant (as_of 2026-08-07 — binding)

**A component may not report success for an operation whose completion it did
not observe.** Not "attempted", not "usually works", not "the code path that
does it was called" — observed.

This is not style. Six defects fixed on 2026-08-06 were one defect wearing
different clothes, and every one of them shipped green:

- `stop_incompatible_recorded_daemon_at` deleted a live daemon's port/pid
  records on every branch — including the ones where the safety gate *refuses*
  to terminate and where `terminate_process` fails. The survivor kept serving
  its own index, undiscoverable and unstoppable.
- Both re-parse loops did `let _ = admit_and_index_single_path(...)`, discarding
  a result that can be `Skipped`/`ReadError`/`NotFound`, then asserted in a
  comment that those files "were re-parsed above, so they are correctly not
  mismatches".
- `format_search_envelope` collapsed to the compact `Trust:` banner on a *string
  comparison* against `"current index"` that every code-navigation caller passed
  as a literal — asserting currency it never measured.
- `index_folder(add:true)` advertised a `project_name` that no selector could
  resolve.

The recurring shape: **the thing that reports is not the thing that knows.** A
caller that discards a return value, a formatter handed a literal instead of a
measurement, a cleanup that runs on the refusal branches too — each produces a
confident answer with nothing behind it. None of these are caught by tests that
assert on the reported value, because the reported value is exactly what is
wrong.

When adding any status line, banner, envelope, or success return, answer in the
PR: *what did this observe, and what does it emit when the observation fails?*
If the answer is "it cannot fail", that is the claim under review.

symforge's product is being trustworthy about what it knows. A wrong answer is
recoverable; a confidently wrong answer is not.

## Tool Consolidation Pattern

When moving a granular tool into Code Mode:

1. Register the Python function signature and result shape with `code_search`.
2. Reuse the handler and preserve project routing, admission, and mutation safeguards.
3. Keep the compatibility handler and its registration while legacy direct calls need it. When retiring a registration, update `SYMFORGE_TOOL_NAMES` and any supported daemon aliases.
4. Update routing guidance and add a test that calls the function through `code_execute`.
5. Check the advertised tool names and schema budget with the surface tests.

<!-- SPECKIT START -->
For additional context about technologies to be used, project structure,
shell commands, and other important information, read the current plan
at specs/032-repeat-call-breaker/plan.md
<!-- SPECKIT END -->

## Documentation hygiene (as_of 2026-07-13 — binding)

This file is the ONLY live-truth document in this repo; volatile claims carry an
`as_of` stamp. Doc map (enforced by user-level hooks — new .md files prompt the owner):

- `CLAUDE.md` — live state + rules. UPDATE it when a change falsifies a claim here.
- `specs/NNN-*/` — feature lifecycle (spec-kit), if used.
- `docs/solutions/` — compounded learnings (`/ce-compound` files them).
- `docs/reviews/` — review findings and RED/GREEN receipt records for a feature
  campaign. Written once, then append-only; cite them, do not rewrite their history.
- `docs/archive/` — historical; never trust, never update, only append moves.
- Other docs are legacy pending triage — verify against code before believing them.
- Durable decisions/lessons go to EverOS (`memory_add`, `project=SYMFORGE`, content prefix
  `[SYMFORGE][<AGENT>][<ID>][<TYPE>][<STATUS>]`); search them with `memory_search` at task start.

### README.md and AGENTS.md are pinned by a test (as_of 2026-08-07 — binding)

`repair_lifecycle_retirement_contract_documents_checkpoint_snapshot_workflow`
(`tests/conformance.rs`) reads `AGENTS.md` and `README.md`, joins them, and asserts
that seven exact phrases appear across the pair:

```
`repair_index` is intentionally retired
`get_index_run` and `cancel_index_run` remain retired
`checkpoint_now(verify_after_write=true)`
`health` or `health_compact`
`index_folder` reset
`.symforge/quarantine/index-snapshots/`
No durable run IDs are exposed
```

The test does not care WHICH of the two files carries a phrase, only that the joined
text contains it. So moving a sentence between them is safe; deleting it is not, and
neither is paraphrasing it.

**Before restructuring either file, grep `tests/` for it.** This is not discoverable
from the documents themselves — nothing in either file says it is load-bearing. The
2026-08-07 README rewrite folded the Recovery section into Configuration and dropped
"No durable run IDs are exposed", which lived only in the README; six of the seven
phrases survived in `AGENTS.md`. CI went red 25 minutes later, on `main`.

A docs edit is a code change when a test reads the docs. Run the suite, or at minimum
replicate the assertion — the check is pure string containment and takes seconds.

### CI workflows are pinned by a test too (as_of 2026-08-22 — binding)

`tests/preventive_runtime_dark_v11.rs` carries `WORKFLOW_FINGERPRINTS`, a
whole-file `<fnv1a-64>:<bytes>` seal over **`.github/workflows/ci.yml` and
`.github/workflows/release.yml`**. Any byte of either workflow moving fails the
suite. The file states its own purpose: *"no workflow byte may change without a
human revisiting the judgement that no gate builds doctests."* It is a change
detector, not a security boundary — FNV-1a is not collision-resistant and
whoever edits a workflow can edit the pin. What it buys is that the edit is
never silent.

**So every CI workflow edit is a two-file change**: the workflow, and its
fingerprint in the same commit. Nothing in either workflow file says it is
load-bearing; the only thing that tells you is a red `rust` job. PR #612 — a
four-line `concurrency:` block — went red on exactly this before anyone noticed
the seal existed.

Recompute is arithmetic, not judgement: FNV-1a-64 over the LF-normalized file,
`:` , then the normalized byte length. The `rust` job is the observing authority;
a pin refreshed any other way is plausible rather than verified. Same-file
neighbours `CARGO_LINES` pin the occurrence count of each cargo invocation, so
adding, rewording, or duplicating a cargo gate needs that reconciled too — and
reconciled deliberately, never by loosening the pin.

This is the same trap as the README/AGENTS.md phrase pinning above, in different
clothes: **a workflow edit is a code change when a test reads the workflow.**
Before touching either workflow, grep `tests/` for its filename.

### Never hand-write volatile state (binding, as_of 2026-08-05)

Handover and campaign docs rot because volatile facts get TYPED into them. Reading
`specs/024-optimization-backlog/HANDOVER-2026-08-04.md` one day after it was written
turned up three already-stale claims: `origin/main is at 506fe30` (it was `78adcf3`),
`aap-embedder-reverse-asks.md is UNCOMMITTED` (it had landed), and a worktree list
that was true only at the moment of writing.

Those are not documentation failures. They are facts that should never have been
typed by hand. So:

- **Do not write these into any doc**: git SHAs, branch/worktree lists, "X is
  uncommitted", open PR numbers or their CI state, the current version.
- **Generate them instead**: `pwsh scripts/campaign-state.ps1` (add `-Json` for a
  machine-readable bootstrap). It reads git, `gh`, and `Cargo.toml` on
  `origin/main`, and filters untracked files that are byte-identical to `main` —
  stale-branch noise that otherwise reads as pending work.
- **Docs keep the durable half**: protocol, task roster, measurements with their
  method, gotchas, decisions. Cite the command for anything that moves.

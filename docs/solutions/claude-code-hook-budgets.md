# Claude Code hook time budgets

`symforge hook` adds context to Claude Code tool calls. It never refuses a call
and must not slow one down, so every run has a fixed network budget
(`network_budget` in `src/cli/hook.rs`):

`symforge init` writes one PostToolUse entry for `Read|Edit|Write|Grep` that
runs `hook --background` with `"async": true`, and plain entries for
SessionStart and UserPromptSubmit.

| Workflow | Without `--background` | With `--background` |
|---|---|---|
| Read, Grep | 300 ms | 1 s |
| After Edit/Write (impact) | 300 ms | 8 s |
| SessionStart, UserPromptSubmit | 500 ms | 500 ms |

## Session start on a cold start

Claude Code starts the SessionStart hook beside the MCP server of the same
session, so on a cold start the hook used to find no server and the first
session got no repo map. Before its 500 ms budget starts, the session-start
hook now waits up to 2 s (`wait_for_starting_server` in `src/cli/hook.rs`),
checking every 100 ms, until a session descriptor for the folder exists or
the daemon serves the folder or the project enclosing it. Measured on a
debug build with a fresh 5-file repository and no daemon running: the
descriptor appeared after 0.4-1.2 s, and the hook answered with the map in
0.4-0.6 s. Limit: in a folder no SymForge server will ever serve, each
session start pays the whole 2 s wait, which stays inside the 5 s entry
timeout `symforge init` writes. The same holds without the daemon
(`SYMFORGE_NO_DAEMON=1`) for a session started in a subfolder of a
repository: the server records the root it finds by walking up to `.git`,
while the descriptor lookup matches the session folder exactly, so the hook
waits the full 2 s and still gets no map. A server still indexing answers
with the indexing notice, not the map.

When the hook slept at least once in this wait, its `repo-start` adoption
row carries `waited_ms=N`, the time spent in the wait. Its `elapsed_ms`
counts only the request that followed. A row without `waited_ms` means the
server answered on the first check.

## How a budget is split

- When the hook has to ask the daemon which project holds a file, that
  lookup comes first. For a file outside the session folder the lookup is the
  only way to route, so it may use the whole budget. For a file in a checkout
  nested inside the session folder, the session's own sidecar can still
  answer, so the lookup gets at most a quarter of the budget.
- The first request to a plain sidecar gets half of the time that is left
  when it is sent. The other half is kept for the daemon fallback.
- A request that could not be sent because no time was left is recorded as
  `budget_spent_before_request`, never as `timeout`. A `timeout` row always
  means a request was sent and its deadline passed.
- `daemon_list_unusable` means the daemon project list could not be used:
  it did not answer in time, answered with an error status, or answered with a
  list the hook could not read.

## Rows when no server answers

When the hook finds no sidecar for the folder and the daemon gives it no
session, it records one `sidecar_port_missing` row per Claude Code session,
not one per call. Hooks fired from a folder that is no SymForge project hit
this path on every call. The session id is claimed with a marker file under
`hook-missing-server/` in the control-state folder; markers older than a day
are removed. A call without a usable session id, or one whose marker cannot
be written, still records its row. A folder the daemon does not list records
nothing.

## Known limit of `--background`

The `--background` budgets (1 s for a read, 8 s after an edit) are safe only
because Claude Code runs an entry marked `"async": true` without waiting for
it. A Claude Code build that does not support async hooks ignores the key and
runs `hook --background` in the foreground, so a tool call can wait up to the
budget (the entry timeout is 10 s).

Async hooks are present in Claude Code 2.1.23 and later: that is the earliest
release whose changelog mentions them. The changelog has no entry for the
release that added them, so earlier 2.1.x builds may also support them. The
hook cannot detect this itself. Use `symforge init` with Claude Code 2.1.23 or
newer; on an older build, edit the PostToolUse entry to drop `--background`,
which gives every workflow it runs the 300 ms budget.

## How the daemon answers `/impact` inside the budget

The hook sends the time it has left, minus 25 ms for the answer to travel
back, as `budget_ms` on every `/impact` request (`with_impact_budget` in
`src/cli/hook.rs`). Without the parameter the daemon uses 250 ms; it never
waits more than 10 s.

The daemon (`impact_hook_text` in `src/sidecar/handlers.rs`) reads the file
once, on a blocking thread, and compares its hash with the published copy. It
takes no impact lock and publishes nothing itself on this path. A file over
the 100 MB per-file ceiling, or a file the index keeps as metadata only at the
same size, is not read at all; the answer comes from its size and the
admission tier (`observe_disk` in
`src/index_lifecycle/guidance/file_impact.rs`).

In the daemon, `/impact` runs under its own request governor, not the one MCP
tool calls share, so hook requests waiting for a publication never hold a
permit an MCP tool call needs.

- The bytes are already published: it diffs the copy the publication kept
  from before the edit against the published copy and answers at once. A bad
  path is refused with 400 before any of this.
- The bytes are not published yet: it starts the same single-file admission
  the watcher runs (a second admission of the same bytes is a no-op) and waits
  for the next publication, signalled by `subscribe_publications` on the
  index, until the budget runs out.
- The budget ran out: it answers 202 with an empty body. The hook records
  `reason=impact_pending` with `elapsed_ms` and adds no context. Every hook
  request carries the Claude Code session id (`hook_session`), and the daemon
  keeps the path and the hash it read under that session id and the project
  root (at most 32 entries, 10 minutes each). A request without a session id
  keeps nothing. The next hook answer for the same Claude Code session and
  project (outline, impact, symbol context or prompt context) whose index has
  published those bytes starts with `Impact of your edit to <path>: ...`,
  once. Other sessions on the same checkout never see it.
- One answer claims a note before rendering it, so two hook answers running at
  the same time cannot both carry it. A note whose bytes are not published yet
  goes back on the list unless a newer edit to that file replaced it or an
  `/impact` answer for that same file went out meanwhile. Answers for other
  files do not affect it.
- A note is dropped, not shown, when the copy from before the edit is gone by
  the time its bytes are published (another `analyze_file_impact` call or
  another session's hook took it, or a reset cleared it). Without that copy the
  change cannot be shown, and the note must not claim the file is unchanged.
- Health shows how many post-edit answers were pending
  (`Post-edit impact: routed N, pending M (no impact shown yet)`); those rows
  are part of the routed count.
- A note leaves the list when an answer carries it, not when the hook reads
  that answer. If that answer reaches the hook after its deadline, the hook
  drops it and the note is lost; nothing retries it. A degraded index still
  puts its staleness marker first, above any note.

The MCP `analyze_file_impact` tool keeps its own path: it re-reads the file
and publishes it under the impact lock, so it answers whether or not the
watcher has caught up.

## Re-reading an unchanged file publishes nothing

A watcher event or an impact request for a file whose bytes, stamp and catalog
entry did not change returns the current publication without copying the
index (`publish_hash_skip_at_generation` in `src/live_index/store.rs`).
Scout entries are compared without their absolute path spelling: the cold
load records `\?\C:\...\src\x.rs` while the watcher and the hook pass
`C:\...\src/x.rs`, and treating those as different made every such event on
Windows publish a full new generation.

Measured on a synthetic index of 2,000 files and 60,000 symbols (debug build,
`hook_impact_latency_on_a_large_index`, run with `--ignored --nocapture`):

| Case | Before | After |
|---|---|---|
| Re-admitting an unchanged file | 26-68 ms | 3.7-6.5 ms |
| Hook `/impact`, unchanged file | 24-30 ms | 1.7-2.9 ms |
| Hook `/impact`, edit already published | 26-45 ms | 2.5-4.8 ms |
| Hook `/impact`, edit not yet published | 71-87 ms | 71-140 ms |

The last row is a real publication, which the hook now waits for only up to
its budget. The synthetic index has no documentation files, so it does not
show the knowledge rebuild that made each needless publication take seconds
on a real repository.

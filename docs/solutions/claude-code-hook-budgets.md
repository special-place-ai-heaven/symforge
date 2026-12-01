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

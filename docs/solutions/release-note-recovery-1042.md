# Release-note recovery for PR #1042 (2026-12-18)

PR #1042 was merged at `4b5af2dc` with a plain merge subject
`Merge pull request #1042 from …` and no conventional-commit header line.
Its branch merge `fc411136` (`Merge remote-tracking branch 'origin/main' into …`)
also carried only a prose body. release-please v17.6.0 walks `main` backward
from HEAD and stops at the last release SHA, parsing each visited commit's own
raw message. Release run 50253345241 logged "commit could not be parsed" for
both `4b5af2dc` and `fc411136`, then "commits: 0".

The five user-facing fixes owed since `v13.1.12` were older than the release
commit `65f3ffb8`, so they were outside release-please's window and never
became release candidates:

- `fix(codemode): reuse and coalesce standalone checkout opens` (5bb2cbb9)
- `fix(codemode): detect same-size same-mtime checkout edits and refresh before reuse` (606c2e6b)
- `fix: release checkout flight leader failures and order scan starts` (da459561)
- `fix(codemode): keep checkout reads unverified during concurrent saves` (587c2098)
- `fix(codemode): retry stale reads with refreshed checkout index (#1025)` (e0643dcf)

## Recovery

The commit that adds this file carries the subject plus all five fixes as
conventional paragraphs, so release-please lists them in the next release.
This is the recovery the repo's `CLAUDE.md` describes for a parsed-away
commit.

## Prevention

Merge PRs with the squash command in `CLAUDE.md` ("Merging PRs"), with an
explicit conventional subject and a short safe body that has no colon-bearing
prose lines. A plain `--merge` with the default subject hides every commit in
the PR from the changelog. If `--merge` must be used, give the merge commit's
own subject the conventional message.

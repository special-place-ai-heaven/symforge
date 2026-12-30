# Writing tests

Keep a test only if it fails when a user-visible contract, a security property,
a real past regression, or a critical flow breaks.

## Assert behavior, not internals

- Call the boundary a user or client uses (CLI, MCP/code-mode tool, embed API,
  hook, or the file on disk) and assert what that caller observes.
- Do not pin private helpers, call order, internal fields, or source text.
- A refactor that preserves observable results must still pass. A wrong result
  or a missing or doubled effect must fail.
- Do not test that a struct stores the fields the test just assigned, or that a
  value can be constructed or cloned.

## Mocks and fakes

- Use a mock only if it behaves like production at the boundary under test.
- Do not let the fake supply the answer the test claims to verify.
- Prefer a temp directory, a real index, or the real handler.

## What is worth a test

- Keep contracts, security checks, real regressions, and critical flows.
- Drop exact duplicates, tautologies, and tests of internal or demo tooling.
- Do not delete a test only because it is slow or flaky.
- Do not drop a CI job, shard, or check to remove tests.

## Property tests

Use `proptest` when the rule is "for every input of this shape", especially
parsers, extractors, and indexing: round trips, no panics, byte ranges inside
the file, and incremental index equal to a rebuild. Keep a concrete example
when one input states the contract or reproduces a past bug.

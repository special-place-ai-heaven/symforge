# Writing tests

Delete a test only when it cannot fail: it has no assertion, it asserts values
the test itself just assigned, or the compiler already enforces it. Also delete
an exact duplicate, or a test that discards its result.

Do not delete a test of a security property, of login, of auth, or of payment.
Keep a test that is the only cover for a contract or a past bug, even if that
test has never failed. A second reviewer argues to keep each test before it is deleted.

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

- Delete a test only when it cannot fail (no assertion, it asserts values the
  test itself just assigned, or the compiler already enforces it), when it is
  an exact duplicate, or when it discards its result.
- Do not delete a test of a security property, of login, of auth, or of payment.
- Keep a test that is the only cover for a contract or a past bug, even if that
  test has never failed.
- A second reviewer argues to keep each test before it is deleted.
- Do not delete a test only because it is slow or flaky.
- Do not drop a CI job, shard, or check to remove tests.

## Property tests

Use `proptest` when the rule is "for every input of this shape", especially
parsers, extractors, and indexing: round trips, no panics, byte ranges inside
the file, and incremental index equal to a rebuild. Keep a concrete example
when one input states the contract or reproduces a past bug.

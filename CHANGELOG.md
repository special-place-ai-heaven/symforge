# Changelog

<!--
  MAINTAINED BY HAND -- DO NOT DELETE.
  This block lives in the changelog preamble (above the first `## [x.y.z]`
  version entry) on purpose. release-please prepends each new release entry
  *below* this preamble and never rewrites text above the first version
  header, so this section persists across automated regenerations. Keep its
  heading non-version-shaped (no `## [x.y.z](...)` form) so release-please
  does not treat it as a release block. When the `embed` facade surface
  changes, update this section in the same PR as the code change.
-->

## Embedder API (`embed`) changes

The `symforge::embed::*` re-export facade is the SOLE semver-public coupling
surface for library embedders (e.g. AAP). Anything reachable through
`symforge::embed` is a public API promise; anything else in the crate is
internal and may change without notice.

**Semver policy:** a breaking change to ANY `symforge::embed::*` name --
removal, rename, signature change, or an incompatible change to a re-exported
type -- is a MAJOR version bump. Additive changes (new re-exports) are MINOR.

This log tracks only changes to the `embed` facade itself, so embedders can
see at a glance what moved in their public coupling surface. General release
notes remain in the per-version entries below.

Additive handle methods on `EmbeddedSourceHandle` after the v11.2.0 type
atoms landed: `index_census` returns `IndexCensus` / `CensusFile` from one
publication generation; infallible `index_progress` returns `IndexProgress`
(`files_discovered`, `files_parsed`, `symbols_found`); `search_knowledge`
accepts `KnowledgeSearchRequest` and returns `KnowledgeSearchResult`.

`ReplayStore::reserve_with_lease` stores an expiry on a `not_started` row and lets one later caller take that row over after the expiry. `reserve` still stores no expiry, so those rows stay put. Takeover is `ReserveOutcome::Acquired` with `OwnerLease::took_over` true. `lease_remaining` is the time left on a live `not_started` or `started` lease. An expired `started` row is reported as `Uncertain` through `ReplayRecord::uncertain_since` and is not taken over. `parity::API_VERSION` stays 1; no query variant changed.

Embedders keep their own response bytes and check them with `ReplayOutcome::response_digest`. SymForge stores the digest only.

`ReplayOutcome::from_embedder_digest` records an embedder-supplied response length and SHA-256 without reading the response body; the embedder owns that secret scan and may complete responses larger than 64 KiB. `from_response_and_post_image` still scans and caps at 64 KiB. `reserve` is deprecated in favour of `reserve_with_lease` (unleased `not_started` rows never expire). `mark_started` refuses an already-expired leased reservation; `mark_started_with_lease` arms a fresh started lease. Lock contention past the busy wait is `ReplayError::Busy`. `tokio` `test-util` is a dev-dependency only. `AtomicU64::try_update` replaces deprecated `fetch_update` on the staged handoff path.

`QuerySymbol` exposes attached doc-comment byte ranges (`doc_byte_start` / `doc_byte_end`). `QuerySymbolChange` exposes `before_signature` / `after_signature` for old-side and new-side first-line signatures. `HostStatus` gains optional typed `index_failure` (`HostIndexFailureCause` + path) when status observes a blocked publication or a failed/partial census file.

`CensusFile` gains `reference_count` and `parse_status` (`CensusParseStatus`). `IndexCensus` gains `snapshot_verify` (`CensusVerifyPhase`). Both structs were already `non_exhaustive`.

`ReplayStore::renew_lease` extends a live `not_started` or `started` lease via a CAS on token, generation, state, and `lease_expires_at > now` without reviving expired leases or bumping `generation`. `DetectImpactRequest::paths` accepts an optional explicit list of repository paths to seed blast-radius analysis without a git branch or time range, refusing paths outside the source root. `QueryRequest::FileImpact` is documented as the supported single-file re-admission path (`O(1)` file parse and synchronous publication swap leaving `index_census` and queries consistent without a whole-worktree `request_refresh`). `ProcessIndexRuntime::open_embedded_source` documents the process-wide single-open-per-canonical-root invariant (`SourceRefusalKind::SelectionUnavailable` on a second open).

AAP S14-S16 add opt-in refresh-safe snapshot reads for Graph, File, SymbolSearch, and References via `EmbeddedSourceHandle::query_allowing_refresh`; the claim keeps the prior publication identity and reports `Refreshing`. Strict `query` remains Current-only, and mutating/mixed-disk variants are refused before freshening. `change_version` plus blocking `wait_for_change` provide lossless phase/publication event waits. `begin_graph_publication_lease` pins one Graph snapshot across pages for at most 30 seconds; no more than eight leases are live per source, and expired leases return `GraphPublicationLeaseExpired`.

`SourceRefusal::detail` and `parity::QueryRefusal::detail` return the global Git configuration problem that blocks a source, when it is known, and `None` otherwise. The `Display` text of `SourceRefusal` ends with that detail when there is one. `QueryRefusal::message`, its `Display` text, the refusal kinds and the retry advice are unchanged. `parity::API_VERSION` stays 1.

## [13.5.1](https://github.com/special-place-ai-heaven/symforge/compare/v13.5.0...v13.5.1) (2027-01-02)


### Bug Fixes

* keep secrets on their own line and name callers that cannot be tied ([#1220](https://github.com/special-place-ai-heaven/symforge/issues/1220)) ([e3acb6f](https://github.com/special-place-ai-heaven/symforge/commit/e3acb6f777f1e72c84056b3fe0ae45a5ad0786b2))

## [13.5.0](https://github.com/special-place-ai-heaven/symforge/compare/v13.4.1...v13.5.0) (2027-01-02)


### Features

* find tracked files, approve prompts beforehand, clean up after updates ([#1217](https://github.com/special-place-ai-heaven/symforge/issues/1217)) ([92b0ce7](https://github.com/special-place-ai-heaven/symforge/commit/92b0ce7f48319d7e22e8a90c120b65f7b9598f28))


### Bug Fixes

* steadier edits, honest project states and a catching-up note everywhere ([#1218](https://github.com/special-place-ai-heaven/symforge/issues/1218)) ([a228358](https://github.com/special-place-ai-heaven/symforge/commit/a2283584db91165abd3c49011ab6130500d584e0))
* **watcher:** say while changed files are not yet published ([#1214](https://github.com/special-place-ai-heaven/symforge/issues/1214)) ([6576a96](https://github.com/special-place-ai-heaven/symforge/commit/6576a9600060b608b39512851009144b30f58b01))

## [13.4.1](https://github.com/special-place-ai-heaven/symforge/compare/v13.4.0...v13.4.1) (2027-01-02)


### Bug Fixes

* **rename:** leave library calls that share the name alone ([#1212](https://github.com/special-place-ai-heaven/symforge/issues/1212)) ([101ce52](https://github.com/special-place-ai-heaven/symforge/commit/101ce52a54d1ec5983aa1a0384528f206bf1ffd1))

## [13.4.0](https://github.com/special-place-ai-heaven/symforge/compare/v13.3.5...v13.4.0) (2027-01-02)


### Features

* **update:** keep open sessions working through an update ([#1208](https://github.com/special-place-ai-heaven/symforge/issues/1208)) ([4f76c4f](https://github.com/special-place-ai-heaven/symforge/commit/4f76c4fd6b2539f9532c03485ba74cee6e498f0f))

## [13.3.5](https://github.com/special-place-ai-heaven/symforge/compare/v13.3.4...v13.3.5) (2027-01-01)


### Bug Fixes

* **edit:** leave code and comments outside the edited symbol alone ([#1204](https://github.com/special-place-ai-heaven/symforge/issues/1204)) ([edb4510](https://github.com/special-place-ai-heaven/symforge/commit/edb451064417dd8b56176d50d1161cf51d641ae7))

## [13.3.4](https://github.com/special-place-ai-heaven/symforge/compare/v13.3.3...v13.3.4) (2027-01-01)


### Bug Fixes

* **references:** find inline-module calls and function values ([#1203](https://github.com/special-place-ai-heaven/symforge/issues/1203)) ([4062fd2](https://github.com/special-place-ai-heaven/symforge/commit/4062fd20f824163135b70da22a70748a93dee8b0))

## [13.3.3](https://github.com/special-place-ai-heaven/symforge/compare/v13.3.2...v13.3.3) (2027-01-01)


### Bug Fixes

* **daemon:** share one daemon between copies of a release ([#1199](https://github.com/special-place-ai-heaven/symforge/issues/1199)) ([ee2ae6f](https://github.com/special-place-ai-heaven/symforge/commit/ee2ae6ff7fb01c7f7b4a1c98b0d618cc671f574b))

## [13.3.2](https://github.com/special-place-ai-heaven/symforge/compare/v13.3.1...v13.3.2) (2026-12-28)


### Bug Fixes

* **update:** leave no old processes or index files ([#1182](https://github.com/special-place-ai-heaven/symforge/issues/1182)) ([2f5d2d8](https://github.com/special-place-ai-heaven/symforge/commit/2f5d2d8bf8efb4cece18200cf951465235f03e78))

## [13.3.1](https://github.com/special-place-ai-heaven/symforge/compare/v13.3.0...v13.3.1) (2026-12-27)


### Bug Fixes

* **daemon:** stop the shared daemon when nobody uses it ([#1179](https://github.com/special-place-ai-heaven/symforge/issues/1179)) ([05c9987](https://github.com/special-place-ai-heaven/symforge/commit/05c9987a5f55431695765339c8dec3b21b2a50d3))

## [13.3.0](https://github.com/special-place-ai-heaven/symforge/compare/v13.2.5...v13.3.0) (2026-12-27)


### Features

* **daemon:** unload idle projects above a memory ceiling ([#1177](https://github.com/special-place-ai-heaven/symforge/issues/1177)) ([67aa0e0](https://github.com/special-place-ai-heaven/symforge/commit/67aa0e035f13af13e144a23358c2627b46a5704b))

## [13.2.5](https://github.com/special-place-ai-heaven/symforge/compare/v13.2.4...v13.2.5) (2026-12-27)


### Bug Fixes

* **daemon:** drop projects whose folder was deleted ([#1174](https://github.com/special-place-ai-heaven/symforge/issues/1174)) ([6f81d68](https://github.com/special-place-ai-heaven/symforge/commit/6f81d680f087d2b57ab6731fd0b0e46b4c301e6d))

## [13.2.4](https://github.com/special-place-ai-heaven/symforge/compare/v13.2.3...v13.2.4) (2026-12-27)


### Bug Fixes

* **daemon:** unload projects a live session no longer uses ([#1172](https://github.com/special-place-ai-heaven/symforge/issues/1172)) ([3563570](https://github.com/special-place-ai-heaven/symforge/commit/35635703d3abf0caed36d925dfa180ef8c7a8c02))

## [13.2.3](https://github.com/special-place-ai-heaven/symforge/compare/v13.2.2...v13.2.3) (2026-12-27)


### Bug Fixes

* **daemon:** refuse a call pinned to a project that is no longer active ([#1167](https://github.com/special-place-ai-heaven/symforge/issues/1167)) ([53266e9](https://github.com/special-place-ai-heaven/symforge/commit/53266e9e6fa48e751ed55222a972f54dddce4e0d))

## [13.2.2](https://github.com/special-place-ai-heaven/symforge/compare/v13.2.1...v13.2.2) (2026-12-27)


### Bug Fixes

* **edit:** stop lost and unguarded edits on every route ([#1164](https://github.com/special-place-ai-heaven/symforge/issues/1164)) ([0f033bc](https://github.com/special-place-ai-heaven/symforge/commit/0f033bc263a46798735f87af9d7e9913dc38c538))

## [13.2.1](https://github.com/special-place-ai-heaven/symforge/compare/v13.2.0...v13.2.1) (2026-12-27)


### Bug Fixes

* **daemon:** write a small rotating daemon log ([#1163](https://github.com/special-place-ai-heaven/symforge/issues/1163)) ([4cde9e2](https://github.com/special-place-ai-heaven/symforge/commit/4cde9e2f73f867ca5a247442ba582bdbf37ca0c2))
* **init:** stop pinning Claude Desktop to one project ([#1162](https://github.com/special-place-ai-heaven/symforge/issues/1162)) ([230c69e](https://github.com/special-place-ai-heaven/symforge/commit/230c69eaed4a10fbd18b8cc98af1ea9b8ea30cb2))

## [13.2.0](https://github.com/special-place-ai-heaven/symforge/compare/v13.1.16...v13.2.0) (2026-12-26)


### Features

* **embed:** let callers read why a source is blocked ([22cb4f0](https://github.com/special-place-ai-heaven/symforge/commit/22cb4f0bd2ca1dac7d026e73edc9b8272a82d70c))
* **embed:** name blocked sources, deliver edit notes once, update git2 ([#1151](https://github.com/special-place-ai-heaven/symforge/issues/1151)) ([86db5b2](https://github.com/special-place-ai-heaven/symforge/commit/86db5b2f74e3843ce18a84af6e6820329291a650))


### Bug Fixes

* **daemon:** cover idle exit with isolated process tests ([76d4385](https://github.com/special-place-ai-heaven/symforge/commit/76d4385378e31c9a1e4b1a3dce3c2c0a890d4265))
* **daemon:** ignore heartbeats for idle shutdown ([84f4aa9](https://github.com/special-place-ai-heaven/symforge/commit/84f4aa9f979ce3cda47cdb9952bf34eba06210b5))
* **daemon:** leave the spawner process tree on Windows ([649b08c](https://github.com/special-place-ai-heaven/symforge/commit/649b08c69d91dc0b06006308d3a3934de9dfbc7a))
* **daemon:** leave the spawner's process tree on Windows so a tree-kill cannot take the shared daemon ([b471eac](https://github.com/special-place-ai-heaven/symforge/commit/b471eacf0745255013e37e4f1bfa3d1d6e2b2bc1))
* **daemon:** let the relay break away from a connector job ([e73971f](https://github.com/special-place-ai-heaven/symforge/commit/e73971f60d0990b5290e22413a0a5b4bb8b56811))
* **daemon:** refuse nested project roots without indexing twice ([af93266](https://github.com/special-place-ai-heaven/symforge/commit/af9326619ac782cf9a38640f70832e18851a7b84))
* **daemon:** start daemon from an unbound connector ([#1118](https://github.com/special-place-ai-heaven/symforge/issues/1118)) ([6782ab5](https://github.com/special-place-ai-heaven/symforge/commit/6782ab5fec79f7447f166c5095ed6863b034bd1d))
* **daemon:** start the daemon from a plain path over 260 characters ([afb0521](https://github.com/special-place-ai-heaven/symforge/commit/afb0521216f7434faf816bd235bcb3001f7f0b32))
* **daemon:** start the Windows daemon without inherited handles ([0d3eb4e](https://github.com/special-place-ai-heaven/symforge/commit/0d3eb4ef26955afdcbd4d4b423592503c73c9bf8))
* **daemon:** start the Windows daemon without inherited handles ([#1153](https://github.com/special-place-ai-heaven/symforge/issues/1153)) ([781ad1d](https://github.com/special-place-ai-heaven/symforge/commit/781ad1dfdc488b7055829d62465b12002cf52552))
* **daemon:** Windows relay breaks away from the connector's Job object (part of [#1115](https://github.com/special-place-ai-heaven/symforge/issues/1115)) ([2eca89d](https://github.com/special-place-ai-heaven/symforge/commit/2eca89d90d4b439c0bf8aa9d186132cc5430494e))
* **deps:** update git2 to 0.22.0 (RUSTSEC-2026-0706) ([2f892b4](https://github.com/special-place-ai-heaven/symforge/commit/2f892b4d0fab92aeba0264ae24f07b5a67deef04))
* **discovery:** auto-bind launch cwd only at a git checkout root ([bee9da7](https://github.com/special-place-ai-heaven/symforge/commit/bee9da7959358b6eba90b7d858871d1ef8e354fb))
* **discovery:** auto-bind the launch cwd only when it is inside a git checkout ([cd42440](https://github.com/special-place-ai-heaven/symforge/commit/cd42440cffed148f6cec160933ee5f3a5abda469))
* **embed:** name the Git configuration problem that blocks a source ([2d4586a](https://github.com/special-place-ai-heaven/symforge/commit/2d4586a48d81d66e0612835116b401dcd3824cb8))
* **health:** end a slow version check with everything it started ([#1157](https://github.com/special-place-ai-heaven/symforge/issues/1157)) ([004e040](https://github.com/special-place-ai-heaven/symforge/commit/004e040a70c577d728a81d51e123552216b7f970))
* **health:** stop a version check that takes too long ([eff92f1](https://github.com/special-place-ai-heaven/symforge/commit/eff92f1cb27046e73514a7e4ef417a986a832345))
* **hooks:** deliver a pending edit note once under concurrent answers ([8c36b6b](https://github.com/special-place-ai-heaven/symforge/commit/8c36b6b347fc40da7a9ea3b38a72b867002b73ec))
* **idempotency:** cfg-split claim race predicate for clean Linux clippy ([2e8c2f8](https://github.com/special-place-ai-heaven/symforge/commit/2e8c2f8f526f20aade171f3613c509dae2808ccd))
* **idempotency:** remove claim marker when lock fails after create ([a93d9cc](https://github.com/special-place-ai-heaven/symforge/commit/a93d9ccaf4e4618b1db63727a02a141653733acc))
* **idempotency:** remove the claim marker when locking it fails ([2d71aef](https://github.com/special-place-ai-heaven/symforge/commit/2d71aef3d3b8658cf5e1a213da1475e67fbe162f))
* **idempotency:** treat a Windows claim-marker access denial as a lost race ([08b7260](https://github.com/special-place-ai-heaven/symforge/commit/08b726059f114acb517fcefdf839076de3349899))
* **idempotency:** wait for a live claim holder and fail fast on a dead one ([a29622a](https://github.com/special-place-ai-heaven/symforge/commit/a29622ac00ebe56e0335472ec42717e30df208c4))
* **idempotency:** wait for published record after a lost rename race ([8e6b2fa](https://github.com/special-place-ai-heaven/symforge/commit/8e6b2faf43d3b1f9447105a9ac435385df49a272))
* **idempotency:** wait on live claim lock and fail closed fast on dead holders ([9951d3c](https://github.com/special-place-ai-heaven/symforge/commit/9951d3c745af34d76c3140524bbc55a175394be2))
* **knowledge:** exclude publication_generation from review hash ([0e7c0d6](https://github.com/special-place-ai-heaven/symforge/commit/0e7c0d673124f9d43e7e31b47f3ff9a93b8872ab))
* **knowledge:** make the review hash content-addressed (drop publication_generation) ([e3bf2b6](https://github.com/special-place-ai-heaven/symforge/commit/e3bf2b62ccc5af979f1e61d4ae2bfad076bf743d))
* **sidecar:** bound the hook's impact waits by its deadline ([8c905e3](https://github.com/special-place-ai-heaven/symforge/commit/8c905e3d5e6ba67d66ea1f0e6d678d444162a5db))
* **sidecar:** deliver follow-up response sent at the deadline ([cb5ff9d](https://github.com/special-place-ai-heaven/symforge/commit/cb5ff9d592e97562268bcd29fc55b877ded98019))
* **test:** drop stale_review_hash retry loop from write truthfulness ([1a500c1](https://github.com/special-place-ai-heaven/symforge/commit/1a500c1c6c98af6c104b158a5ae7e9ba89884044))


### Reverts

* **daemon:** remove heartbeat idle-exit change from PR 1121 ([21f330b](https://github.com/special-place-ai-heaven/symforge/commit/21f330b5597fcb9ebb741765eff589fa5c934a91))
* **daemon:** remove hidden_command change from idle-exit split ([31d3d64](https://github.com/special-place-ai-heaven/symforge/commit/31d3d64dfa4032e5205c84b1352b23254591cdc0))
* **daemon:** remove idle-exit seam and tests from PR 1121 ([25a12f8](https://github.com/special-place-ai-heaven/symforge/commit/25a12f860c3842ef54b3b68d57a00266682009ba))

## [13.1.16](https://github.com/special-place-ai-heaven/symforge/compare/v13.1.15...v13.1.16) (2026-12-19)


### Bug Fixes

* **checkpoint:** an identical republish during a checkpoint is not a source move ([e0cb3f3](https://github.com/special-place-ai-heaven/symforge/commit/e0cb3f3fb51afd0d65ca4d5cb03371a273971ef9))
* **paths:** keep backslashes literal in watcher events on Unix ([ad57fdb](https://github.com/special-place-ai-heaven/symforge/commit/ad57fdbb4092d1d7a9e3af8e476dade74c5d3490))
* **paths:** keep literal backslash file names on Linux and macOS ([a398175](https://github.com/special-place-ai-heaven/symforge/commit/a398175db68239d8e0d0a53ea685fd217bb9ef45))
* **paths:** keep Unix backslash aliases literal across remaining lanes ([3d1ace8](https://github.com/special-place-ai-heaven/symforge/commit/3d1ace8aa0ea79b26471138305ee1bd60438cf3c))

## [13.1.15](https://github.com/special-place-ai-heaven/symforge/compare/v13.1.14...v13.1.15) (2026-12-18)


### Bug Fixes

* **codemode:** bound checkout open waits with pending and cancellation receipts ([88be4a1](https://github.com/special-place-ai-heaven/symforge/commit/88be4a16349fb7ca5be50dac27ad0a0497c296ed))
* **codemode:** bound checkout-open waits to the caller's budget ([#1078](https://github.com/special-place-ai-heaven/symforge/issues/1078)) ([06d3ed3](https://github.com/special-place-ai-heaven/symforge/commit/06d3ed39dba5e1ad491f7ffbab2cd52923e4b117))

## [13.1.14](https://github.com/special-place-ai-heaven/symforge/compare/v13.1.13...v13.1.14) (2026-12-18)


### Bug Fixes

* **search:** report partly parsed files in symbol search ([#1070](https://github.com/special-place-ai-heaven/symforge/issues/1070)) ([1d67a40](https://github.com/special-place-ai-heaven/symforge/commit/1d67a40633b714655ab3755ed6786c802b7c4ae7))

## [13.1.13](https://github.com/special-place-ai-heaven/symforge/compare/v13.1.12...v13.1.13) (2026-12-18)


### Bug Fixes

* **codemode:** detect same-size same-mtime checkout edits and refresh before reuse ([50df863](https://github.com/special-place-ai-heaven/symforge/commit/50df863cf4049be8b3eaab1f12ae181215bcdd20))
* **codemode:** keep checkout reads unverified during concurrent saves ([50df863](https://github.com/special-place-ai-heaven/symforge/commit/50df863cf4049be8b3eaab1f12ae181215bcdd20))
* **codemode:** recover release notes for parsed-away checkout fixes ([50df863](https://github.com/special-place-ai-heaven/symforge/commit/50df863cf4049be8b3eaab1f12ae181215bcdd20))
* **codemode:** retry stale reads with refreshed checkout index ([#1025](https://github.com/special-place-ai-heaven/symforge/issues/1025)) ([50df863](https://github.com/special-place-ai-heaven/symforge/commit/50df863cf4049be8b3eaab1f12ae181215bcdd20))
* **codemode:** reuse and coalesce standalone checkout opens ([50df863](https://github.com/special-place-ai-heaven/symforge/commit/50df863cf4049be8b3eaab1f12ae181215bcdd20))
* release checkout flight leader failures and order scan starts ([50df863](https://github.com/special-place-ai-heaven/symforge/commit/50df863cf4049be8b3eaab1f12ae181215bcdd20))

## [13.1.12](https://github.com/special-place-ai-heaven/symforge/compare/v13.1.11...v13.1.12) (2026-12-18)


### Bug Fixes

* **elicitation:** name confirmation targets and fix size-probe limit ([667b3ca](https://github.com/special-place-ai-heaven/symforge/commit/667b3ca6bf26fcf5d024f564b4efa98734163256))

## [13.1.11](https://github.com/special-place-ai-heaven/symforge/compare/v13.1.10...v13.1.11) (2026-12-18)


### Bug Fixes

* **checkpoint:** keep periodic capture fair and bounded ([08b2ede](https://github.com/special-place-ai-heaven/symforge/commit/08b2ede0d0e3fc5b668d7d46687f8337ca84f89c))

## [13.1.10](https://github.com/special-place-ai-heaven/symforge/compare/v13.1.9...v13.1.10) (2026-12-18)


### Bug Fixes

* **init:** use direct Claude hook args for non-plain paths ([5e32f3f](https://github.com/special-place-ai-heaven/symforge/commit/5e32f3f0c17298362bdc242cfde3171a6cdcf298))
* **init:** use direct Claude hook args for non-plain paths ([9701b19](https://github.com/special-place-ai-heaven/symforge/commit/9701b19392d4704cc667f2186607abe5aa3f5611))

## [13.1.9](https://github.com/special-place-ai-heaven/symforge/compare/v13.1.8...v13.1.9) (2026-12-17)


### Bug Fixes

* **embed:** keep restored source current across bridge publication ([3de7d62](https://github.com/special-place-ai-heaven/symforge/commit/3de7d62088da87e6f8f43aa6b75f2891f770a592))
* **embed:** keep restored source current across bridge publication ([cf5e10f](https://github.com/special-place-ai-heaven/symforge/commit/cf5e10f35faf44694cad7f0b004289846a30f6c5))
* **init:** unify profile home and isolate update re-registration to user scope ([5b57bab](https://github.com/special-place-ai-heaven/symforge/commit/5b57bab495f560d4ab4ba85b0500ab539ac941f1))
* **protocol:** return typed error status for direct index_folder and retrieve refusals ([2e38fbb](https://github.com/special-place-ai-heaven/symforge/commit/2e38fbbbfad136705674823a934cf1c05e6c141b))

## [13.1.8](https://github.com/special-place-ai-heaven/symforge/compare/v13.1.7...v13.1.8) (2026-12-17)


### Bug Fixes

* **daemon:** bound read recovery and keep project selection ([25591c7](https://github.com/special-place-ai-heaven/symforge/commit/25591c78c45df22e353ae37fc40a0bca454386ad))
* **daemon:** report truthful outcomes for cross-project reads ([a1d738a](https://github.com/special-place-ai-heaven/symforge/commit/a1d738a60d49684f59370c566d971ac14f67ca7d))
* **daemon:** wake recovery past activation lane when index_folder joins a recovery ([35d5877](https://github.com/special-place-ai-heaven/symforge/commit/35d5877df1dfbdc23fc8757ba3d6a5bc03d31096))

## [13.1.7](https://github.com/special-place-ai-heaven/symforge/compare/v13.1.6...v13.1.7) (2026-12-17)


### Bug Fixes

* **edit:** say outcome unknown in embedded replay refusal ([5da9fa8](https://github.com/special-place-ai-heaven/symforge/commit/5da9fa8e14edb814c1b99c6fe29a2937c30c1e81))
* **persist:** never restore a rejected snapshot when cleanup fails ([6441593](https://github.com/special-place-ai-heaven/symforge/commit/64415938b9d9b4452c5d7e7ce7552456af00c93b))
* **persist:** quarantine rejected checkpoint snapshots immediately ([81697df](https://github.com/special-place-ai-heaven/symforge/commit/81697dfdb23fd8054be55bec8a198394e6ef1dda))
* **persist:** satisfy clippy in snapshot rejection path ([642d719](https://github.com/special-place-ai-heaven/symforge/commit/642d719d069012a8ac718848acff76f8339f1a26))
* **proxy:** clarify refused local fallback and stabilize retry test fixture ([153c160](https://github.com/special-place-ai-heaven/symforge/commit/153c160f7566d437fd448bacde9524f91c63688e))
* **proxy:** make mixed-version index recovery truthful and keep nested writes safe ([40cb6a4](https://github.com/special-place-ai-heaven/symforge/commit/40cb6a4afc84a4b9f5ff21b76384864d4a9ceeae))
* **proxy:** treat post-send errors as ambiguous and keep safe recovery ([7d1139d](https://github.com/special-place-ai-heaven/symforge/commit/7d1139d6fda3bf77048d843050b5189a8dacc027))

## [13.1.6](https://github.com/special-place-ai-heaven/symforge/compare/v13.1.5...v13.1.6) (2026-12-17)


### Bug Fixes

* **codemode:** report truthful failed host operation results ([#1014](https://github.com/special-place-ai-heaven/symforge/issues/1014)) ([99feedb](https://github.com/special-place-ai-heaven/symforge/commit/99feedbbfc71eae7d915501fd4f7a288d826e564))
* **codemode:** truthful failed host operation results ([#1014](https://github.com/special-place-ai-heaven/symforge/issues/1014)) ([92c0f2f](https://github.com/special-place-ai-heaven/symforge/commit/92c0f2f0cffc6fa254c9060f3f71d075126e5b73))

## [13.1.5](https://github.com/special-place-ai-heaven/symforge/compare/v13.1.4...v13.1.5) (2026-12-16)


### Bug Fixes

* **index:** fail fast on loading reads and skip unchanged snapshot publications ([#1012](https://github.com/special-place-ai-heaven/symforge/issues/1012)) ([286b9a3](https://github.com/special-place-ai-heaven/symforge/commit/286b9a303d02eddc8239d280ab377eb7b26705bd))

## [13.1.4](https://github.com/special-place-ai-heaven/symforge/compare/v13.1.3...v13.1.4) (2026-12-15)


### Bug Fixes

* **index:** open other checkouts during cold starts and avoid duplicate parsing ([#1010](https://github.com/special-place-ai-heaven/symforge/issues/1010)) ([b69fe7e](https://github.com/special-place-ai-heaven/symforge/commit/b69fe7e7149010501222f0583e13fb758eee973d))

## [13.1.3](https://github.com/special-place-ai-heaven/symforge/compare/v13.1.2...v13.1.3) (2026-12-15)


### Bug Fixes

* **mcp:** separate index receipts and guide local reindexing ([#1008](https://github.com/special-place-ai-heaven/symforge/issues/1008)) ([9d12bfa](https://github.com/special-place-ai-heaven/symforge/commit/9d12bfa44df4f248e071de246b9b9cd23e9aa9a0))

## [13.1.2](https://github.com/special-place-ai-heaven/symforge/compare/v13.1.1...v13.1.2) (2026-12-10)


### Bug Fixes

* add a second local checkout from code_execute and name the edit target ([#996](https://github.com/special-place-ai-heaven/symforge/issues/996)) ([09827ee](https://github.com/special-place-ai-heaven/symforge/commit/09827ee2a08e85c21a3ea89ab09c0cc0fb52b41b))

## [13.1.1](https://github.com/special-place-ai-heaven/symforge/compare/v13.1.0...v13.1.1) (2026-12-10)


### Bug Fixes

* **deps:** move serde to 1.0.230 and serde_json to 1.0.157 (RUSTSEC-2026-0649, -0650, -0659; yanked serde 1.0.229) ([07f18be](https://github.com/special-place-ai-heaven/symforge/commit/07f18be0a6392e603db265a198000bc1735f071c))

## [13.1.0](https://github.com/special-place-ai-heaven/symforge/compare/v13.0.1...v13.1.0) (2026-12-04)


### Features

* route checkout reads and report answer freshness ([#991](https://github.com/special-place-ai-heaven/symforge/issues/991)) ([7bf2929](https://github.com/special-place-ai-heaven/symforge/commit/7bf2929314c8932386e670cf17332ea5775ec477))

## [13.0.1](https://github.com/special-place-ai-heaven/symforge/compare/v13.0.0...v13.0.1) (2026-12-04)


### Bug Fixes

* close the 13.0.0 release review follow-ups ([#989](https://github.com/special-place-ai-heaven/symforge/issues/989)) ([03670cf](https://github.com/special-place-ai-heaven/symforge/commit/03670cf96b3549fa3a0d4374861b54e0a8423442))

## [13.0.0](https://github.com/special-place-ai-heaven/symforge/compare/v12.5.1...v13.0.0) (2026-12-04)


### ⚠ BREAKING CHANGES

* ship LLM feedback fixes, code mode only surface, faster regex search and fail-fast CI ([#985](https://github.com/special-place-ai-heaven/symforge/issues/985))

### Features

* ship LLM feedback fixes, code mode only surface, faster regex search and fail-fast CI ([#985](https://github.com/special-place-ai-heaven/symforge/issues/985)) ([7a6fce2](https://github.com/special-place-ai-heaven/symforge/commit/7a6fce294d3a62ff0dea92791701d1c8e76d2698))

## [12.5.1](https://github.com/special-place-ai-heaven/symforge/compare/v12.5.0...v12.5.1) (2026-11-30)


### Bug Fixes

* **cli:** harden OMP 19.4 initialization and pretty-print JSON code_execute output ([#981](https://github.com/special-place-ai-heaven/symforge/issues/981)) ([3faf134](https://github.com/special-place-ai-heaven/symforge/commit/3faf134f4f14699e291e1cf82e5e43c53e551073))

## [12.5.0](https://github.com/special-place-ai-heaven/symforge/compare/v12.4.0...v12.5.0) (2026-11-30)


### Features

* **protocol:** add SEP-2640 Skills over MCP and SEP-2663 index_folder Tasks ([f50e58a](https://github.com/special-place-ai-heaven/symforge/commit/f50e58afdc00727dfcf966c0885bb38ab657ca67))

## [12.4.0](https://github.com/special-place-ai-heaven/symforge/compare/v12.3.3...v12.4.0) (2026-11-29)


### Features

* **cli:** make symforge init check-first and auto-repair all harnesses ([#973](https://github.com/special-place-ai-heaven/symforge/issues/973)) ([8e9c5da](https://github.com/special-place-ai-heaven/symforge/commit/8e9c5dac415f3d55a729065f05686163dc6eb257))

## [12.3.3](https://github.com/special-place-ai-heaven/symforge/compare/v12.3.2...v12.3.3) (2026-11-28)


### Bug Fixes

* avoid duplicate self-alias references ([f1976a3](https://github.com/special-place-ai-heaven/symforge/commit/f1976a381af27f95096c4196b67bda6bc4b8facd))
* **deps:** require the incremental ignore matcher API ([b7b64ea](https://github.com/special-place-ai-heaven/symforge/commit/b7b64ea74c9d32b443034d79a3d6d1dd3d6bd3c4))
* **discovery:** anchor global policy at the owning repository ([52fcc37](https://github.com/special-place-ai-heaven/symforge/commit/52fcc376e6097779d54266c3b7f586ef72f00934))
* **discovery:** apply Git metadata policy at every repository boundary ([2eacde9](https://github.com/special-place-ai-heaven/symforge/commit/2eacde9dd4b3641444dcbdb3c7dc6e24963233e8))
* **discovery:** detach metadata identity from lifecycle ([920a01b](https://github.com/special-place-ai-heaven/symforge/commit/920a01ba0ab2c988027e99f8f87dea779dc48447))
* **discovery:** normalize Windows config paths for relative includes ([0b609bb](https://github.com/special-place-ai-heaven/symforge/commit/0b609bb6c283718e901c8b665710503152794ee1))
* **discovery:** preserve literal tildes in global Git config paths ([b18ef0f](https://github.com/special-place-ai-heaven/symforge/commit/b18ef0f9977864d3436671c1f7901c8e3ab8f7d7))
* **discovery:** preserve parent pruning and report rule input failures ([9eb622f](https://github.com/special-place-ai-heaven/symforge/commit/9eb622fece571a8e7a02c4e621c48227ecdabdc0))
* **discovery:** resolve common policy for directory Git markers ([3f67422](https://github.com/special-place-ai-heaven/symforge/commit/3f674221644a2e87583a46df8ee3bb749fb6d93c))
* **discovery:** resolve relative linked worktree excludes ([76e6c8a](https://github.com/special-place-ai-heaven/symforge/commit/76e6c8a7ba98adf7c2570981ca1dbe4244beafd5))
* **discovery:** share validated ignore policy across index lanes ([832bb2c](https://github.com/special-place-ai-heaven/symforge/commit/832bb2c54beee31fe25921dcf34f9eafbb9785e1))
* **index:** preserve hierarchical ignore policy across recovery ([722b1fa](https://github.com/special-place-ai-heaven/symforge/commit/722b1fa7ce8db09df3ef8ac5bf8b2e181438824f))
* integrate Git administrative directory resolution ([0bb1a47](https://github.com/special-place-ai-heaven/symforge/commit/0bb1a4759c7c3362b8b056ae4609cbb9efd11fc3))
* integrate ignore recovery and preserve cold and warm parity checks ([9beaa15](https://github.com/special-place-ai-heaven/symforge/commit/9beaa15110278597949c3da20546ffb282f5b940))
* integrate Python reference lookup correction ([6a9bc0c](https://github.com/special-place-ai-heaven/symforge/commit/6a9bc0cdb0732a790ae820129db8061cfbc32182))
* integrate repository-relative global ignore rules ([2229008](https://github.com/special-place-ai-heaven/symforge/commit/222900834ef10718039a7ba7ce5fd313b4251010))
* integrate shared Git policy for nested repositories ([bed0198](https://github.com/special-place-ai-heaven/symforge/commit/bed01989d01adfb96610887b2eddb6d97d2d685d))
* keep ignore rules consistent across indexing and recovery ([2e290bc](https://github.com/special-place-ai-heaven/symforge/commit/2e290bce4b971e662abbbb2ab75a5c7f619bf0d1))
* keep ignore rules consistent across indexing and recovery ([#970](https://github.com/special-place-ai-heaven/symforge/issues/970)) ([2e290bc](https://github.com/special-place-ai-heaven/symforge/commit/2e290bce4b971e662abbbb2ab75a5c7f619bf0d1))
* preserve enclosing ignore rules and report incomplete scans ([38c905a](https://github.com/special-place-ai-heaven/symforge/commit/38c905aec7bf666e8cbad50a900cc98c240dd183))
* refresh the active repository matcher after rule changes ([302c1ef](https://github.com/special-place-ai-heaven/symforge/commit/302c1ef8a6a62b7f059fda944ce39c7ad3c57a7b))
* **restore:** prove exclusions and preserve partial rule visibility ([2e83664](https://github.com/special-place-ai-heaven/symforge/commit/2e83664390298bbafa7dfa16fc0545f3ed02baac))
* retain all catalog states during incomplete reconciliation ([bbb4bcd](https://github.com/special-place-ai-heaven/symforge/commit/bbb4bcdd08240b521377159511be46746ad03323))
* **watcher:** avoid Git metadata rescouts ([6258c84](https://github.com/special-place-ai-heaven/symforge/commit/6258c849f1d83a02892465c2032eb3b80e9cbedd))
* **watcher:** evaluate directory exclusions with the shared anchored matcher ([8d05753](https://github.com/special-place-ai-heaven/symforge/commit/8d05753a7d193dd909b7a48c423c0e486a9fab85))
* **watcher:** honor tracked-file ignore rules ([6f3ebcb](https://github.com/special-place-ai-heaven/symforge/commit/6f3ebcb8231956cde4d45294d2db519633ab93f5))
* **watcher:** keep root ignore rule events active ([29a9a60](https://github.com/special-place-ai-heaven/symforge/commit/29a9a60b9400b393b1fd9f5a86ef8d3781cf2c16))
* **watcher:** prove ignored directory scopes ([b332cbb](https://github.com/special-place-ai-heaven/symforge/commit/b332cbb8d90c3c916d037fc6b75632c23177719d))
* **watcher:** reconcile nested ignore rule changes ([b7e0a7a](https://github.com/special-place-ai-heaven/symforge/commit/b7e0a7a05dcca9a4be58424394250211165a75ed))
* **watcher:** retain catalog rows after incomplete sweeps ([bf2cd82](https://github.com/special-place-ai-heaven/symforge/commit/bf2cd8240cf3f56c056214b5fd2bf6a9048bd037))


### Performance Improvements

* **restore:** reuse off-lock ignore rules per preparation chunk ([07d90ec](https://github.com/special-place-ai-heaven/symforge/commit/07d90ecf5aec7b9ec2eaf24a7070ec4c1618800b))

## [12.3.2](https://github.com/special-place-ai-heaven/symforge/compare/v12.3.1...v12.3.2) (2026-11-28)


### Bug Fixes

* correct refusal decisions and index collection callback references ([#968](https://github.com/special-place-ai-heaven/symforge/issues/968)) ([199bfae](https://github.com/special-place-ai-heaven/symforge/commit/199bfae5c4dca8b40a7e3356dbba7879ab71ad5f))

## [12.3.1](https://github.com/special-place-ai-heaven/symforge/compare/v12.3.0...v12.3.1) (2026-11-27)


### Bug Fixes

* **codemode:** report the remaining silent cuts in code mode answers ([#966](https://github.com/special-place-ai-heaven/symforge/issues/966)) ([43aabf1](https://github.com/special-place-ai-heaven/symforge/commit/43aabf1f338100e1700f5ce10ff581983b9f71a1))

## [12.3.0](https://github.com/special-place-ai-heaven/symforge/compare/v12.2.0...v12.3.0) (2026-11-27)


### Features

* **codemode:** report incomplete answers, block false exact references and keep restored indexes honest ([#961](https://github.com/special-place-ai-heaven/symforge/issues/961)) ([15812b3](https://github.com/special-place-ai-heaven/symforge/commit/15812b32174a5df5b031d640d48223b309e35f1a))

## [12.2.0](https://github.com/special-place-ai-heaven/symforge/compare/v12.1.1...v12.2.0) (2026-11-26)


### Features

* **code-mode:** render code_execute results as lean text ([#949](https://github.com/special-place-ai-heaven/symforge/issues/949)) ([339cdef](https://github.com/special-place-ai-heaven/symforge/commit/339cdef65fbd2ffd36785dbb1b6f213da389555a))
* **code-mode:** return source lines around reference and text hits ([#951](https://github.com/special-place-ai-heaven/symforge/issues/951)) ([be0957c](https://github.com/special-place-ai-heaven/symforge/commit/be0957cf1abe9391f92e17694450ee3ce07c4aff))


### Bug Fixes

* **hooks:** ignore machine-written prompts and drop the assumed savings footer ([#953](https://github.com/special-place-ai-heaven/symforge/issues/953)) ([8878ff5](https://github.com/special-place-ai-heaven/symforge/commit/8878ff52d3e414471cb0185d046b4cf93a51ce1e))
* **hooks:** stay silent unless the hook text pays for itself ([#950](https://github.com/special-place-ai-heaven/symforge/issues/950)) ([dc672ec](https://github.com/special-place-ai-heaven/symforge/commit/dc672ec503a7516e1598ce81dc91df8a58739583))
* **index:** return dependents and implementations rows in a repeatable order ([#959](https://github.com/special-place-ai-heaven/symforge/issues/959)) ([cbb5c13](https://github.com/special-place-ai-heaven/symforge/commit/cbb5c13b11f7494c6d501abcb3ccb2150225b342))
* **index:** stop the restore check from walking ignored directories ([#955](https://github.com/special-place-ai-heaven/symforge/issues/955)) ([8bcd8b9](https://github.com/special-place-ai-heaven/symforge/commit/8bcd8b9ecb5c5db012f2dece0360e738aaa09db8))


### Performance Improvements

* **code-mode:** decide spilling on the text the model actually receives ([#954](https://github.com/special-place-ai-heaven/symforge/issues/954)) ([d9a0b76](https://github.com/special-place-ai-heaven/symforge/commit/d9a0b765051eca147d36725b3b29abe3f7b452c5))
* **index:** match importers without allocating per reference ([#952](https://github.com/special-place-ai-heaven/symforge/issues/952)) ([78a9955](https://github.com/special-place-ai-heaven/symforge/commit/78a9955f17f817362ed6628effd8c1a5f9af1e4e))
* **index:** open each directory once while proving restored files ([#957](https://github.com/special-place-ai-heaven/symforge/issues/957)) ([40cbdfe](https://github.com/special-place-ai-heaven/symforge/commit/40cbdfeb3b419a23e81d28369d2ecc655576770b))
* **restore:** prove snapshot files in parallel ([#947](https://github.com/special-place-ai-heaven/symforge/issues/947)) ([2f42a4f](https://github.com/special-place-ai-heaven/symforge/commit/2f42a4fb34c9c064b534c003dd70fdc186a7660b))

## [12.1.1](https://github.com/special-place-ai-heaven/symforge/compare/v12.1.0...v12.1.1) (2026-11-25)


### Performance Improvements

* **map:** count key-type importers in parallel ([#946](https://github.com/special-place-ai-heaven/symforge/issues/946)) ([49cff2d](https://github.com/special-place-ai-heaven/symforge/commit/49cff2dbbba6d93ab36f40274e201c8fdb59ebdb))
* **map:** skip ranking when compact map hides all key types ([#945](https://github.com/special-place-ai-heaven/symforge/issues/945)) ([f2e97d6](https://github.com/special-place-ai-heaven/symforge/commit/f2e97d64d025352b11d9ecd11fb787606b3a821c))

## [12.1.0](https://github.com/special-place-ai-heaven/symforge/compare/v12.0.1...v12.1.0) (2026-11-24)


### Features

* **init:** pick the SymForge surface and render rules for it ([#943](https://github.com/special-place-ai-heaven/symforge/issues/943)) ([89a50ef](https://github.com/special-place-ai-heaven/symforge/commit/89a50ef042d199ee7f2f5f363a2932656bcc773e))

## [12.0.1](https://github.com/special-place-ai-heaven/symforge/compare/v12.0.0...v12.0.1) (2026-11-21)


### Bug Fixes

* **codemode:** resolve symbol_context caller identities, cross-file OOP callers, and deterministic replay clocks ([#936](https://github.com/special-place-ai-heaven/symforge/issues/936)) ([2ce59a3](https://github.com/special-place-ai-heaven/symforge/commit/2ce59a325e0cf3efbfc81adb4da90b299e7800d0))

## [12.0.0](https://github.com/special-place-ai-heaven/symforge/compare/v11.22.6...v12.0.0) (2026-11-21)


### ⚠ BREAKING CHANGES

* **code-mode:** Introduces the V12 4-tool `code` surface profile (`SYMFORGE_SURFACE=code` / `symforge serve --surface code`) and non-MCP `symforge code` / `symforge q` agent lanes alongside V11 surfaces.

### Features

* **code-mode:** add zero-egress Python Code Mode and CLI query lanes (V12 cut) ([#933](https://github.com/special-place-ai-heaven/symforge/issues/933)) ([17e5b6b](https://github.com/special-place-ai-heaven/symforge/commit/17e5b6bb18f5e7d146eaf92ee9042cc73bef5100))

## [11.22.6](https://github.com/special-place-ai-heaven/symforge/compare/v11.22.5...v11.22.6) (2026-11-19)


### Bug Fixes

* **admission:** name rule and lines for withheld files in every tool ([#929](https://github.com/special-place-ai-heaven/symforge/issues/929)) ([9234264](https://github.com/special-place-ai-heaven/symforge/commit/9234264b86683b23c3547aedbccb747b54394c52))
* **update:** leave disabled and remote Grok and OMP entries as the user set them ([62c827f](https://github.com/special-place-ai-heaven/symforge/commit/62c827f73c272d6e2c93ff91a211db453ad4e796))
* **update:** repair every harness on each update run ([#931](https://github.com/special-place-ai-heaven/symforge/issues/931)) ([62c827f](https://github.com/special-place-ai-heaven/symforge/commit/62c827f73c272d6e2c93ff91a211db453ad4e796))

## [11.22.5](https://github.com/special-place-ai-heaven/symforge/compare/v11.22.4...v11.22.5) (2026-11-19)


### Bug Fixes

* **secrets:** stop withholding source files that only name credentials ([#927](https://github.com/special-place-ai-heaven/symforge/issues/927)) ([a54997c](https://github.com/special-place-ai-heaven/symforge/commit/a54997cceb13e760f636fe57a0d402f42a38d448))

## [11.22.4](https://github.com/special-place-ai-heaven/symforge/compare/v11.22.3...v11.22.4) (2026-11-17)


### Bug Fixes

* **update:** show npm's output when the staging install fails ([#924](https://github.com/special-place-ai-heaven/symforge/issues/924)) ([cf676b0](https://github.com/special-place-ai-heaven/symforge/commit/cf676b0a3cd43435b2f3da4b386226f65193463f))

## [11.22.3](https://github.com/special-place-ai-heaven/symforge/compare/v11.22.2...v11.22.3) (2026-11-16)


### Bug Fixes

* **embed:** keep serving when one tracked file is unreadable ([#920](https://github.com/special-place-ai-heaven/symforge/issues/920)) ([b53fb86](https://github.com/special-place-ai-heaven/symforge/commit/b53fb86bab0f790b5493e886c050f6d440691317))

## [11.22.2](https://github.com/special-place-ai-heaven/symforge/compare/v11.22.1...v11.22.2) (2026-11-16)


### Bug Fixes

* **embed:** refuse batch_rename while files are withheld since restore ([#917](https://github.com/special-place-ai-heaven/symforge/issues/917)) ([c2c40f9](https://github.com/special-place-ai-heaven/symforge/commit/c2c40f9d9fa44cfd886d5f7156ed1c63d42ff035))

## [11.22.1](https://github.com/special-place-ai-heaven/symforge/compare/v11.22.0...v11.22.1) (2026-11-15)


### Bug Fixes

* **knowledge:** stop curation probes from staling their own review ([#914](https://github.com/special-place-ai-heaven/symforge/issues/914)) ([f794caf](https://github.com/special-place-ai-heaven/symforge/commit/f794caf375bdb25924008d898c408788a092f655))

## [11.22.0](https://github.com/special-place-ai-heaven/symforge/compare/v11.21.1...v11.22.0) (2026-11-15)


### Features

* **edit:** add ast-grep structural rewrite mode to batch_edit ([#911](https://github.com/special-place-ai-heaven/symforge/issues/911)) ([4819970](https://github.com/special-place-ai-heaven/symforge/commit/481997020f7980a3634718340850dac372b6a332))

## [11.21.1](https://github.com/special-place-ai-heaven/symforge/compare/v11.21.0...v11.21.1) (2026-11-15)


### Performance Improvements

* **daemon:** use jemalloc for the binary on Linux glibc ([#909](https://github.com/special-place-ai-heaven/symforge/issues/909)) ([087e978](https://github.com/special-place-ai-heaven/symforge/commit/087e9781b056831ca6f300734c0b6bf6d0acc654))

## [11.21.0](https://github.com/special-place-ai-heaven/symforge/compare/v11.20.5...v11.21.0) (2026-11-14)


### Features

* **protocol:** structured output for status and health ([#906](https://github.com/special-place-ai-heaven/symforge/issues/906)) ([15a19df](https://github.com/special-place-ai-heaven/symforge/commit/15a19df7e50a7909025fe82782bd52ff03723dc5))


### Bug Fixes

* **watcher:** key the forced session exit seam to one root ([#907](https://github.com/special-place-ai-heaven/symforge/issues/907)) ([5b93340](https://github.com/special-place-ai-heaven/symforge/commit/5b93340c7152ec7eae9436a52153775af6705d38))


### Performance Improvements

* parallelise scout probes, structural and text search ([#905](https://github.com/special-place-ai-heaven/symforge/issues/905)) ([e9f403b](https://github.com/special-place-ai-heaven/symforge/commit/e9f403bbe6733471adfb018d5101c22ca1aa6ece))

## [11.20.5](https://github.com/special-place-ai-heaven/symforge/compare/v11.20.4...v11.20.5) (2026-11-14)


### Performance Improvements

* **live_index:** update carried knowledge bridge in place ([#903](https://github.com/special-place-ai-heaven/symforge/issues/903)) ([ed4ffc6](https://github.com/special-place-ai-heaven/symforge/commit/ed4ffc6c165bcf5db8deb33d65bbf93fcd0ac7d8))

## [11.20.4](https://github.com/special-place-ai-heaven/symforge/compare/v11.20.3...v11.20.4) (2026-11-13)


### Bug Fixes

* **deps:** upgrade vendored rmcp to 3.10.0 with lifecycle fixes ([#900](https://github.com/special-place-ai-heaven/symforge/issues/900)) ([d1e51ee](https://github.com/special-place-ai-heaven/symforge/commit/d1e51eefb66af5ac5066263f77f1e58d8d0ce037))

## [11.20.3](https://github.com/special-place-ai-heaven/symforge/compare/v11.20.2...v11.20.3) (2026-11-13)


### Bug Fixes

* **embed:** report Stopping once a handle has observed its close ([#897](https://github.com/special-place-ai-heaven/symforge/issues/897)) ([a7a68eb](https://github.com/special-place-ai-heaven/symforge/commit/a7a68eb39e46a5e15675e02d031045d1c58b79b1))

## [11.20.2](https://github.com/special-place-ai-heaven/symforge/compare/v11.20.1...v11.20.2) (2026-11-13)


### Performance Improvements

* **index:** carry knowledge across code-only publications, trim heap ([#895](https://github.com/special-place-ai-heaven/symforge/issues/895)) ([044ebe5](https://github.com/special-place-ai-heaven/symforge/commit/044ebe5d32daf2c4c687e6df2096ea5e57d129d8))

## [11.20.1](https://github.com/special-place-ai-heaven/symforge/compare/v11.20.0...v11.20.1) (2026-11-13)


### Bug Fixes

* **update:** stage the exact registry version with --prefer-online ([#893](https://github.com/special-place-ai-heaven/symforge/issues/893)) ([376d08f](https://github.com/special-place-ai-heaven/symforge/commit/376d08f47eede3fc006c3336a3fbcc9df3656364))

## [11.20.0](https://github.com/special-place-ai-heaven/symforge/compare/v11.19.0...v11.20.0) (2026-11-13)


### Features

* **serve:** serve several operator-fixed repositories with routing ([#891](https://github.com/special-place-ai-heaven/symforge/issues/891)) ([becd8e0](https://github.com/special-place-ai-heaven/symforge/commit/becd8e0f6e7870fbfb94ac8b2b92b26f4574a9b1))

## [11.19.0](https://github.com/special-place-ai-heaven/symforge/compare/v11.18.3...v11.19.0) (2026-11-13)


### Features

* **surface:** add SYMFORGE_TOOLS per-process tool allow-list ([#889](https://github.com/special-place-ai-heaven/symforge/issues/889)) ([d18bc12](https://github.com/special-place-ai-heaven/symforge/commit/d18bc12367290a9e34a5e02503bb12b9f7694996))

## [11.18.3](https://github.com/special-place-ai-heaven/symforge/compare/v11.18.2...v11.18.3) (2026-11-13)


### Bug Fixes

* **daemon:** unload projects of defunct clients and report memory ([#886](https://github.com/special-place-ai-heaven/symforge/issues/886)) ([927ea3b](https://github.com/special-place-ai-heaven/symforge/commit/927ea3bdf7b81672f9b103f24c66b635f55ccd24))

## [11.18.2](https://github.com/special-place-ai-heaven/symforge/compare/v11.18.1...v11.18.2) (2026-11-12)


### Bug Fixes

* **embed:** check the ask answer against disk and run embed tests in CI ([#879](https://github.com/special-place-ai-heaven/symforge/issues/879)) ([2f45ebb](https://github.com/special-place-ai-heaven/symforge/commit/2f45ebb0707ac86d28adf9522d3a1a2603bba822))

## [11.18.1](https://github.com/special-place-ai-heaven/symforge/compare/v11.18.0...v11.18.1) (2026-11-12)


### Bug Fixes

* **npm:** forward signals to the native process so it is reaped ([#880](https://github.com/special-place-ai-heaven/symforge/issues/880)) ([3c8b6ca](https://github.com/special-place-ai-heaven/symforge/commit/3c8b6ca0c0457f3c70c598f3062bf847d38caf81))

## [11.18.0](https://github.com/special-place-ai-heaven/symforge/compare/v11.17.0...v11.18.0) (2026-11-12)


### Features

* **tools:** refuse argument values outside their accepted set or range ([#873](https://github.com/special-place-ai-heaven/symforge/issues/873)) ([1ba378b](https://github.com/special-place-ai-heaven/symforge/commit/1ba378b683433829b125c428beee0b86c3d66b24))

## [11.17.0](https://github.com/special-place-ai-heaven/symforge/compare/v11.16.0...v11.17.0) (2026-11-12)


### Features

* **embed:** carry MCP refusal text for query refusals ([#871](https://github.com/special-place-ai-heaven/symforge/issues/871)) ([cd822ad](https://github.com/special-place-ai-heaven/symforge/commit/cd822adc887ae79dc6cca129990d58191e07d6e3))

## [11.16.0](https://github.com/special-place-ai-heaven/symforge/compare/v11.15.0...v11.16.0) (2026-11-12)


### Features

* **embed:** carry the same refusal text as the MCP lane ([#869](https://github.com/special-place-ai-heaven/symforge/issues/869)) ([4538577](https://github.com/special-place-ai-heaven/symforge/commit/4538577ea0d69d096cc098a6f9fe8473e287e942))

## [11.15.0](https://github.com/special-place-ai-heaven/symforge/compare/v11.14.0...v11.15.0) (2026-11-12)


### Features

* **tools:** check the files an answer cites against disk ([#867](https://github.com/special-place-ai-heaven/symforge/issues/867)) ([de14294](https://github.com/special-place-ai-heaven/symforge/commit/de142941ec2f218b59f3f7ab66cf73d71f160833))

## [11.14.0](https://github.com/special-place-ai-heaven/symforge/compare/v11.13.0...v11.14.0) (2026-11-11)


### Features

* **tools:** refuse arguments a tool does not define ([#865](https://github.com/special-place-ai-heaven/symforge/issues/865)) ([c0656f8](https://github.com/special-place-ai-heaven/symforge/commit/c0656f80e208aaf6cdf3e682824d8fddf0cd9f74))
* **tools:** return what the caller asked for in the first answer ([#862](https://github.com/special-place-ai-heaven/symforge/issues/862)) ([a9cc546](https://github.com/special-place-ai-heaven/symforge/commit/a9cc546938ff7246cfdc064c32e8e3cfb6d72323))

## [11.13.0](https://github.com/special-place-ai-heaven/symforge/compare/v11.12.0...v11.13.0) (2026-11-11)


### Features

* add an opt-in core tool profile ([#860](https://github.com/special-place-ai-heaven/symforge/issues/860)) ([1db5886](https://github.com/special-place-ai-heaven/symforge/commit/1db58867f417b02c9e8a4566b748356ec327db58))

## [11.12.0](https://github.com/special-place-ai-heaven/symforge/compare/v11.11.0...v11.12.0) (2026-11-11)


### Features

* **benchmark:** add the three-arm token benchmark spec and harness ([#859](https://github.com/special-place-ai-heaven/symforge/issues/859)) ([328b92e](https://github.com/special-place-ai-heaven/symforge/commit/328b92e8be67f0b885246b7463ded89688181bfd))


### Bug Fixes

* repair 25 findings from the 2026-11-09 audit ([#857](https://github.com/special-place-ai-heaven/symforge/issues/857)) ([65872f4](https://github.com/special-place-ai-heaven/symforge/commit/65872f41c567f0a7cdcae0a561ac796571a17396))

## [11.11.0](https://github.com/special-place-ai-heaven/symforge/compare/v11.10.3...v11.11.0) (2026-11-07)


### Features

* **embed:** serve SourcePage and Syntax under a graph publication lease ([#846](https://github.com/special-place-ai-heaven/symforge/issues/846)) ([5cb285d](https://github.com/special-place-ai-heaven/symforge/commit/5cb285d1cb9ed45b64a781e53a90dd834084f2de))


### Bug Fixes

* **deps:** replace serde_yaml_ng with serde-saphyr ([#848](https://github.com/special-place-ai-heaven/symforge/issues/848)) ([ff06f38](https://github.com/special-place-ai-heaven/symforge/commit/ff06f38a51d38e7a3f78532e253affeb2b48cc09))
* **deps:** update dependencies to clear cargo-deny advisories ([#849](https://github.com/special-place-ai-heaven/symforge/issues/849)) ([76d1085](https://github.com/special-place-ai-heaven/symforge/commit/76d1085fdf663dfa40afa0513fd1473dfd7d8815))
* **release:** fetch the pinned action via the authenticated Contents API ([#852](https://github.com/special-place-ai-heaven/symforge/issues/852)) ([a7a39c8](https://github.com/special-place-ai-heaven/symforge/commit/a7a39c85f1ba95dcee9f7c95d16272abaea03c44))
* **release:** name the cause when release-please fails ([#850](https://github.com/special-place-ai-heaven/symforge/issues/850)) ([17980dc](https://github.com/special-place-ai-heaven/symforge/commit/17980dc00e237a9e4c076240cb0217c94475f187))

## [11.10.3](https://github.com/special-place-ai-heaven/symforge/compare/v11.10.2...v11.10.3) (2026-11-05)


### Miscellaneous Chores

* release 11.10.3 ([#843](https://github.com/special-place-ai-heaven/symforge/issues/843)) ([c3ddbe2](https://github.com/special-place-ai-heaven/symforge/commit/c3ddbe25a1b74f1ed40f08b0096012760f6021a6))

## [11.10.2](https://github.com/special-place-ai-heaven/symforge/compare/v11.10.1...v11.10.2) (2026-10-25)


### Bug Fixes

* align change and impact analysis across server and embed ([113cc66](https://github.com/special-place-ai-heaven/symforge/commit/113cc66978f487dabeb1d2bfad00d336bd916555))
* align change and impact analysis across server and embed ([71114f0](https://github.com/special-place-ai-heaven/symforge/commit/71114f003cbfd0314102ec793bf08c2983d445f8))
* disclose pinned tree in uncommitted symbol diffs ([310d6c4](https://github.com/special-place-ai-heaven/symforge/commit/310d6c47af581a75fc57fd7c3e4cf0caeedeb79c))

## [11.10.1](https://github.com/special-place-ai-heaven/symforge/compare/v11.10.0...v11.10.1) (2026-10-24)


### Bug Fixes

* harden structural edits, lifecycle reads and recovery ([2cc0825](https://github.com/special-place-ai-heaven/symforge/commit/2cc08257ad32bcb44b34776f16627e16dd14dfa7))
* include pinned release-please changelog templates ([5a718d9](https://github.com/special-place-ai-heaven/symforge/commit/5a718d9f6596f34ddc033fc2657ca6ffc81a7eec))
* include pinned release-please changelog templates ([9b1f34a](https://github.com/special-place-ai-heaven/symforge/commit/9b1f34afecdced635f604990c627a74e53c9250d))
* preserve edit integrity and harden embed recovery ([f503985](https://github.com/special-place-ai-heaven/symforge/commit/f503985fe44cc30627e72007c4f03ff903395ca9))
* prevent stale batch offsets and classify permanent refusals ([def781f](https://github.com/special-place-ai-heaven/symforge/commit/def781f65a0f00b1fe7969b93ddf03d0cb2b7281))
* **test:** use hidden compiler launcher in Rust regression ([c986341](https://github.com/special-place-ai-heaven/symforge/commit/c9863416f6f3c88492102b6228de15670891de61))

## [11.10.0](https://github.com/special-place-ai-heaven/symforge/compare/v11.9.1...v11.10.0) (2026-10-22)


### Features

* **embed:** add refresh-safe reads, change waits, and graph leases ([fdfa5f5](https://github.com/special-place-ai-heaven/symforge/commit/fdfa5f53d5d49ecc658e8a5da66eb6b5809a5590))
* **embed:** support refresh-safe AAP queries and graph leases ([9ee14cb](https://github.com/special-place-ai-heaven/symforge/commit/9ee14cb10b507048ae8ec5eadeacda97ef607bb0))


### Bug Fixes

* **ci:** recognize contracted embed API additions ([6419aad](https://github.com/special-place-ai-heaven/symforge/commit/6419aadb3b4103ade61517a777d6fc823cb855af))
* **ci:** run release automation on hosted runners ([61978bb](https://github.com/special-place-ai-heaven/symforge/commit/61978bb2e42bd9aaeb3399485913b78e4db030fc))
* **embed:** harden lifecycle reads and run hosted CI ([aaab84e](https://github.com/special-place-ai-heaven/symforge/commit/aaab84e114d12d3ede9a27374734823f0ecc8b9e))

## [11.9.1](https://github.com/special-place-ai-heaven/symforge/compare/v11.9.0...v11.9.1) (2026-10-19)


### Bug Fixes

* **ci:** close the npm platform publish loop before do ([#818](https://github.com/special-place-ai-heaven/symforge/issues/818)) ([c983a6c](https://github.com/special-place-ai-heaven/symforge/commit/c983a6c9cce5ad13bd123c6928d01c40a56f6603))

## [11.9.0](https://github.com/special-place-ai-heaven/symforge/compare/v11.8.6...v11.9.0) (2026-10-19)


### Features

* **033:** consolidate containment and durability stories (US1-US6, US9) ([8328608](https://github.com/special-place-ai-heaven/symforge/commit/832860845b81545f842fd08689713e0b90a216c6))
* **embed:** add ReplayStore::renew_lease, DetectImpactRequest::paths, and S10/S12 docs [skip ci] ([66097cb](https://github.com/special-place-ai-heaven/symforge/commit/66097cb93276cce2b9c759e74b19470987a9b970))
* **embed:** add ReplayStore::renew_lease, DetectImpactRequest::paths, and S10/S12 docs [skip ci] ([289a9ff](https://github.com/special-place-ai-heaven/symforge/commit/289a9ffdce77be0e82380d4b33863eb63edc79f9))
* **embed:** expose QuerySymbol doc byte ranges, diff signatures, and HostIndexFailure ([c359cc0](https://github.com/special-place-ai-heaven/symforge/commit/c359cc0e7e7d3156b23e8239d6e982a67b0f8a00))


### Bug Fixes

* **capability:** require explicit safety and cost on CapabilityEvidence ([da78e44](https://github.com/special-place-ai-heaven/symforge/commit/da78e441d9eb1b55f76a76bc20f56418cb00b9c2))
* **ci:** bootstrap clang from LLVM tarball for xwin releases ([a373091](https://github.com/special-place-ai-heaven/symforge/commit/a37309101af2f87d53c30547094119887cfde284))
* complete OCR review analytics/capability items, Spec 031 D1-D3, and Rust 1.98 clippy cleanups [skip ci] ([fbc1aa2](https://github.com/special-place-ai-heaven/symforge/commit/fbc1aa2c41a36e64f042f9265fe09a6ce26166f0))
* **deps:** relax tree-sitter pin for AAP S3 ([a03f61e](https://github.com/special-place-ai-heaven/symforge/commit/a03f61e7ec2df637f27ddef5af274eddaac45f2a))
* OCR review items, Spec 031, and Rust 1.98 clippy [skip ci] ([114ef35](https://github.com/special-place-ai-heaven/symforge/commit/114ef352df0a79561b0d472fcd024efdc5b669fc))
* **test:** route embed s4-s6 git spawns through hidden_command ([#815](https://github.com/special-place-ai-heaven/symforge/issues/815)) ([3ab9943](https://github.com/special-place-ai-heaven/symforge/commit/3ab9943b6a476e565c3a655bfd984eddd8d0b59e))

## [11.8.6](https://github.com/special-place-ai-heaven/symforge/compare/v11.8.5...v11.8.6) (2026-10-18)


### Bug Fixes

* **ci:** use apt clang for Windows xwin builds ([#809](https://github.com/special-place-ai-heaven/symforge/issues/809)) ([a2c0d8b](https://github.com/special-place-ai-heaven/symforge/commit/a2c0d8b3b29fd6ef2710645146d4fe7af90eefd9))

## [11.8.5](https://github.com/special-place-ai-heaven/symforge/compare/v11.8.4...v11.8.5) (2026-10-18)


### Bug Fixes

* **ci:** put clang-cl on PATH for Windows xwin releases ([#807](https://github.com/special-place-ai-heaven/symforge/issues/807)) ([37a2749](https://github.com/special-place-ai-heaven/symforge/commit/37a274952a99555e23368eafb58fd0b173e1a80a))

## [11.8.4](https://github.com/special-place-ai-heaven/symforge/compare/v11.8.3...v11.8.4) (2026-10-18)


### Bug Fixes

* **ci:** build the Windows release binary and drop macOS ([#801](https://github.com/special-place-ai-heaven/symforge/issues/801)) ([2c9b00e](https://github.com/special-place-ai-heaven/symforge/commit/2c9b00ee52f32105db10d777dee5f472e491ec51))

## [11.8.3](https://github.com/special-place-ai-heaven/symforge/compare/v11.8.2...v11.8.3) (2026-10-18)


### Bug Fixes

* **embed:** land AAP 11.8.2 replay delta (C1-C2, C6-C12) ([#802](https://github.com/special-place-ai-heaven/symforge/issues/802)) ([4b170b3](https://github.com/special-place-ai-heaven/symforge/commit/4b170b37942895c5dbe339b92133c0149ddf90cd))

## [11.8.2](https://github.com/special-place-ai-heaven/symforge/compare/v11.8.1...v11.8.2) (2026-10-18)


### Bug Fixes

* **ci:** download release assets after checkout ([#799](https://github.com/special-place-ai-heaven/symforge/issues/799)) ([3cca590](https://github.com/special-place-ai-heaven/symforge/commit/3cca5906487432fb77904e555eefb897e3dbf3e8))

## [11.8.1](https://github.com/special-place-ai-heaven/symforge/compare/v11.8.0...v11.8.1) (2026-10-18)


### Bug Fixes

* **ci:** build only the Linux release binary on fresh runners ([#797](https://github.com/special-place-ai-heaven/symforge/issues/797)) ([03124cc](https://github.com/special-place-ai-heaven/symforge/commit/03124cc0b5eebc2bf6a2a29332c1e372255cfce8))

## [11.8.0](https://github.com/special-place-ai-heaven/symforge/compare/v11.7.2...v11.8.0) (2026-10-18)


### Features

* **embed:** expire unstarted replay leases and report census file status ([#793](https://github.com/special-place-ai-heaven/symforge/issues/793)) ([42d2299](https://github.com/special-place-ai-heaven/symforge/commit/42d2299f7c9adfe664d5cdb0baacc1be224743ba))


### Bug Fixes

* **ci:** install Python before the release ref check ([#794](https://github.com/special-place-ai-heaven/symforge/issues/794)) ([0ea7745](https://github.com/special-place-ai-heaven/symforge/commit/0ea7745d4f9f81ecc6abcfc2225263fc98ce3ebc))
* **ci:** install the GitHub CLI on fresh release runners ([#795](https://github.com/special-place-ai-heaven/symforge/issues/795)) ([9883884](https://github.com/special-place-ai-heaven/symforge/commit/98838841c50d47a66374977c56f096fe15296160))

## [11.7.2](https://github.com/special-place-ai-heaven/symforge/compare/v11.7.1...v11.7.2) (2026-10-11)


### Bug Fixes

* **resources:** complete typed outcomes on MCP and embed ([#786](https://github.com/special-place-ai-heaven/symforge/issues/786)) ([c76e486](https://github.com/special-place-ai-heaven/symforge/commit/c76e4862d30082d92f586f057e4e9d8355af9da5))

## [11.7.1](https://github.com/special-place-ai-heaven/symforge/compare/v11.7.0...v11.7.1) (2026-10-11)


### Bug Fixes

* **resources:** decide resource and read-tool outcomes from typed results ([#784](https://github.com/special-place-ai-heaven/symforge/issues/784)) ([562baa7](https://github.com/special-place-ai-heaven/symforge/commit/562baa7517f8da6e0b1c77d720464d7bb63c7ce8))
* **resources:** fail resources/read for missing targets, unready index and bad requests ([#783](https://github.com/special-place-ai-heaven/symforge/issues/783)) ([0a00beb](https://github.com/special-place-ai-heaven/symforge/commit/0a00beb390ab083483515d1b5e2d5f66c8d0151d))

## [11.7.0](https://github.com/special-place-ai-heaven/symforge/compare/v11.6.0...v11.7.0) (2026-10-10)


### Features

* **embed:** full MCP parity for every tool, resource and prompt ([#780](https://github.com/special-place-ai-heaven/symforge/issues/780)) ([98b644b](https://github.com/special-place-ai-heaven/symforge/commit/98b644bd5b9f25f2a0b0537953aa20c587d5068d))

## [11.6.0](https://github.com/special-place-ai-heaven/symforge/compare/v11.5.6...v11.6.0) (2026-10-10)


### Features

* **embed:** native parity v1 lanes, shared replay gate and regression fixes ([#778](https://github.com/special-place-ai-heaven/symforge/issues/778)) ([368ec43](https://github.com/special-place-ai-heaven/symforge/commit/368ec439e6a50ae9148f341ed06273e0bbe69620))

## [11.5.6](https://github.com/special-place-ai-heaven/symforge/compare/v11.5.5...v11.5.6) (2026-10-07)


### Bug Fixes

* **read-gate:** refuse Windows named pipes before a blocking read ([#776](https://github.com/special-place-ai-heaven/symforge/issues/776)) ([1698cc6](https://github.com/special-place-ai-heaven/symforge/commit/1698cc62a7783135e91865ccf27480d2d7df4e75)), closes [#761](https://github.com/special-place-ai-heaven/symforge/issues/761)

## [11.5.5](https://github.com/special-place-ai-heaven/symforge/compare/v11.5.4...v11.5.5) (2026-10-06)


### Bug Fixes

* **knowledge:** clear dismissed secret-scan findings for indexing, not only reads ([#774](https://github.com/special-place-ai-heaven/symforge/issues/774)) ([25de46c](https://github.com/special-place-ai-heaven/symforge/commit/25de46c285a0b1ebbf51c1f990ab42f19b95b005))

## [11.5.4](https://github.com/special-place-ai-heaven/symforge/compare/v11.5.3...v11.5.4) (2026-10-05)


### Bug Fixes

* preserve retrieval evidence and frame hook HTTP responses ([7e1ae3c](https://github.com/special-place-ai-heaven/symforge/commit/7e1ae3c399b0b72ad0921241985d34e9d6e7e1f0))
* preserve retrieval evidence and frame hook HTTP responses ([594d3e4](https://github.com/special-place-ai-heaven/symforge/commit/594d3e458d2911b582949c656f9c01b6d385dfb2))
* skip AST evidence for configuration formats ([d2a90de](https://github.com/special-place-ai-heaven/symforge/commit/d2a90de7e50a492619501af306f31edce5448977))
* skip config AST evidence and align tool snapshots ([#772](https://github.com/special-place-ai-heaven/symforge/issues/772)) ([8d190e3](https://github.com/special-place-ai-heaven/symforge/commit/8d190e3a431e9f56d7f3914fbd05f621239dc4c9))

## [11.5.3](https://github.com/special-place-ai-heaven/symforge/compare/v11.5.2...v11.5.3) (2026-10-02)


### Performance Improvements

* **live_index:** cut the cold session-open Ready tail ([322ddbe](https://github.com/special-place-ai-heaven/symforge/commit/322ddbe7522376f7e379429301aa94364015a837))

## [11.5.2](https://github.com/special-place-ai-heaven/symforge/compare/v11.5.1...v11.5.2) (2026-10-02)


### Performance Improvements

* **live_index:** defer knowledge bridge off restart-restore Ready ([24fcd4c](https://github.com/special-place-ai-heaven/symforge/commit/24fcd4cda911abe589ef0d1361e3691e5b5aebcb))
* **live_index:** persist trigram index in snapshots ([34cd856](https://github.com/special-place-ai-heaven/symforge/commit/34cd8560f667f631ff5f80d1bffcabb00611b218))

## [11.5.1](https://github.com/special-place-ai-heaven/symforge/compare/v11.5.0...v11.5.1) (2026-10-02)


### Bug Fixes

* **034:** close secret_remediate post-clear honesty gaps ([ccbf853](https://github.com/special-place-ai-heaven/symforge/commit/ccbf853fabdee74ac9bc6e794c15683246ab9d46))

## [11.5.0](https://github.com/special-place-ai-heaven/symforge/compare/v11.4.2...v11.5.0) (2026-10-02)


### Features

* **034:** secret_remediate encrypt + dismiss (US3/US4 + soft residuals) ([f7c914a](https://github.com/special-place-ai-heaven/symforge/commit/f7c914a648bf1761364dc20d113be2889a88202a))

## [11.4.2](https://github.com/special-place-ai-heaven/symforge/compare/v11.4.1...v11.4.2) (2026-10-01)


### Bug Fixes

* **init:** rewrite MCP command and args as one launch pair ([de873f9](https://github.com/special-place-ai-heaven/symforge/commit/de873f9e0dcd83b8be5e102e127ad6d6edd719ec))

## [11.4.1](https://github.com/special-place-ai-heaven/symforge/compare/v11.4.0...v11.4.1) (2026-10-01)


### Bug Fixes

* **publish:** shrink the crates.io package under 10 MiB ([fade2c3](https://github.com/special-place-ai-heaven/symforge/commit/fade2c3c863305ae1271fd67de5255d4608955e6))

## [11.4.0](https://github.com/special-place-ai-heaven/symforge/compare/v11.3.11...v11.4.0) (2026-10-01)


### Features

* **034:** withheld meta + secret_remediate externalize MVP ([#745](https://github.com/special-place-ai-heaven/symforge/issues/745)) ([82de681](https://github.com/special-place-ai-heaven/symforge/commit/82de6812f0d3357557b21ecc4677af0ee0c213b3))

## [11.3.11](https://github.com/special-place-ai-heaven/symforge/compare/v11.3.10...v11.3.11) (2026-10-01)


### Bug Fixes

* **persist:** keep terminal catalog entries across snapshot restore ([#739](https://github.com/special-place-ai-heaven/symforge/issues/739)) ([17e2831](https://github.com/special-place-ai-heaven/symforge/commit/17e28312e9b3916c70e6b5ee65ca046b3a4b57c4))

## [11.3.10](https://github.com/special-place-ai-heaven/symforge/compare/v11.3.9...v11.3.10) (2026-10-01)


### Bug Fixes

* **knowledge:** withhold plaintext credential values under quoted keys without flagging UI labels ([#738](https://github.com/special-place-ai-heaven/symforge/issues/738)) ([d8ee3d0](https://github.com/special-place-ai-heaven/symforge/commit/d8ee3d0c5e2bb1e75731e8e0e539851b43e55de8))

## [11.3.9](https://github.com/special-place-ai-heaven/symforge/compare/v11.3.8...v11.3.9) (2026-09-30)


### Performance Improvements

* **stdio:** ask for client roots as soon as the session initializes ([2a4686d](https://github.com/special-place-ai-heaven/symforge/commit/2a4686d645ccf74e2a6c94280692fc506f687b29))

## [11.3.8](https://github.com/special-place-ai-heaven/symforge/compare/v11.3.7...v11.3.8) (2026-09-30)


### Bug Fixes

* **update:** install into the running copy's prefix and stop the launcher flagging itself ([#735](https://github.com/special-place-ai-heaven/symforge/issues/735)) ([9adf0ac](https://github.com/special-place-ai-heaven/symforge/commit/9adf0ac75e2396bfb838098ea7ada9ada760c5ac))


### Performance Improvements

* **index:** update trigrams by diff and settle the snapshot-verify review nits ([#733](https://github.com/special-place-ai-heaven/symforge/issues/733)) ([e407925](https://github.com/special-place-ai-heaven/symforge/commit/e40792502c07ab3d2f8ba2404059bb0b981cdefd))

## [11.3.7](https://github.com/special-place-ai-heaven/symforge/compare/v11.3.6...v11.3.7) (2026-09-30)


### Bug Fixes

* **security:** refuse credential-directory roots, case-fold path rules, and match nested gitignore like git ([#732](https://github.com/special-place-ai-heaven/symforge/issues/732)) ([5a371ac](https://github.com/special-place-ai-heaven/symforge/commit/5a371acc7a0d0cff1e586a806a9fd8c1c56c5635))


### Performance Improvements

* **index:** parse the largest files first and remove the superlinear parse cost ([#730](https://github.com/special-place-ai-heaven/symforge/issues/730)) ([2b39769](https://github.com/special-place-ai-heaven/symforge/commit/2b3976946aeed630db9a4cfb547a35d6fec5ee65))

## [11.3.6](https://github.com/special-place-ai-heaven/symforge/compare/v11.3.5...v11.3.6) (2026-09-30)


### Bug Fixes

* **daemon:** reuse live projects across sessions and skip same-root rebinds ([#729](https://github.com/special-place-ai-heaven/symforge/issues/729)) ([a135d90](https://github.com/special-place-ai-heaven/symforge/commit/a135d9080fdaffe2b0649cf8250b4d997df15742))
* **knowledge:** stop secret-scan false positives on ordinary source and name the rule in refusals ([#724](https://github.com/special-place-ai-heaven/symforge/issues/724)) ([8b89efa](https://github.com/special-place-ai-heaven/symforge/commit/8b89efaed070b29c242ec37ecbdf57cde45b594f))

## [11.3.5](https://github.com/special-place-ai-heaven/symforge/compare/v11.3.4...v11.3.5) (2026-09-30)


### Bug Fixes

* **persist:** verify restored snapshots once, withhold what cannot be verified, and never persist an unverified seed ([#726](https://github.com/special-place-ai-heaven/symforge/issues/726)) ([1fef60c](https://github.com/special-place-ai-heaven/symforge/commit/1fef60c30791d478fea54f6a195e86340463f1df))

## [11.3.4](https://github.com/special-place-ai-heaven/symforge/compare/v11.3.3...v11.3.4) (2026-09-30)


### Bug Fixes

* **security:** refuse path aliases, symlink escapes and non-canonical spellings of repository paths ([#723](https://github.com/special-place-ai-heaven/symforge/issues/723)) ([8cbb4aa](https://github.com/special-place-ai-heaven/symforge/commit/8cbb4aa9663c5f379633195bedfa7c32a4a2dd00))

## [11.3.3](https://github.com/special-place-ai-heaven/symforge/compare/v11.3.2...v11.3.3) (2026-09-30)


### Bug Fixes

* **daemon:** reap sessions whose process died and report heartbeating versus stale ([#718](https://github.com/special-place-ai-heaven/symforge/issues/718)) ([fd8c3de](https://github.com/special-place-ai-heaven/symforge/commit/fd8c3de1998a6a4960d41848fd59530c2ecd5d79))
* **protocol:** upgrade rmcp to 3.5.0 and clear its sticky metadata requirement after initialize ([#719](https://github.com/special-place-ai-heaven/symforge/issues/719)) ([5f56f19](https://github.com/special-place-ai-heaven/symforge/commit/5f56f1973f73b86d870834c232a42ceb39e2cc1a))
* **windows:** make the windows-native CI job green ([#722](https://github.com/special-place-ai-heaven/symforge/issues/722)) ([a9f08e4](https://github.com/special-place-ai-heaven/symforge/commit/a9f08e4101b242f6d549a7e79fe1e31d6c1b5f7c))

## [11.3.2](https://github.com/special-place-ai-heaven/symforge/compare/v11.3.1...v11.3.2) (2026-09-30)


### Bug Fixes

* **init:** stop pinning global harness configs to one project and honor CLAUDE_PROJECT_DIR ([#714](https://github.com/special-place-ai-heaven/symforge/issues/714)) ([79e1874](https://github.com/special-place-ai-heaven/symforge/commit/79e1874c53ee822ce7d610357e6f0456ffbd723b))
* **stdio:** answer initialize before the daemon index is ready ([#716](https://github.com/special-place-ai-heaven/symforge/issues/716)) ([29b9153](https://github.com/special-place-ai-heaven/symforge/commit/29b91531dc37792a0788838e8fe7bf31e9f649ff))
* **update:** keep live sessions alive and verify the new binary ([#715](https://github.com/special-place-ai-heaven/symforge/issues/715)) ([cf3a2ff](https://github.com/special-place-ai-heaven/symforge/commit/cf3a2ffed2d74c2fd9baaa835db20cf3a7b50895))

## [11.3.1](https://github.com/special-place-ai-heaven/symforge/compare/v11.3.0...v11.3.1) (2026-09-29)


### Bug Fixes

* **ci:** move SYMFORGE_HOME off the job-level runner context ([#712](https://github.com/special-place-ai-heaven/symforge/issues/712)) ([b896678](https://github.com/special-place-ai-heaven/symforge/commit/b896678c26daed0918cf8ca0e416f7bd50d0a281))

## [11.3.0](https://github.com/special-place-ai-heaven/symforge/compare/v11.2.0...v11.3.0) (2026-09-17)


### Features

* **embed:** add sole-owner close, census types, and knowledge retrieval seam ([#702](https://github.com/special-place-ai-heaven/symforge/issues/702)) ([2027a8b](https://github.com/special-place-ai-heaven/symforge/commit/2027a8b5ea0965ec0955874e7c44a7dbdba9bb89))
* **embed:** process-wide ownership, cooperative close, census, progress and honest search scope (CR-0, CR-1, CR-2, CR-3, F-1, F-2) ([#703](https://github.com/special-place-ai-heaven/symforge/issues/703)) ([8b1c8b4](https://github.com/special-place-ai-heaven/symforge/commit/8b1c8b409f3653cfef1906231c51a7fd29ee9b6e))


### Bug Fixes

* **embed:** pin export-delta hash to the [#704](https://github.com/special-place-ai-heaven/symforge/issues/704) contract ([#705](https://github.com/special-place-ai-heaven/symforge/issues/705)) ([bc3cba5](https://github.com/special-place-ai-heaven/symforge/commit/bc3cba57ea250eda11547f8f4925a3e5f786835d))
* **embed:** record census, progress, and knowledge methods on the handle impl ([#704](https://github.com/special-place-ai-heaven/symforge/issues/704)) ([c14d6f3](https://github.com/special-place-ai-heaven/symforge/commit/c14d6f301a620fbd22ab4d96e12f5ba438b5e53a))
* **lifecycle:** wire SnapshotStore into the snapshot restore path ([#695](https://github.com/special-place-ai-heaven/symforge/issues/695)) ([6f53ca1](https://github.com/special-place-ai-heaven/symforge/commit/6f53ca10c60b4e601e82d8350921831f465a6e0f))

## [11.2.0](https://github.com/special-place-ai-heaven/symforge/compare/v11.1.5...v11.2.0) (2026-09-13)


### Features

* **embed:** activate live embedded indexing ([56ea56a](https://github.com/special-place-ai-heaven/symforge/commit/56ea56a1a89a35215013fd13aed8f339aa653230))


### Bug Fixes

* **protocol:** close admission metadata and snapshot races ([9cb391d](https://github.com/special-place-ai-heaven/symforge/commit/9cb391ddf801ad0873277440c7e4da23bc5fa4b1))
* **protocol:** withhold demoted paths and bind the untracked sweep to one publication ([5a8e7cb](https://github.com/special-place-ai-heaven/symforge/commit/5a8e7cb9a5392ed40b94569bd75391a3d1443ce9))
* **protocol:** withhold demoted paths and bind the untracked sweep to… ([d07c43f](https://github.com/special-place-ai-heaven/symforge/commit/d07c43f1bbff8f6f4f62ea3c5b6388c5f44b6e00))
* **windows:** stable physical-root anchor and native test/CI coverage ([8d910a2](https://github.com/special-place-ai-heaven/symforge/commit/8d910a2c17e59a8f0ca9c7e5c9116cbaff6cde70))

## [11.1.5](https://github.com/special-place-ai-heaven/symforge/compare/v11.1.4...v11.1.5) (2026-09-07)


### Bug Fixes

* **lifecycle:** rebind admission identity on same-path physical replacement (B1 / Seam 5) ([#694](https://github.com/special-place-ai-heaven/symforge/issues/694)) ([65a866d](https://github.com/special-place-ai-heaven/symforge/commit/65a866d7289b0778531e1df34e125081b7347978))
* **lifecycle:** refuse get_file while snapshot verify is pending (Seam 4 + B4) ([#693](https://github.com/special-place-ai-heaven/symforge/issues/693)) ([982bf41](https://github.com/special-place-ai-heaven/symforge/commit/982bf41e82cc9cac6786c33709f3a5f033d9360f))

## [11.1.4](https://github.com/special-place-ai-heaven/symforge/compare/v11.1.3...v11.1.4) (2026-09-07)


### Bug Fixes

* **persist:** drop pub serialize_index Complete+None mint door ([#687](https://github.com/special-place-ai-heaven/symforge/issues/687)) ([d73fc67](https://github.com/special-place-ai-heaven/symforge/commit/d73fc67846f815533cf81bf2ada6339bb1684fc4))
* **watcher:** refuse observed admission into cold EmptyBootstrap placeholder (Track A Seam 1) ([#690](https://github.com/special-place-ai-heaven/symforge/issues/690)) ([db1a563](https://github.com/special-place-ai-heaven/symforge/commit/db1a563f4d22d78a037fd676bf93efd1845e01d9))

## [11.1.3](https://github.com/special-place-ai-heaven/symforge/compare/v11.1.2...v11.1.3) (2026-09-07)


### Bug Fixes

* **index:** P1-04 reload commit-point carry for outside-lock admissions ([#683](https://github.com/special-place-ai-heaven/symforge/issues/683)) ([44e3230](https://github.com/special-place-ai-heaven/symforge/commit/44e3230c8be86a79c979b693f41925d81b6511cf))

## [11.1.2](https://github.com/special-place-ai-heaven/symforge/compare/v11.1.1...v11.1.2) (2026-09-03)


### Bug Fixes

* **persist:** refuse checkpoint when published manifest is absent ([#680](https://github.com/special-place-ai-heaven/symforge/issues/680)) ([5936c99](https://github.com/special-place-ai-heaven/symforge/commit/5936c992e7713b339813bb7fc3962c2eaebb842c))

## [11.1.1](https://github.com/special-place-ai-heaven/symforge/compare/v11.1.0...v11.1.1) (2026-09-03)


### Bug Fixes

* **daemon:** single-flight cold load on first open ([#676](https://github.com/special-place-ai-heaven/symforge/issues/676)) ([b178bbd](https://github.com/special-place-ai-heaven/symforge/commit/b178bbd6b59393c3fe8a89396a866e5c6d0cfdf0))

## [11.1.0](https://github.com/special-place-ai-heaven/symforge/compare/v11.0.13...v11.1.0) (2026-09-02)


### Features

* **032:** repeat-call notice and ledger retry collapse ([#672](https://github.com/special-place-ai-heaven/symforge/issues/672)) ([4d4c49f](https://github.com/special-place-ai-heaven/symforge/commit/4d4c49fc0f3441d1ff24e2cdab18162bbc4eabeb))

## [11.0.13](https://github.com/special-place-ai-heaven/symforge/compare/v11.0.12...v11.0.13) (2026-09-02)


### Bug Fixes

* **release:** accept a release PR merged ahead of a queued push run ([#667](https://github.com/special-place-ai-heaven/symforge/issues/667)) ([e541e9a](https://github.com/special-place-ai-heaven/symforge/commit/e541e9a30a5619d33b12e9a4ac9459f0835da089))
* **tests:** move the hook round-trip latency bound into an ignored smoke ([#668](https://github.com/special-place-ai-heaven/symforge/issues/668)) ([f7d834e](https://github.com/special-place-ai-heaven/symforge/commit/f7d834eae54b4c27394579ce643e576d75db655d))

## [11.0.12](https://github.com/special-place-ai-heaven/symforge/compare/v11.0.11...v11.0.12) (2026-08-25)


### Bug Fixes

* **edit:** let the edit envelope outrank echoed refusal phrases ([#665](https://github.com/special-place-ai-heaven/symforge/issues/665)) ([5bd5eaf](https://github.com/special-place-ai-heaven/symforge/commit/5bd5eafc5c306bcb821e978e59995372c1e028c7))

## [11.0.11](https://github.com/special-place-ai-heaven/symforge/compare/v11.0.10...v11.0.11) (2026-08-25)


### Bug Fixes

* **index:** classify exact test stems and strip sentence marks from ask paths ([#658](https://github.com/special-place-ai-heaven/symforge/issues/658)) ([c636b07](https://github.com/special-place-ai-heaven/symforge/commit/c636b078bdf84d8da7825f9515b1df64d6d33045))

## [11.0.10](https://github.com/special-place-ai-heaven/symforge/compare/v11.0.9...v11.0.10) (2026-08-25)


### Bug Fixes

* **edit:** report every mutation that applied nothing as an MCP error ([#657](https://github.com/special-place-ai-heaven/symforge/issues/657)) ([d4c5b6c](https://github.com/special-place-ai-heaven/symforge/commit/d4c5b6c9233cb5c6a5f4a8a85a8c3ec6f150fbbb))

## [11.0.9](https://github.com/special-place-ai-heaven/symforge/compare/v11.0.8...v11.0.9) (2026-08-24)


### Bug Fixes

* **daemon:** retire joined-live daemon bootstrap failures ([#648](https://github.com/special-place-ai-heaven/symforge/issues/648)) ([972af23](https://github.com/special-place-ai-heaven/symforge/commit/972af23e1f518abb8f694f9749fa0a66b9fcc1c0))
* **protocol:** avoid false watcher gap on same-root reindex ([#652](https://github.com/special-place-ai-heaven/symforge/issues/652)) ([05f7e60](https://github.com/special-place-ai-heaven/symforge/commit/05f7e60e4e1bbcb1d811f4c93c49a23910a7ba06))

## [11.0.8](https://github.com/special-place-ai-heaven/symforge/compare/v11.0.7...v11.0.8) (2026-08-24)


### Bug Fixes

* **daemon:** make the idle-shutdown test observation non-racy ([#645](https://github.com/special-place-ai-heaven/symforge/issues/645)) ([2e848d8](https://github.com/special-place-ai-heaven/symforge/commit/2e848d870cd6d30b6b866eee40280b1deaafc04a))

## [11.0.7](https://github.com/special-place-ai-heaven/symforge/compare/v11.0.6...v11.0.7) (2026-08-24)


### Bug Fixes

* **deps:** require patched cap-std floor ([#642](https://github.com/special-place-ai-heaven/symforge/issues/642)) ([12864dc](https://github.com/special-place-ai-heaven/symforge/commit/12864dc4b4367ae9bd4821e003488505a5408450))
* **watcher:** complete the observer-gap latch on every uncovered path ([#643](https://github.com/special-place-ai-heaven/symforge/issues/643)) ([cb1ad24](https://github.com/special-place-ai-heaven/symforge/commit/cb1ad245b472855c27f796dda55024be6bbc516f))

## [11.0.6](https://github.com/special-place-ai-heaven/symforge/compare/v11.0.5...v11.0.6) (2026-08-23)


### Bug Fixes

* **harness:** name which field is stale instead of only that it is ([#636](https://github.com/special-place-ai-heaven/symforge/issues/636)) ([d403feb](https://github.com/special-place-ai-heaven/symforge/commit/d403febe9f47496b67346ed68f7eae6155c30beb))

## [11.0.5](https://github.com/special-place-ai-heaven/symforge/compare/v11.0.4...v11.0.5) (2026-08-23)


### Bug Fixes

* **freshness:** latch the observer gap and do not retire it on an ordinary reconcile ([9b3ebb3](https://github.com/special-place-ai-heaven/symforge/commit/9b3ebb3e952d8e5adab9375221b711816f0b2a1f))

## [11.0.4](https://github.com/special-place-ai-heaven/symforge/compare/v11.0.3...v11.0.4) (2026-08-23)


### Bug Fixes

* **activation:** retry reappeared pending admission ([2e7f2ed](https://github.com/special-place-ai-heaven/symforge/commit/2e7f2ed6bcb9d9dc2bcf7b82c920c7d94260dc61))

## [11.0.3](https://github.com/special-place-ai-heaven/symforge/compare/v11.0.2...v11.0.3) (2026-08-23)


### Bug Fixes

* **activation:** re-admit when a joined occupancy is stopped mid-flight ([d1a6923](https://github.com/special-place-ai-heaven/symforge/commit/d1a69233102387f4da9c5c5772c86de2025f6aa2))

## [11.0.2](https://github.com/special-place-ai-heaven/symforge/compare/v11.0.1...v11.0.2) (2026-08-22)


### Bug Fixes

* **ci:** fail closed on Release range lookup errors ([62abbc8](https://github.com/special-place-ai-heaven/symforge/commit/62abbc8ffc044f79ff76834f25a23c3579c3edde))
* retire failed daemon admissions ([c41042e](https://github.com/special-place-ai-heaven/symforge/commit/c41042e792f7ebb3b3a9924e0ac1db39caf3db30))

## [11.0.1](https://github.com/special-place-ai-heaven/symforge/compare/v11.0.0...v11.0.1) (2026-08-22)


### Bug Fixes

* **daemon:** restart the observer when an in-place reload fails ([d6552a9](https://github.com/special-place-ai-heaven/symforge/commit/d6552a9c0dca1d45b2118df7a1ee93aad87e882f))

## [11.0.0](https://github.com/special-place-ai-heaven/symforge/compare/v10.11.1...v11.0.0) (2026-08-20)


### ⚠ BREAKING CHANGES

* **feature-020:** activate the preventive index lifecycle (V11 cut) ([#601](https://github.com/special-place-ai-heaven/symforge/issues/601))

### Features

* **feature-020:** activate the preventive index lifecycle (V11 cut) ([#601](https://github.com/special-place-ai-heaven/symforge/issues/601)) ([35364b8](https://github.com/special-place-ai-heaven/symforge/commit/35364b8428c971fb3bddc13149c1cc42d51f412c))

## [10.11.1](https://github.com/special-place-ai-heaven/symforge/compare/v10.11.0...v10.11.1) (2026-08-18)


### Bug Fixes

* track .specify and .claude/skills so worktrees inherit spec-kit ([#598](https://github.com/special-place-ai-heaven/symforge/issues/598)) ([4a57aa2](https://github.com/special-place-ai-heaven/symforge/commit/4a57aa22f51f7487f551b639b8005b6a37cab009))

## [10.11.0](https://github.com/special-place-ai-heaven/symforge/compare/v10.10.0...v10.11.0) (2026-08-18)


### Features

* **feature-020:** Slice 4 pair 5 - dark snapshot migration ([#597](https://github.com/special-place-ai-heaven/symforge/issues/597)) ([53b7193](https://github.com/special-place-ai-heaven/symforge/commit/53b71939544e8c29d3749c42a96c787714a18c57))

## [10.10.0](https://github.com/special-place-ai-heaven/symforge/compare/v10.9.0...v10.10.0) (2026-08-18)


### Features

* **feature-020:** Slice 4 pair 4 - dark observer accumulator and handoff ([#595](https://github.com/special-place-ai-heaven/symforge/issues/595)) ([f541e6e](https://github.com/special-place-ai-heaven/symforge/commit/f541e6ecba4d07f454c5fcd001bf88fe3e3e58d0))

## [10.9.0](https://github.com/special-place-ai-heaven/symforge/compare/v10.8.0...v10.9.0) (2026-08-18)


### Features

* **feature-020:** Slice 4 pair 3 - dark strict query leases ([#593](https://github.com/special-place-ai-heaven/symforge/issues/593)) ([d9cbc44](https://github.com/special-place-ai-heaven/symforge/commit/d9cbc44697998b94718cb6c38880045fe5f21c05))

## [10.8.0](https://github.com/special-place-ai-heaven/symforge/compare/v10.7.0...v10.8.0) (2026-08-18)


### Features

* **feature-020:** Slice 4 pair 2 - dark rolling verification ([#591](https://github.com/special-place-ai-heaven/symforge/issues/591)) ([81aff80](https://github.com/special-place-ai-heaven/symforge/commit/81aff80ad02c7456aab81e8bbb195d9196c2278d))

## [10.7.0](https://github.com/special-place-ai-heaven/symforge/compare/v10.6.2...v10.7.0) (2026-08-18)


### Features

* **feature-020:** Slice 4 pair 1 - dark supervisor and candidate pipeline ([#589](https://github.com/special-place-ai-heaven/symforge/issues/589)) ([270f22c](https://github.com/special-place-ai-heaven/symforge/commit/270f22cd1e8ff2b4e4fd2d1feeb7cf9428cfe6ff))

## [10.6.2](https://github.com/special-place-ai-heaven/symforge/compare/v10.6.1...v10.6.2) (2026-08-17)


### Bug Fixes

* **ccr:** route symforge_retrieve through the daemon so handles redeem ([#586](https://github.com/special-place-ai-heaven/symforge/issues/586)) ([cfa015e](https://github.com/special-place-ai-heaven/symforge/commit/cfa015eca32f342d9eb1896089e5c7e92221374d))

## [10.6.1](https://github.com/special-place-ai-heaven/symforge/compare/v10.6.0...v10.6.1) (2026-08-17)


### Bug Fixes

* **feature-020:** carry the Slice 3 PR 4 landing into the release notes ([#582](https://github.com/special-place-ai-heaven/symforge/issues/582)) ([04537c8](https://github.com/special-place-ai-heaven/symforge/commit/04537c8b39a8b48be09a543e93381d487ef957aa))
* **session-cache:** redeem read-path cache hits through CCR ([#583](https://github.com/special-place-ai-heaven/symforge/issues/583)) ([f48f37a](https://github.com/special-place-ai-heaven/symforge/commit/f48f37a4250fb087a2e709e551348864cd6bbad7))

## [10.6.0](https://github.com/special-place-ai-heaven/symforge/compare/v10.5.0...v10.6.0) (2026-08-14)


### Features

* **feature-020:** Slice 3 PR 3 — dark runtime, wrap table, AAP receipt, and call-edge proof ([#578](https://github.com/special-place-ai-heaven/symforge/issues/578)) ([6d1c58d](https://github.com/special-place-ai-heaven/symforge/commit/6d1c58df731910b6e8ee6c5a61a5d01f9e3be8ae))

## [10.5.0](https://github.com/special-place-ai-heaven/symforge/compare/v10.4.1...v10.5.0) (2026-08-14)


### Features

* **feature-020:** Slice 3 PR 1 — provenance types on the frozen contract ([#573](https://github.com/special-place-ai-heaven/symforge/issues/573)) ([1f8dcff](https://github.com/special-place-ai-heaven/symforge/commit/1f8dcffb50be38fe84f127f9db765de015c6ed2e))
* **feature-020:** Slice 3 PR 2 — named read stores and single-capture seams ([#575](https://github.com/special-place-ai-heaven/symforge/issues/575)) ([e15848a](https://github.com/special-place-ai-heaven/symforge/commit/e15848a220994fc90e73e40e6adf78893294a949))


### Bug Fixes

* **release:** teardown tolerates a fixture path that is already gone ([#576](https://github.com/special-place-ai-heaven/symforge/issues/576)) ([fc8761c](https://github.com/special-place-ai-heaven/symforge/commit/fc8761c73440aa3dc86334a0fd4484b5eb741e2a))

## [10.4.1](https://github.com/special-place-ai-heaven/symforge/compare/v10.4.0...v10.4.1) (2026-08-13)


### Bug Fixes

* **read-gate:** admit git-object reads in the symbol diff lane ([#571](https://github.com/special-place-ai-heaven/symforge/issues/571)) ([7492917](https://github.com/special-place-ai-heaven/symforge/commit/7492917c2631d2cb703194b4c4d959d81914e584))

## [10.4.0](https://github.com/special-place-ai-heaven/symforge/compare/v10.3.0...v10.4.0) (2026-08-13)


### Features

* **feature-020:** Slice 2 — registry tombstones and process-wide capacity ([#565](https://github.com/special-place-ai-heaven/symforge/issues/565)) ([6c3794f](https://github.com/special-place-ai-heaven/symforge/commit/6c3794f308aae143f63f6eb689fcf6ef2eaad84b))


### Bug Fixes

* **sidecar:** treat Windows verbatim roots as the same project ([#569](https://github.com/special-place-ai-heaven/symforge/issues/569)) ([39d2366](https://github.com/special-place-ai-heaven/symforge/commit/39d2366943e79aa29ed8338e0d6609b0d5b024b2))

## [10.3.0](https://github.com/special-place-ai-heaven/symforge/compare/v10.2.0...v10.3.0) (2026-08-13)


### Features

* **knowledge:** answer-first search_knowledge hits and global limit ([#563](https://github.com/special-place-ai-heaven/symforge/issues/563)) ([8c297b1](https://github.com/special-place-ai-heaven/symforge/commit/8c297b1dadf2b324f3729ec5c4b395e1a6fadb4d))


### Bug Fixes

* **knowledge:** report Unknown lifecycle when no evidence exists ([#562](https://github.com/special-place-ai-heaven/symforge/issues/562)) ([b00a8a3](https://github.com/special-place-ai-heaven/symforge/commit/b00a8a3fafec7b25ce57e5fd87145b3fbf2659a2))
* **release:** do not treat an untagged release merge as a silent skip ([#564](https://github.com/special-place-ai-heaven/symforge/issues/564)) ([4fc7a44](https://github.com/special-place-ai-heaven/symforge/commit/4fc7a44530e79dc6227ab3857460898855acb8df))

## [10.2.0](https://github.com/special-place-ai-heaven/symforge/compare/v10.1.1...v10.2.0) (2026-08-12)


### Features

* **feature-020:** Slice 1 atomic mutation authority ([#560](https://github.com/special-place-ai-heaven/symforge/issues/560)) ([7966c9f](https://github.com/special-place-ai-heaven/symforge/commit/7966c9f863bf25e086be7bc496cc3bd03a5ec8cf))

## [10.1.1](https://github.com/special-place-ai-heaven/symforge/compare/v10.1.0...v10.1.1) (2026-08-12)


### Bug Fixes

* **feature-020:** amend the V11 refreeze so Slice 0 is executable ([#555](https://github.com/special-place-ai-heaven/symforge/issues/555)) ([9aaac47](https://github.com/special-place-ai-heaven/symforge/commit/9aaac472953784662da8c60f45162026db1a3a54))

## [10.1.0](https://github.com/special-place-ai-heaven/symforge/compare/v10.0.4...v10.1.0) (2026-08-12)


### Features

* **index:** freeze v11 lifecycle prevention contract and release gates ([#549](https://github.com/special-place-ai-heaven/symforge/issues/549)) ([7753996](https://github.com/special-place-ai-heaven/symforge/commit/7753996053bc9f59dbb10e59bcbc8b0394e417a3))


### Bug Fixes

* **release:** restore releases after the pre-activation gate skip ([#550](https://github.com/special-place-ai-heaven/symforge/issues/550)) ([bbbe2a9](https://github.com/special-place-ai-heaven/symforge/commit/bbbe2a94d27ce884c942bfcc0e6248dc1b849d54))

## [10.0.4](https://github.com/special-place-ai-heaven/symforge/compare/v10.0.3...v10.0.4) (2026-08-10)


### Bug Fixes

* gate sidecar enrichment on trusted index state ([#547](https://github.com/special-place-ai-heaven/symforge/issues/547)) ([3c169cf](https://github.com/special-place-ai-heaven/symforge/commit/3c169cf27f4b5409cfb404d074b7b3c2d92d703c))

## [10.0.3](https://github.com/special-place-ai-heaven/symforge/compare/v10.0.2...v10.0.3) (2026-08-10)


### Miscellaneous Chores

* release 10.0.3 ([d77c416](https://github.com/special-place-ai-heaven/symforge/commit/d77c416cb01a30751077eb679e365f522e9a3037))

## [10.0.2](https://github.com/special-place-ai-heaven/symforge/compare/v10.0.1...v10.0.2) (2026-08-10)


### Bug Fixes

* **daemon:** descriptor epoch, caller-root parity, typed refusals, fail-closed discovery ([4c1731b](https://github.com/special-place-ai-heaven/symforge/commit/4c1731b615097b2bd113de04a3661cbea958109a))
* **daemon:** per-session activation + bounded degraded rediscovery (worktree-routing incident) ([f56ffdd](https://github.com/special-place-ai-heaven/symforge/commit/f56ffdd73d34542f1aeb08117a05d87563b410a0))

## [10.0.1](https://github.com/special-place-ai-heaven/symforge/compare/v10.0.0...v10.0.1) (2026-08-07)


### Bug Fixes

* **live-index:** refuse Ready on a bootstrap placeholder with no bound root ([#541](https://github.com/special-place-ai-heaven/symforge/issues/541)) ([0949046](https://github.com/special-place-ai-heaven/symforge/commit/0949046f0d3d96d680fca9916f067540e9df7fb9))

## [10.0.0](https://github.com/special-place-ai-heaven/symforge/compare/v9.0.0...v10.0.0) (2026-08-07)


### ⚠ BREAKING CHANGES

* report only work that was actually verified (daemon identity, trust envelope, reconciliation, project routing) ([#538](https://github.com/special-place-ai-heaven/symforge/issues/538))

### Bug Fixes

* **knowledge:** protect the whole legal-provenance family from deletion ([#539](https://github.com/special-place-ai-heaven/symforge/issues/539)) ([fdc5a7a](https://github.com/special-place-ai-heaven/symforge/commit/fdc5a7a663053b119f9a5c82009fdb401260cce3))
* report only work that was actually verified (daemon identity, trust envelope, reconciliation, project routing) ([#538](https://github.com/special-place-ai-heaven/symforge/issues/538)) ([ec76c79](https://github.com/special-place-ai-heaven/symforge/commit/ec76c7944eaba50ead28c79b115bf06a79bf5f73))

## [9.0.0](https://github.com/special-place-ai-heaven/symforge/compare/v8.22.9...v9.0.0) (2026-08-06)


### ⚠ BREAKING CHANGES

* **embed:** mark SkipReason non_exhaustive before more variants land ([#536](https://github.com/special-place-ai-heaven/symforge/issues/536))

### Bug Fixes

* **embed:** mark SkipReason non_exhaustive before more variants land ([#536](https://github.com/special-place-ai-heaven/symforge/issues/536)) ([16b8f5d](https://github.com/special-place-ai-heaven/symforge/commit/16b8f5d071af11c81cc1e5d4269b104b32a96d3d))

## [8.22.9](https://github.com/special-place-ai-heaven/symforge/compare/v8.22.8...v8.22.9) (2026-08-06)


### Performance Improvements

* **curation:** probe the replay dir before computing a curation plan ([#532](https://github.com/special-place-ai-heaven/symforge/issues/532)) ([031165a](https://github.com/special-place-ai-heaven/symforge/commit/031165a0a23ed5ba3d3d7a296f3fa080cc4c377a))

## [8.22.8](https://github.com/special-place-ai-heaven/symforge/compare/v8.22.7...v8.22.8) (2026-08-06)


### Bug Fixes

* **admission:** stop laundering policy exclusions into a language verdict ([#530](https://github.com/special-place-ai-heaven/symforge/issues/530)) ([6c987df](https://github.com/special-place-ai-heaven/symforge/commit/6c987df5d63db0c397e85beb2ed587ecaf325f36))

## [8.22.7](https://github.com/special-place-ai-heaven/symforge/compare/v8.22.6...v8.22.7) (2026-08-05)


### Performance Improvements

* **publish:** split the index publication phase into named components ([#524](https://github.com/special-place-ai-heaven/symforge/issues/524)) ([7394508](https://github.com/special-place-ai-heaven/symforge/commit/7394508dcbd01bcdeae9cf524a1e72ae07a1d51b))

## [8.22.6](https://github.com/special-place-ai-heaven/symforge/compare/v8.22.5...v8.22.6) (2026-08-05)


### Performance Improvements

* **persist:** name the warm-restore derived-index phases ([#522](https://github.com/special-place-ai-heaven/symforge/issues/522)) ([4ad0599](https://github.com/special-place-ai-heaven/symforge/commit/4ad05990616234dea8f20d3ca11ae9ff7b42d637))

## [8.22.5](https://github.com/special-place-ai-heaven/symforge/compare/v8.22.4...v8.22.5) (2026-08-05)


### Performance Improvements

* **serve:** name the sub-phases of serve runtime construction ([#521](https://github.com/special-place-ai-heaven/symforge/issues/521)) ([7f8d7fe](https://github.com/special-place-ai-heaven/symforge/commit/7f8d7fee6a7a4a9be7e3b86c232bacc1ce3c5ffd))

## [8.22.4](https://github.com/special-place-ai-heaven/symforge/compare/v8.22.3...v8.22.4) (2026-08-05)


### Performance Improvements

* **knowledge:** stop cloning each card's anchor into every role ([#517](https://github.com/special-place-ai-heaven/symforge/issues/517)) ([fa450c3](https://github.com/special-place-ai-heaven/symforge/commit/fa450c371aa2cca9c7b47c5f1a5ef4c7350e3500))

## [8.22.3](https://github.com/special-place-ai-heaven/symforge/compare/v8.22.2...v8.22.3) (2026-08-05)


### Performance Improvements

* **ci:** drop rust-cache, it measured slower than no cache ([#515](https://github.com/special-place-ai-heaven/symforge/issues/515)) ([ad71301](https://github.com/special-place-ai-heaven/symforge/commit/ad71301bbbf8166250b62d9bf1396ab0d28c01fa))

## [8.22.2](https://github.com/special-place-ai-heaven/symforge/compare/v8.22.1...v8.22.2) (2026-08-05)


### Bug Fixes

* **hook:** stop asserting a symbol signal the body contradicts ([#513](https://github.com/special-place-ai-heaven/symforge/issues/513)) ([bddb924](https://github.com/special-place-ai-heaven/symforge/commit/bddb92485ae5519199e69f590edff1a34abc8f37))

## [8.22.1](https://github.com/special-place-ai-heaven/symforge/compare/v8.22.0...v8.22.1) (2026-08-05)


### Performance Improvements

* **ci:** cache Rust builds and drop the redundant cargo check ([#512](https://github.com/special-place-ai-heaven/symforge/issues/512)) ([2484500](https://github.com/special-place-ai-heaven/symforge/commit/24845001b07d129b1f6ecf902cf92867618b6f70))
* **surface:** drop inert schema bytes from tools/list ([#510](https://github.com/special-place-ai-heaven/symforge/issues/510)) ([1210d53](https://github.com/special-place-ai-heaven/symforge/commit/1210d53e00a22ef1c4a0750a808b13247bc596ae))

## [8.22.0](https://github.com/special-place-ai-heaven/symforge/compare/v8.21.0...v8.22.0) (2026-08-04)


### Features

* **embed:** engine_info, runtime guarantees, and an indexing-pool cap ([#507](https://github.com/special-place-ai-heaven/symforge/issues/507)) ([506fe30](https://github.com/special-place-ai-heaven/symforge/commit/506fe30403eaf3cff7be39055874c22de9294018))

## [8.21.0](https://github.com/special-place-ai-heaven/symforge/compare/v8.20.0...v8.21.0) (2026-08-04)


### Features

* **embed:** first-class per-file update/remove through the admission seam ([#505](https://github.com/special-place-ai-heaven/symforge/issues/505)) ([0355579](https://github.com/special-place-ai-heaven/symforge/commit/03555799751cbc86759ce864aa2c9e9c9e08072a))

## [8.20.0](https://github.com/special-place-ai-heaven/symforge/compare/v8.19.0...v8.20.0) (2026-08-04)


### Features

* **embed:** explicit portable snapshot import with identity rebind ([#503](https://github.com/special-place-ai-heaven/symforge/issues/503)) ([0b49518](https://github.com/special-place-ai-heaven/symforge/commit/0b49518dc4741e207d2a4f40273ad5dd4b3e89c2))

## [8.19.0](https://github.com/special-place-ai-heaven/symforge/compare/v8.18.1...v8.19.0) (2026-08-04)


### Features

* **embed:** export the snapshot-restore fast path on the facade ([#501](https://github.com/special-place-ai-heaven/symforge/issues/501)) ([c413282](https://github.com/special-place-ai-heaven/symforge/commit/c413282f60c459fb6c2b2adc25b9f5373615a800))


### Performance Improvements

* **026:** restore the persisted snapshot on serve startup ([#500](https://github.com/special-place-ai-heaven/symforge/issues/500)) ([02c538e](https://github.com/special-place-ai-heaven/symforge/commit/02c538e2cdadbe5e7cf90950854b4596815b7276))

## [8.18.1](https://github.com/special-place-ai-heaven/symforge/compare/v8.18.0...v8.18.1) (2026-08-04)


### Bug Fixes

* make Tier-2 advice and resolve-mode honest about withheld content ([#497](https://github.com/special-place-ai-heaven/symforge/issues/497)) ([67d494a](https://github.com/special-place-ai-heaven/symforge/commit/67d494a29a3cd2d17862f09ba0509b3b9d562aad))

## [8.18.0](https://github.com/special-place-ai-heaven/symforge/compare/v8.17.0...v8.18.0) (2026-08-04)


### Features

* **025:** enable MCP 2026-07-28 protocol policy and evidence disclosure (PR-B) ([#496](https://github.com/special-place-ai-heaven/symforge/issues/496)) ([ad64d02](https://github.com/special-place-ai-heaven/symforge/commit/ad64d02aeb1bb05abed550bba59f148804b0c919))

## [8.17.0](https://github.com/special-place-ai-heaven/symforge/compare/v8.16.9...v8.17.0) (2026-08-04)


### Features

* **025:** migrate to rmcp 3.1.0 at protocol parity (PR-A) ([#494](https://github.com/special-place-ai-heaven/symforge/issues/494)) ([2206fbc](https://github.com/special-place-ai-heaven/symforge/commit/2206fbc3322377fb974f7571fcfe845a61bbfd0f))

## [8.16.9](https://github.com/special-place-ai-heaven/symforge/compare/v8.16.8...v8.16.9) (2026-08-03)


### Bug Fixes

* **live-index:** report the full index build time and name every startup phase ([#488](https://github.com/special-place-ai-heaven/symforge/issues/488)) ([79053ab](https://github.com/special-place-ai-heaven/symforge/commit/79053ab9d6c11b243328684ecccbe9b44208067a))

## [8.16.8](https://github.com/special-place-ai-heaven/symforge/compare/v8.16.7...v8.16.8) (2026-08-03)


### Bug Fixes

* **023:** capture credentials inside inline arrays ([#486](https://github.com/special-place-ai-heaven/symforge/issues/486)) ([80cdb67](https://github.com/special-place-ai-heaven/symforge/commit/80cdb67e7038fb6b03cc6615291ff0dfe51d500c))
* **023:** gate raw-disk and working-tree content disclosure ([#485](https://github.com/special-place-ai-heaven/symforge/issues/485)) ([114b793](https://github.com/special-place-ai-heaven/symforge/commit/114b79337d3d79a2213ccbebf15764cc0f50ed62))

## [8.16.7](https://github.com/special-place-ai-heaven/symforge/compare/v8.16.6...v8.16.7) (2026-07-29)


### Bug Fixes

* bound stale sidecar descriptor scans ([827a8a3](https://github.com/special-place-ai-heaven/symforge/commit/827a8a32a4b7d4353774f67e4099c1ed9044ae7e))

## [8.16.6](https://github.com/special-place-ai-heaven/symforge/compare/v8.16.5...v8.16.6) (2026-07-27)


### Bug Fixes

* preserve serve restarts and local edit routing ([#479](https://github.com/special-place-ai-heaven/symforge/issues/479)) ([714a0a9](https://github.com/special-place-ai-heaven/symforge/commit/714a0a9806542e903f62ab9e81731beaaa2d8a68))

## [8.16.5](https://github.com/special-place-ai-heaven/symforge/compare/v8.16.4...v8.16.5) (2026-07-27)


### Bug Fixes

* **update:** robust Windows self-update — never hang, swap while binary is live ([#480](https://github.com/special-place-ai-heaven/symforge/issues/480)) ([a022717](https://github.com/special-place-ai-heaven/symforge/commit/a0227179cf6f656fcc5f7eaa288175a661a10abd))

## [8.16.4](https://github.com/special-place-ai-heaven/symforge/compare/v8.16.3...v8.16.4) (2026-07-26)


### Bug Fixes

* **release:** correct merge convention and surface fixes hidden from release-please ([#477](https://github.com/special-place-ai-heaven/symforge/issues/477)) ([9d59f49](https://github.com/special-place-ai-heaven/symforge/commit/9d59f49579b3d0f7b1ab1e1389db09cdad2709d3))

## [8.16.3](https://github.com/special-place-ai-heaven/symforge/compare/v8.16.2...v8.16.3) (2026-07-26)


### Bug Fixes

* **curation:** validate reviewed successor targets ([945fe6b](https://github.com/special-place-ai-heaven/symforge/commit/945fe6b866098ed8bf9ded2d4388640f4c98c701))

## [8.16.2](https://github.com/special-place-ai-heaven/symforge/compare/v8.16.1...v8.16.2) (2026-07-26)


### Bug Fixes

* **curation:** bind upserts to reviewed actions ([6aaab7b](https://github.com/special-place-ai-heaven/symforge/commit/6aaab7b8c0a34ce4247bb23032214b2710ab329e))
* **curation:** bind upserts to reviewed actions ([0c8e147](https://github.com/special-place-ai-heaven/symforge/commit/0c8e1475a31d394b5f5b003077a494bf291d5732))
* **curation:** pass generation to replay resume ([d182165](https://github.com/special-place-ai-heaven/symforge/commit/d1821651bd16d4af5aef3f7383c3ff88b192e161))
* **curation:** reauthorize pending replay writes ([c5cc103](https://github.com/special-place-ai-heaven/symforge/commit/c5cc103df7c9a29274ec72351f52d002eaf06a9c))
* **curation:** reauthorize pending replay writes ([70e5cc5](https://github.com/special-place-ai-heaven/symforge/commit/70e5cc565754831799aa508353415a46b6c8bdb8))

## [8.16.1](https://github.com/special-place-ai-heaven/symforge/compare/v8.16.0...v8.16.1) (2026-07-25)


### Bug Fixes

* **curation:** reject unauthorized policy removals ([c13927b](https://github.com/special-place-ai-heaven/symforge/commit/c13927b3e17ea5d86a67d695f0500c47a9cd91cc))
* **daemon:** keep idle shutdown from interrupting active requests ([82d7d3e](https://github.com/special-place-ai-heaven/symforge/commit/82d7d3e0c283b7b7d54264b5926de790b5c9ab24))
* **local-ref:** correct stale lane regression build ([3705c8e](https://github.com/special-place-ai-heaven/symforge/commit/3705c8e7c5be3bcd23246e16b018a5c78cbad5b0))
* **local-ref:** fail closed on stale ref lanes ([ec5999f](https://github.com/special-place-ai-heaven/symforge/commit/ec5999f296f45fa7c1da5786d5dee4f748b1d7c6))
* **local-ref:** fail closed on stale ref lanes ([51e2f47](https://github.com/special-place-ai-heaven/symforge/commit/51e2f474c319aed0283b1958621cae7c055d7aab))

## [8.16.0](https://github.com/special-place-ai-heaven/symforge/compare/v8.15.0...v8.16.0) (2026-07-24)


### Features

* checkpoint repository knowledge index implementation ([eaaf867](https://github.com/special-place-ai-heaven/symforge/commit/eaaf867c30c1c32f3fa5f5195955ef40cb764b69))
* **curation:** close Gate K durability and continuity audit ([ed104aa](https://github.com/special-place-ai-heaven/symforge/commit/ed104aa6d0c110fbbae7104499db438258e7db2d))
* **gate-l:** gated production reconcile caller + L-R08 source-isolation test ([f174ea9](https://github.com/special-place-ai-heaven/symforge/commit/f174ea9fe8b2f1e4472a8afc4be05578790a3fac))
* **gate-l:** worktree classifier + ref-topology reconcile driver (L-G01/L-G05/L-R03/L-R05) ([130f57b](https://github.com/special-place-ai-heaven/symforge/commit/130f57b92a04566a69eaef8d979fbd085105e74a))
* **gate-m:** M-001 health knowledge fields + M-002 assertions ([1f52606](https://github.com/special-place-ai-heaven/symforge/commit/1f5260666017147af2dd48019904a5dc2605c457))
* **gate-m:** M-001 review fixes + M-003/005/006/007 verification ([9ee4df0](https://github.com/special-place-ai-heaven/symforge/commit/9ee4df089626cda2c24c5ab2229dce50d4a4ba00))
* **local-ref:** add bounded in-process git2 tree/blob scout (Gate L L-G02) ([fd9bdeb](https://github.com/special-place-ai-heaven/symforge/commit/fd9bdeb260ca475c6625e0659b343d06b1b62cd1))
* **local-ref:** assemble queryable root-less ref-source LiveIndex (Gate L L-G05 foundation) ([15b1569](https://github.com/special-place-ai-heaven/symforge/commit/15b15697151b083e199cb56c5e6b8d6f9bff20a9))
* **local-ref:** object-ID-deduplicated ref blob byte store (Gate L L-G03) ([60ebddf](https://github.com/special-place-ai-heaven/symforge/commit/60ebddfc1f38318b256a0a441a7396297a2d3a7e))
* **local-ref:** publish ref source into multi-source set under lock (Gate L L-G07) ([86d9813](https://github.com/special-place-ai-heaven/symforge/commit/86d9813fa9c97613ed013bc281777366d11e8c66))
* **local-ref:** route ref blobs through shared secret/parser adapters (Gate L L-G04) ([70ea535](https://github.com/special-place-ai-heaven/symforge/commit/70ea535b4006a98d6d894b1885a911369f083ab5))
* **review:** compose review_knowledge across source scopes (Gate L L-G06 parity) ([ff2efa5](https://github.com/special-place-ai-heaven/symforge/commit/ff2efa581abceb92a9433caecf68c79818c9c138))
* **search:** compose search_knowledge across source scopes (Gate L L-G06) ([70f59e5](https://github.com/special-place-ai-heaven/symforge/commit/70f59e560fe7fdc53cf910bb9d475563f564b7de))


### Bug Fixes

* **aap:** close SF-AAP-001/002/003 tool-contract release blockers ([883d997](https://github.com/special-place-ai-heaven/symforge/commit/883d997862a80ff661b303fb2cadd616aa4de243))
* **build:** green embed --all-targets clippy — gate server-only tests + embed contract lints ([1eed53c](https://github.com/special-place-ai-heaven/symforge/commit/1eed53c87c582a11a32719c61ae9bc2bf7422f1b))
* **build:** resolve Linux-only lint gates the branch's unix paths tripped ([3dc8685](https://github.com/special-place-ai-heaven/symforge/commit/3dc86852d1179afbe17796a1de71896ca38eda16))
* **gate-l:** close adversarial-review findings — P0 lane preservation, ref coverage, parse-once, multi-source envelope ([85d70dc](https://github.com/special-place-ai-heaven/symforge/commit/85d70dc52acaa0b5eea667dae546c32919e84f72))
* **gate-l:** close adversarial-review findings — secret-path parity, reconcile resilience, fail-closed worktrees, P1 generations ([346097f](https://github.com/special-place-ai-heaven/symforge/commit/346097f3ef65094041b7a965455f3cca47834d14))
* **gate-l:** close cross-model validation findings — admission parity, worktree-instance HEAD, fail-closed hardening ([483aa84](https://github.com/special-place-ai-heaven/symforge/commit/483aa84b18b1a2baa3ce6845c9ab3e536f3f7b95))
* **gate-l:** cross-project search/review honor source_scope (L-R09/L-G06) + L-R11 tool-dispatch coverage ([4eb0b68](https://github.com/special-place-ai-heaven/symforge/commit/4eb0b68814822f475c3eb0db057de04cf3362f52))
* **gate-m:** close M-012 embed gate + resolve Cursor AAP review findings ([315c2b9](https://github.com/special-place-ai-heaven/symforge/commit/315c2b997fe07d21a73647df003dd9ad1c624268))
* **gate-m:** embed background_verify reports honest Degraded freshness (Kimi K3 review blocker) ([2dcfa41](https://github.com/special-place-ai-heaven/symforge/commit/2dcfa4150acf17e18f8b6a81272471e55e7d43a3))
* **lint:** drive clippy --all-targets to zero (Gate-M gate blocker) ([dc0e0f2](https://github.com/special-place-ai-heaven/symforge/commit/dc0e0f209bf7608656541d350fb52fd2207c09d1))

## [8.15.0](https://github.com/special-place-ai-heaven/symforge/compare/v8.14.1...v8.15.0) (2026-07-14)

Version 8.15.0 changes 74 files with 7,591 additions and 85 deletions. Most
of that volume is retained benchmark and independent-audit evidence; the
runtime change is deliberately small.

### Honest token economics and reproducible evidence

* The published [paired end-to-end feature benchmark](https://github.com/special-place-ai-heaven/symforge/blob/v8.15.0/research/token-cost/end-to-end-feature-benchmark-2026-07-13.md)
  records 24.8% fewer total tokens with SymForge enabled and indexed across two
  clean completed feature trials (641,496 fewer tokens per run on average).
  The report explicitly bounds that result: it is enabled-and-indexed versus
  disabled host evidence, not proof that every model, project, or explicit
  SymForge workflow will save 24.8%.
* The README now separates fixed surface cost from retrieval savings. The
  measured `tools/list` payload is 72,757 bytes for the full 36-tool surface
  and 4,581 bytes for compact-3; the documented ~7k-token full-surface overhead
  is a host/session cost, not a per-call surcharge. The 70–95% retrieval
  figures are identified as tested mean ranges, and trivial or prose-only work
  is called out as a case where MCP overhead can lose. Users can opt into
  compact-3 with `SYMFORGE_SURFACE=compact`
  ([0e6b5a8](https://github.com/special-place-ai-heaven/symforge/commit/0e6b5a8407b0266b9a00961074d5a74d5e5d4aa3)).
* A separate [20-run full-versus-compact shakedown](https://github.com/special-place-ai-heaven/symforge/blob/v8.15.0/research/token-cost/token-surface-shakedown-report-a019.md)
  is published as reconnaissance, not a marketing win. Every run failed at
  least one frozen oracle criterion, so the release makes no headline token or
  speed comparison from that series. The evidence did isolate 17 compact call
  failures, 12 immediate retries, and 232 native fallbacks, versus zero
  full-surface call failures and 65 native fallbacks; initial tool selection
  was relevant in all 20 runs.
* The harness, semantic baseline, per-run grading records, compact failure
  ledger, raw-trace custody receipts, and independent Opus audits are retained
  so the next confirmatory pilot can repair the oracles and test separable
  compact-surface changes instead of repeating an unauditable benchmark
  ([a292133](https://github.com/special-place-ai-heaven/symforge/commit/a292133102fc6b52d7f5b2f31b163834a021623a)).

### Accurate compact-surface trust metadata

* The compact `symforge` read/explore facade now advertises
  `readOnlyHint=true` and `openWorldHint=false`, allowing MCP hosts to recognize
  that it reads the indexed repository without mutating the workspace or
  reaching into an open external world
  ([0260760](https://github.com/special-place-ai-heaven/symforge/commit/0260760ac19e10f2f158411bf94201aaeed601e5)).
* `symforge_edit` and `status` deliberately remain non-read-only. A regression
  test pins all three annotations so a future surface refactor cannot make the
  edit or calibration-reset paths look safe to invoke as reads.
* This is additive MCP metadata only: tool names, schemas, dispatch behavior,
  and the full-36/compact-3 surface split are unchanged.

### Bounded lifecycle for auto-spawned daemons

* Detached daemons started automatically by SymForge now request graceful
  shutdown after 600 seconds without an authenticated request. Successful
  authorization refreshes the activity timestamp; unauthenticated probes
  cannot keep a zombie daemon alive
  ([ebe0133](https://github.com/special-place-ai-heaven/symforge/commit/ebe013333e6f4393846c3b0c85dd9d092b9da9fd)).
* Idle shutdown follows the same path as SIGINT/SIGTERM: the reaper stops, the
  server receives graceful shutdown, and runtime files are removed only when
  their recorded port, process, and token still belong to that daemon.
* An explicitly managed `symforge daemon` remains persistent when the setting
  is absent. `SYMFORGE_DAEMON_IDLE_SHUTDOWN_SECS` overrides either mode;
  nonzero values clamp to at least 60 seconds and `0` disables idle shutdown.
* The behavioral test uses paused Tokio time and the real authenticated HTTP
  route to prove that fresh authenticated activity defers shutdown and a stale
  activity timestamp triggers it.

### Dependencies and repository maintenance

* Updated tree-sitter from 0.26.10 to 0.26.11
  ([4d8a8b4](https://github.com/special-place-ai-heaven/symforge/commit/4d8a8b41f22c2d14d282ac05b581c4efaa40fcc8)).
* Updated `rmcp`/`rmcp-macros` from 2.1.0 to 2.2.0, `ignore` from 0.4.27
  to 0.4.28, and `regex` from 1.12.4 to 1.13.0
  ([1380bae](https://github.com/special-place-ai-heaven/symforge/commit/1380bae17dd07bf091c9421df7318f3f423ba933)).
* Updated the Windows bindings from 0.58.0 to 0.62.2
  ([1d547e7](https://github.com/special-place-ai-heaven/symforge/commit/1d547e7681fcb76116704fcfc192a59e2ebabd94)).
* Enabled Tokio's `test-util` feature for deterministic daemon lifecycle
  testing
  ([ebe0133](https://github.com/special-place-ai-heaven/symforge/commit/ebe013333e6f4393846c3b0c85dd9d092b9da9fd)).
* Ignored the session-local `grok-symforge-analysis-report.md` output
  ([a10ff10](https://github.com/special-place-ai-heaven/symforge/commit/a10ff102546241f1ffd49852ba4d3088c0bb8029)).

### Compatibility and operator notes

* No MCP tool, resource, or prompt was added, removed, or renamed in this
  release. The default remains the full 36-tool surface; compact-3 remains an
  explicit opt-in.
* Auto-spawned clients returning after a 10-minute idle gap may pay one warm
  snapshot reload. Operators who intentionally keep an auto-spawned daemon
  resident can set `SYMFORGE_DAEMON_IDLE_SHUTDOWN_SECS=0`.
* Foreground service managers do not inherit the 600-second default unless the
  operator sets it. Existing explicit daemon service units therefore remain
  persistent.

### Verification

* Independent reviews approved the compact annotation, the daemon lifecycle
  policy and behavioral test, the 20-run shakedown closure, and the call-level
  compact failure diagnostic. The benchmark series remains explicitly
  descriptive where its frozen oracles prevent a valid causal comparison.
* The [v8.15.0 release workflow](https://github.com/special-place-ai-heaven/symforge/actions/runs/29344597888)
  passed version synchronization, Cargo check, the Rust test suite, release
  build, engine-only embed build and tests, npm tests, and both tool-correctness
  fixtures.
* Linux x64, Windows x64, macOS x64, and macOS arm64 native builds passed, as
  did release-asset upload, npm publication, and crates.io publication.

### Published artifacts

* npm: `symforge`, `symforge-linux-x64`, `symforge-windows-x64`,
  `symforge-macos-x64`, and `symforge-macos-arm64`.
* crates.io: `symforge`.
* GitHub: the universal npm tarball plus native binaries and package tarballs
  for Linux x64, Windows x64, macOS x64, and macOS arm64.

## [8.14.1](https://github.com/special-place-ai-heaven/symforge/compare/v8.14.0...v8.14.1) (2026-07-12)


### Bug Fixes

* **batch_rename:** fail closed on ambiguous names (US1, P0 safety) ([3776c15](https://github.com/special-place-ai-heaven/symforge/commit/3776c15af06666f42459a7065c91e513049c68f2))
* **detect_impact:** body-delta seed + ambiguity-scoped edges + identity nodes (US2, P0) ([1c26aaa](https://github.com/special-place-ai-heaven/symforge/commit/1c26aaaaa9b76f3fef3c35e92ae916552699620d))
* **health:** count only genuine reconcile repairs, not generation-mismatch no-ops (US5a, P2) ([b2925e6](https://github.com/special-place-ai-heaven/symforge/commit/b2925e6ab900b14e0ca410bad9378ebd6f44dabd))
* **resolution:** recover Target::method recall via qualifier-owner match (US1b/US2b) ([4ead522](https://github.com/special-place-ai-heaven/symforge/commit/4ead5221cecbb623a41d35568fcb57682e79cec0))
* **selectors,python:** allow matching-local selector; resolve Python relative imports (US3, P1) ([62a4c18](https://github.com/special-place-ai-heaven/symforge/commit/62a4c1882facbcf5bb84d1183e427143b34a24e8))
* **status:** daemon reset_calibration actually clears the proxy-owned store (US5c, P2) ([01d6a20](https://github.com/special-place-ai-heaven/symforge/commit/01d6a20a994c9fc2c5755c2394d317f84966b7f2))
* **symforge_edit:** idempotent replay short-circuits stale if_match (US4, P2) ([e40bf36](https://github.com/special-place-ai-heaven/symforge/commit/e40bf369055849f1bcd6c336ed0f42610b6f73f4))
* **validate_file_syntax:** accept BOM JSON; drop inert estimate flag (US6, P3) ([3bc6eae](https://github.com/special-place-ai-heaven/symforge/commit/3bc6eae678f5581f9de3f7a5f345e77b25ee1ad8))
* **watcher:** re-sync generation fence so cold-start indexing self-heals (US5b, P1) ([565f341](https://github.com/special-place-ai-heaven/symforge/commit/565f341ae9d01184b1ae58b8029d01f2d25c67b8))

## [8.14.0](https://github.com/special-place-ai-heaven/symforge/compare/v8.13.9...v8.14.0) (2026-07-11)


### Features

* expose explicit project selector on routed tool schemas ([3d5a209](https://github.com/special-place-ai-heaven/symforge/commit/3d5a20950769a1a4ea13899ef9e8d68c592513cc))
* expose project-scoped trust evidence ([ed143c4](https://github.com/special-place-ai-heaven/symforge/commit/ed143c41c99f24b29091a5a47c8664f041b8ac1f))
* expose session project inventory in status and health ([7be810e](https://github.com/special-place-ai-heaven/symforge/commit/7be810ead1af0f6a98889d2f16ba6b8729192e4b))
* fan out search_files and route facade project selector ([f40352d](https://github.com/special-place-ai-heaven/symforge/commit/f40352deab9d792a7e7a0a308341fabeac35926d))
* make daemon project opens non-destructive ([ea342f8](https://github.com/special-place-ai-heaven/symforge/commit/ea342f8cd6b509c60119eaa8e019b333e970543a))
* make structural edits project-explicit ([489c285](https://github.com/special-place-ai-heaven/symforge/commit/489c285c2133acea4f672d53a765e9503074c77d))
* route repository tools by explicit project (daemon core) ([d651ba5](https://github.com/special-place-ai-heaven/symforge/commit/d651ba54889fb96eadaf34de961505f17da31bdb))


### Bug Fixes

* downgrade stamped full completeness after budget truncation ([6f6eac6](https://github.com/special-place-ai-heaven/symforge/commit/6f6eac6d139400406111500259191fc86b4b881d))
* emit symforge_retrieve footer when big responses truncate ([f5cad59](https://github.com/special-place-ai-heaven/symforge/commit/f5cad59f9f6d106300e0bf131f8e2373b508909b))
* enforce one daemon and reap stale sessions ([d0623f5](https://github.com/special-place-ai-heaven/symforge/commit/d0623f5267432fd441a76626b60a2800f5531b0a))
* expose process_util without the server feature gate ([4f5160e](https://github.com/special-place-ai-heaven/symforge/commit/4f5160e38df6c867f801a6848639aa6308fd30b6))
* finish source-focused browse hardening ([a646f23](https://github.com/special-place-ai-heaven/symforge/commit/a646f2310c43e2fff83daeb3785221bf97009f90))
* get_repo_map full detail guards against out-of-root paths ([1f67ff5](https://github.com/special-place-ai-heaven/symforge/commit/1f67ff54580fadd2289eeb83ffaad5aa87dc339c))
* keep watcher admission aligned with bulk indexing ([f4e972c](https://github.com/special-place-ai-heaven/symforge/commit/f4e972c08aea3ad6d0dc1377f79e3cc7f9f16a54))
* never spawn a visible console window ([8899957](https://github.com/special-place-ai-heaven/symforge/commit/889995711821a47da64661900e44bcb8da196263))
* reap stale daemon sessions through the normal close path ([c0e6307](https://github.com/special-place-ai-heaven/symforge/commit/c0e6307efb088a518da3b9eba9560548da8913cb))
* recover daemon sessions without descriptor races ([bc96594](https://github.com/special-place-ai-heaven/symforge/commit/bc96594385a0b2fe850f3a8d65a1d320cf071911))
* resolve recovered-review disclosure and integrity blockers ([ce554b1](https://github.com/special-place-ai-heaven/symforge/commit/ce554b1a3847ed2b9089abb574318322d3d886d6))
* search_symbols browse mode ranks by importance ([4c41272](https://github.com/special-place-ai-heaven/symforge/commit/4c412720334e71f69b55cdb405f7c9d43a16ab75))
* serialize snapshots per project path ([3e756ee](https://github.com/special-place-ai-heaven/symforge/commit/3e756ee02f9050af02e0ace8954b488cf12cc88c))
* stop binary sniff misreading multibyte boundary cuts ([7656699](https://github.com/special-place-ai-heaven/symforge/commit/76566992684826bfac59f4e34a11aaaef2ddc2b7))
* stop daemon auto-spawn fork bomb and shutdown cleanup race ([671b281](https://github.com/special-place-ai-heaven/symforge/commit/671b281c05a20fc27f8feceed32d11eec74194aa))
* what_changed and detect_impact default to source-focused ([dd132d6](https://github.com/special-place-ai-heaven/symforge/commit/dd132d62c69dab5b6fec7dc1a73e551063358ae8))

## [8.13.9](https://github.com/special-place-ai-heaven/symforge/compare/v8.13.8...v8.13.9) (2026-07-09)


### Bug Fixes

* edit_plan resolves Type::method selectors ([c4e7fac](https://github.com/special-place-ai-heaven/symforge/commit/c4e7fac0a15183a679285fd8904d8e1d764617ab))
* explore ranking surfaces concept-central symbols ([f45bd1f](https://github.com/special-place-ai-heaven/symforge/commit/f45bd1fc96f4a4db29a4d7692bf0456519f1354b))

## [8.13.8](https://github.com/special-place-ai-heaven/symforge/compare/v8.13.7...v8.13.8) (2026-07-07)


### Bug Fixes

* **impact:** pair pre-update content with symbol snapshots ([82f1d64](https://github.com/special-place-ai-heaven/symforge/commit/82f1d643f59f1d29cfea0ad62a745888845cc921))

## [8.13.7](https://github.com/special-place-ai-heaven/symforge/compare/v8.13.6...v8.13.7) (2026-07-07)


### Bug Fixes

* **impact:** compare symbol body bytes and resolve qualified edit_plan selectors ([730a611](https://github.com/special-place-ai-heaven/symforge/commit/730a611915ea62de0537581ca57a15bf7bc8a2cb))

## [8.13.6](https://github.com/special-place-ai-heaven/symforge/compare/v8.13.5...v8.13.6) (2026-07-07)


### Bug Fixes

* **edit:** honor worktree reroute when a passthrough hook registers later ([8111780](https://github.com/special-place-ai-heaven/symforge/commit/81117802dc8cd59bd48b36dc724cb17645316fc7))

## [8.13.5](https://github.com/special-place-ai-heaven/symforge/compare/v8.13.4...v8.13.5) (2026-07-07)


### Bug Fixes

* address 2026-07-07 beta dogfood findings (F5/F6/B2/B4/B5/F8) ([cccd0c8](https://github.com/special-place-ai-heaven/symforge/commit/cccd0c8fbdf959e446357e6ec5c132607dfe9f73))

## [8.13.4](https://github.com/special-place-ai-heaven/symforge/compare/v8.13.3...v8.13.4) (2026-07-07)


### Bug Fixes

* **init:** write the Claude Desktop wrapper into the config dir, not the npm bin dir ([446fce9](https://github.com/special-place-ai-heaven/symforge/commit/446fce91a73bbac19d83ff520bb3124fa39b131e))
* **test:** make desktop-wrapper registration assertion platform-aware ([55bfce0](https://github.com/special-place-ai-heaven/symforge/commit/55bfce0e4f75d0c2892ea03371f19b9277dda67c))

## [8.13.3](https://github.com/special-place-ai-heaven/symforge/compare/v8.13.2...v8.13.3) (2026-07-07)


### Bug Fixes

* **update:** kill every same-path holder natively before the npm swap ([978818d](https://github.com/special-place-ai-heaven/symforge/commit/978818d958ce40e6c1f27da11189841e40f6905e))

## [8.13.2](https://github.com/special-place-ai-heaven/symforge/compare/v8.13.1...v8.13.2) (2026-07-07)


### Bug Fixes

* **init:** replace CLAUDE.md guidance injection with compact task-to-tool map ([8700e99](https://github.com/special-place-ai-heaven/symforge/commit/8700e997a806eef492904a874d35a3cd586a50d0))

## [8.13.1](https://github.com/special-place-ai-heaven/symforge/compare/v8.13.0...v8.13.1) (2026-07-07)


### Bug Fixes

* **tools:** address 2026-07-07 tool-smoke and beta dogfood findings ([673af78](https://github.com/special-place-ai-heaven/symforge/commit/673af78c56558ee4971945553e45a51bee49ff43))

## [8.13.0](https://github.com/special-place-ai-heaven/symforge/compare/v8.12.2...v8.13.0) (2026-07-06)


### Features

* **parsing:** macro-generated symbol indexing (changelog reconciliation) ([04e6441](https://github.com/special-place-ai-heaven/symforge/commit/04e644104c5e8a37a9d9d19644bf146f07820ad7))

## [8.12.2](https://github.com/special-place-ai-heaven/symforge/compare/v8.12.1...v8.12.2) (2026-07-06)


### Bug Fixes

* **sidecar,daemon:** caller-root guard for hooks, raw-input system-path refusal ([66946d1](https://github.com/special-place-ai-heaven/symforge/commit/66946d10aae7e5a5c160faa1532cee57f095a9a2))

## [8.12.1](https://github.com/special-place-ai-heaven/symforge/compare/v8.12.0...v8.12.1) (2026-07-06)


### Bug Fixes

* **hooks,edit:** cut hook prompt-context noise, add edit_within_symbol occurrence/near_line ([f0cd14c](https://github.com/special-place-ai-heaven/symforge/commit/f0cd14cf369709ceec27dd3fd2ae38d1cdaf2acb))

## [8.12.0](https://github.com/special-place-ai-heaven/symforge/compare/v8.11.1...v8.12.0) (2026-07-06)


### Features

* **init:** flip Codex/Gemini/Kilo registration to the full surface ([3e3450d](https://github.com/special-place-ai-heaven/symforge/commit/3e3450d7f4690d2ae6b3d9c969fa617775a625c5))


### Bug Fixes

* **admission:** impact-path admission coherence and 4MB code-language threshold ([774f736](https://github.com/special-place-ai-heaven/symforge/commit/774f73600933ccbbf29cf71c137c2cd0f6866360))
* **trust:** Tier-2 exclusion disclosure, bare-name path echo, zero-hit hint; tips overhaul ([d612a93](https://github.com/special-place-ai-heaven/symforge/commit/d612a9301f0399d1a67142d1aa989ea5499737b9))

## [8.11.1](https://github.com/special-place-ai-heaven/symforge/compare/v8.11.0...v8.11.1) (2026-07-06)


### Bug Fixes

* **init:** pin Cursor MCP to full surface (spike-gate B) ([20a8bd6](https://github.com/special-place-ai-heaven/symforge/commit/20a8bd666c05db78582d896eda6e79a7021e7c0f))

## [8.11.0](https://github.com/special-place-ai-heaven/symforge/compare/v8.10.7...v8.11.0) (2026-07-06)


### Features

* **parsing:** swap Perl grammar to ts-parser-perl + harden xref query compilation ([#341](https://github.com/special-place-ai-heaven/symforge/issues/341)) ([9572b31](https://github.com/special-place-ai-heaven/symforge/commit/9572b3133ff22285851940adea109cb12842d324))
* **perl:** probe-driven xref recall — SUPER, coderef, parent/base ([8590d08](https://github.com/special-place-ai-heaven/symforge/commit/8590d0858da6dd28ac29465e058738807ce71f52))
* **perl:** S0-S2 corpus, qualified xref recall, investigation doc ([64a8afc](https://github.com/special-place-ai-heaven/symforge/commit/64a8afce3b76e3303b5f0ebd373d8fc0bab068e5))
* **surface:** flip default tools/list to full per spike-gate verdict ([64bf457](https://github.com/special-place-ai-heaven/symforge/commit/64bf457aadf0550e2d817b45be91f07a85b24bc9))


### Bug Fixes

* **startup:** fall back to global home when launch cwd is unsafe ([e558956](https://github.com/special-place-ai-heaven/symforge/commit/e558956ec4897fa0a7aac9dcf009c23af255316e))

## [8.10.7](https://github.com/special-place-ai-heaven/symforge/compare/v8.10.6...v8.10.7) (2026-07-05)


### Bug Fixes

* **search_files,golden-replay:** manifest hints and grounded economics class ([bf054ae](https://github.com/special-place-ai-heaven/symforge/commit/bf054ae9f47d728ec1f8369719304b58dd4ed9a0))
* **stel,golden-replay:** pass replay with cloned phase0 corpora ([e450717](https://github.com/special-place-ai-heaven/symforge/commit/e450717eaa553c6cd8106d4f4f853f027eb66efe))

## [8.10.6](https://github.com/special-place-ai-heaven/symforge/compare/v8.10.5...v8.10.6) (2026-07-05)


### Bug Fixes

* **daemon,status:** stop false cross-project refusal and false 'tuned' calibration ([971bbf7](https://github.com/special-place-ai-heaven/symforge/commit/971bbf79bfd1f1f1ba0891d8afb0fbb8119162f3))
* **update:** revalidate holder path before force-killing during self-update ([5fc966f](https://github.com/special-place-ai-heaven/symforge/commit/5fc966fdbcb9a5666843b8f83d65cd7271bc5880))

## [8.10.5](https://github.com/special-place-ai-heaven/symforge/compare/v8.10.4...v8.10.5) (2026-07-05)


### Bug Fixes

* **xref:** recover plain call sites inside macro bodies (batch_rename dropped match) ([751b756](https://github.com/special-place-ai-heaven/symforge/commit/751b7568ccaafb4188b92071fa5c8a79963218ec))

## [8.10.4](https://github.com/special-place-ai-heaven/symforge/compare/v8.10.3...v8.10.4) (2026-07-03)


### Bug Fixes

* **init:** stop wiping user MCP config on re-registration, write explicit coherent surface (G-036) ([ae62ebc](https://github.com/special-place-ai-heaven/symforge/commit/ae62ebc6e2f2740e528fab102d6d3dfa074a6e87))

## [8.10.3](https://github.com/special-place-ai-heaven/symforge/compare/v8.10.2...v8.10.3) (2026-07-03)


### Bug Fixes

* close the connection-surface env-skew class (D23) and setup-wizard server death ([1809256](https://github.com/special-place-ai-heaven/symforge/commit/18092567259d98a28a1b895663bfd9024cc588ff))

## [8.10.2](https://github.com/special-place-ai-heaven/symforge/compare/v8.10.1...v8.10.2) (2026-07-03)


### Bug Fixes

* status surface honesty, foreground-serving admin (D21), surface-aware prompts ([2b9efff](https://github.com/special-place-ai-heaven/symforge/commit/2b9efffe566a4167d42b0e0699d59c179b9bce8a))

## [8.10.1](https://github.com/special-place-ai-heaven/symforge/compare/v8.10.0...v8.10.1) (2026-07-02)


### Bug Fixes

* detect_impact caps, get_symbol name lookup, status on full surface ([13a1c8c](https://github.com/special-place-ai-heaven/symforge/commit/13a1c8c45c86843b4b7de38ad9dabec49df2b43f))

## [8.10.0](https://github.com/special-place-ai-heaven/symforge/compare/v8.9.7...v8.10.0) (2026-07-01)


### Features

* **015:** S1a — detect_impact + team zstd artifact (CBM capability ports) ([516b6ce](https://github.com/special-place-ai-heaven/symforge/commit/516b6ce7cac3c9093f40d5a43a98d66c23e09f14))
* **015:** S1a — detect_impact + team zstd artifact (US1-US2) ([7902459](https://github.com/special-place-ai-heaven/symforge/commit/7902459eb4244bf664c315b4ccbaa36e55fcbad8))

## [8.9.7](https://github.com/special-place-ai-heaven/symforge/compare/v8.9.6...v8.9.7) (2026-06-29)


### Bug Fixes

* **stel:** remove the multi-hop fake; route honestly via single-step/find-fusion ([df33b58](https://github.com/special-place-ai-heaven/symforge/commit/df33b58344275fa1a2aa2e0a553915067f9d3a65))

## [8.9.6](https://github.com/special-place-ai-heaven/symforge/compare/v8.9.5...v8.9.6) (2026-06-25)


### Bug Fixes

* **012f/r3:** mirror kind filter so unrecognized kind still caveats ([b9658bb](https://github.com/special-place-ai-heaven/symforge/commit/b9658bb43ee9d02541eb753850db0c370b456ce4))
* **012f/r3:** recall-confidence caveat on find_references usage traces ([dae2add](https://github.com/special-place-ai-heaven/symforge/commit/dae2addcc0ae40d03ce654aa2c5ee3d4504705ad))

## [8.9.5](https://github.com/special-place-ai-heaven/symforge/compare/v8.9.4...v8.9.5) (2026-06-25)


### Bug Fixes

* **012f:** GC last-holder orphans on session close ([b140405](https://github.com/special-place-ai-heaven/symforge/commit/b1404057b6cfb962d47ff735d72b904140db3b5a))
* **012f:** orphan GC for the bases intern table (SC-002-safe) ([3816fe3](https://github.com/special-place-ai-heaven/symforge/commit/3816fe3270b2ce42c4102172a94e4bd09d3c42b4))

## [8.9.4](https://github.com/special-place-ai-heaven/symforge/compare/v8.9.3...v8.9.4) (2026-06-24)


### Bug Fixes

* **012f/d20:** path_prefix scoping for search_files ([c2fd24e](https://github.com/special-place-ai-heaven/symforge/commit/c2fd24e2a4f9a5d440d1ee8bd350b91a5c0b0649))
* **012f/d20:** thread search_files path_prefix into capture (pre-count scope) ([dc0e814](https://github.com/special-place-ai-heaven/symforge/commit/dc0e814b7bf1d4af827b5791683f0957ab79af18))

## [8.9.3](https://github.com/special-place-ai-heaven/symforge/compare/v8.9.2...v8.9.3) (2026-06-24)


### Bug Fixes

* **012f/d18:** loud not-found for missing symbols in get_symbol ([17b750d](https://github.com/special-place-ai-heaven/symforge/commit/17b750d7a37ac65991c0a0439e3ce72dd351bbd2))

## [8.9.2](https://github.com/special-place-ai-heaven/symforge/compare/v8.9.1...v8.9.2) (2026-06-24)


### Bug Fixes

* **012f/d13:** address review -- C++ qualified-call recall + Implements precision + dedup guard ([f32c9d9](https://github.com/special-place-ai-heaven/symforge/commit/f32c9d91e480e83f7cf7c5616a79a8feaeda5fcc))
* **012f/d13:** head-match the immediate qualifier (path-qualified recall) ([984d452](https://github.com/special-place-ai-heaven/symforge/commit/984d452656468675b6223697919ac8ff68db18a9))
* **012f/d13:** xref recall -- match qualified-call type heads in find_references ([b4f6239](https://github.com/special-place-ai-heaven/symforge/commit/b4f62395cbbb0be79c52ab1fa9be61403b35c009))

## [8.9.1](https://github.com/special-place-ai-heaven/symforge/compare/v8.9.0...v8.9.1) (2026-06-24)


### Bug Fixes

* **012f:** remove redundant D15 overlay read; mark writer as dormant seam ([5070f14](https://github.com/special-place-ai-heaven/symforge/commit/5070f14df182b810f4182f84975deb8586b44f42))

## [8.9.0](https://github.com/special-place-ai-heaven/symforge/compare/v8.8.4...v8.9.0) (2026-06-24)


### Features

* **012f/d15:** single-project overlay-WRITER (read-your-writes for get_symbol) ([22e66ca](https://github.com/special-place-ai-heaven/symforge/commit/22e66ca6ca0377b977f63a2e8b0ec3353879b862))

## [8.8.4](https://github.com/special-place-ai-heaven/symforge/compare/v8.8.3...v8.8.4) (2026-06-24)


### Bug Fixes

* **daemon:** cross-project reads stay fresh after watcher reindex (B2/D12) ([745313d](https://github.com/special-place-ai-heaven/symforge/commit/745313d2963cb3215633fec6daa2a572805cea9f))

## [8.8.3](https://github.com/special-place-ai-heaven/symforge/compare/v8.8.2...v8.8.3) (2026-06-24)


### Bug Fixes

* **stel:** fail closed on broken durable calibration status ([8dc5b9a](https://github.com/special-place-ai-heaven/symforge/commit/8dc5b9a2da94ee4c47f768c1de6387415e760eee))

## [8.8.2](https://github.com/special-place-ai-heaven/symforge/compare/v8.8.1...v8.8.2) (2026-06-23)


### Bug Fixes

* **stel:** name /mcp transport in cross-project refusal + lock it (C-stopgap, D16) ([0adcb85](https://github.com/special-place-ai-heaven/symforge/commit/0adcb85dc75c8156a3d7d80b1f9f096ba236911e))

## [8.8.1](https://github.com/special-place-ai-heaven/symforge/compare/v8.8.0...v8.8.1) (2026-06-23)


### Bug Fixes

* **stel:** report full calibration accumulation threshold ([fdeae50](https://github.com/special-place-ai-heaven/symforge/commit/fdeae508fda51dd4493d41dbfe405e9fd608d05f))

## [8.8.0](https://github.com/special-place-ai-heaven/symforge/compare/v8.7.0...v8.8.0) (2026-06-23)


### Features

* **stel:** forward caller `path` into scoped search routes (A1b) ([cb67abc](https://github.com/special-place-ai-heaven/symforge/commit/cb67abcd37de425aed62ddb1afaf8c862e5e739f))

## [8.7.0](https://github.com/special-place-ai-heaven/symforge/compare/v8.6.0...v8.7.0) (2026-06-23)


### Features

* **stel:** 013 predictor calibration (complete) — US2 auto-tune + systemic fixes ([e9e7760](https://github.com/special-place-ai-heaven/symforge/commit/e9e776000503c2f8e271209fbaa929843e349931))


### Bug Fixes

* **paths:** single symforge_db_path helper; fix live api-keys doubled path (D1-ROOT/D7) ([2cacda1](https://github.com/special-place-ai-heaven/symforge/commit/2cacda13a91dc79399d2e63454214beb6122edef))
* route daemon-proxy symforge edit applies ([396c38a](https://github.com/special-place-ai-heaven/symforge/commit/396c38a3f7502686d4c0792ef3bdca2632173a62))
* **stel:** calibrate predictor output vs real residual (D8-ROOT) + D9-D13 ([6eeaf96](https://github.com/special-place-ai-heaven/symforge/commit/6eeaf96946a11ff5a0c872df931694151409f4ba))
* **stel:** overlay all proxy-owned status lines on daemon-backed stdio (D2-ROOT) ([def21a3](https://github.com/special-place-ai-heaven/symforge/commit/def21a30e65be1ffc9f8fc0075ac91cc399503de))
* **stel:** record raw prediction so re-tunes stay consistent (D15) + D14 hardening ([8963193](https://github.com/special-place-ai-heaven/symforge/commit/89631934783381c68ddef44a795be41af5817ead))

## [8.6.0](https://github.com/special-place-ai-heaven/symforge/compare/v8.5.0...v8.6.0) (2026-06-22)


### Features

* **stel:** durable ledger on daemon-backed stdio via proxy attach (013 US1) ([473b9be](https://github.com/special-place-ai-heaven/symforge/commit/473b9be3278a1916f2374704d7955874bf4133a7))
* **stel:** durable ledger on local stdio + embed reach (013 US1) ([1b2b780](https://github.com/special-place-ai-heaven/symforge/commit/1b2b780a0ec374c8fd18355fad836ed2f54ef1d4))
* **stel:** durable-ledger foundation for 013 (v2 schema, retention, tuned-store) ([6dca715](https://github.com/special-place-ai-heaven/symforge/commit/6dca71576bc854d45b6a386cb415ba4b07bb0244))


### Bug Fixes

* **stel:** 013 US1 review fixes — db path convention + daemon status overlay ([44cbea3](https://github.com/special-place-ai-heaven/symforge/commit/44cbea3477370b7c838aac35d4b740f0b9d620c4))

## [8.5.0](https://github.com/special-place-ai-heaven/symforge/compare/v8.4.1...v8.5.0) (2026-06-22)


### Features

* **stel:** default trust envelope to the compact one-liner ([c4d8d9c](https://github.com/special-place-ai-heaven/symforge/commit/c4d8d9cbd733289d72a478f097c13ed4e255506e))

## [8.4.1](https://github.com/special-place-ai-heaven/symforge/compare/v8.4.0...v8.4.1) (2026-06-20)


### Bug Fixes

* **stel:** honor symbol on read/impact/orient facade routes ([83af113](https://github.com/special-place-ai-heaven/symforge/commit/83af1132f0948ccc2bbd0e73ec056b7240894fd0))
* **stel:** symbol-aware read/impact/orient routing ([4f66fc9](https://github.com/special-place-ai-heaven/symforge/commit/4f66fc9351dc9588c9bae512e6711fe8436b6b91))

## [8.4.0](https://github.com/special-place-ai-heaven/symforge/compare/v8.3.0...v8.4.0) (2026-06-19)


### Features

* **init:** register Cursor as a symforge init target (P0 plan 001) ([d6952b3](https://github.com/special-place-ai-heaven/symforge/commit/d6952b38e6b3a8906c62640bbfd5fbe68816cc7b))
* **mcp:** resolve workspace from MCP client roots, not launch cwd (plan 002) ([7ded0d1](https://github.com/special-place-ai-heaven/symforge/commit/7ded0d1a219e26d69bab83932403eb57e1f430e1))
* **stel:** compact trust + usability campaign ([ff627ce](https://github.com/special-place-ai-heaven/symforge/commit/ff627cec064ac7396401889eaa95022d874bacee))
* **stel:** compact-edit completeness — insert + within-symbol on the facade (plan 005) ([5d7f8b0](https://github.com/special-place-ai-heaven/symforge/commit/5d7f8b0679b3c1970a1221c37756ca939d8b21d1))
* **stel:** opt-in SYMFORGE_STEL_COMPACT one-line envelope (plan 009a) ([0a2094a](https://github.com/special-place-ai-heaven/symforge/commit/0a2094a6b49457b8dff423d63de96becd2a6beaa))


### Bug Fixes

* **edit:** dedent body before re-indent + document the body contract (plan 006) ([39f041b](https://github.com/special-place-ai-heaven/symforge/commit/39f041b39db2ab4005574408a1d95cd45b9f8278))
* **serve,admin:** bind operator ports in 8000-8999/5000-5999, never ephemeral (plan 008a) ([cc84cff](https://github.com/special-place-ai-heaven/symforge/commit/cc84cff9778dc3f70ef30216e2446b3732f4e067))
* **stel:** disclose hidden-path exclusion in search completeness (plan 004) ([533089f](https://github.com/special-place-ai-heaven/symforge/commit/533089ffca59ff5631a0093a319fbbecd0a65f92))
* **stel:** filter stopwords from fuzzy-find OR terms (plan 007) ([5e23c3f](https://github.com/special-place-ai-heaven/symforge/commit/5e23c3ff5979b3fb7ec7dc2c9f2d1706b2e6a637))
* **stel:** ground edit economics in real body bytes (plan 009b) ([4008de8](https://github.com/special-place-ai-heaven/symforge/commit/4008de8811793175431852a6a81edfac09036beb))
* **stel:** honest, actionable empty-index + no-repo-root recovery hints (plan 003) ([1d03592](https://github.com/special-place-ai-heaven/symforge/commit/1d03592145591d652725ab4b872e2a9a21c50e2a))
* **stel:** symbol= routing, prose-symbol guard, find_references precision disclosure (plan 007b) ([08bef57](https://github.com/special-place-ai-heaven/symforge/commit/08bef571558ec07ef70214ae2fc543a57bd0984b))

## [8.3.0](https://github.com/special-place-ai-heaven/symforge/compare/v8.2.0...v8.3.0) (2026-06-18)


### Features

* **011:** search compaction and CCR on bulk discovery tools (US2/US3) ([762697f](https://github.com/special-place-ai-heaven/symforge/commit/762697fa346ff3fe31a26f55daa5413432a5682d))
* **011:** session cache-hit records and shared formatters (US1) ([5e26d44](https://github.com/special-place-ai-heaven/symforge/commit/5e26d44cc0476b1affc0f50eaa6e02a72ba5bf22))
* **011:** session compression economics counters (US5) ([be996f8](https://github.com/special-place-ai-heaven/symforge/commit/be996f8ddbb4fb1b0bca4daa3e51f081cf84bec5))
* **011:** wire read cache-hit, CCR store, and symforge_retrieve (US1/US2) ([d61b09e](https://github.com/special-place-ai-heaven/symforge/commit/d61b09eb5b7e7d2cea5d972d5668c5de52344018))


### Bug Fixes

* **011:** align allow lists and STEL cache-hit tests with symforge_retrieve ([a74fe35](https://github.com/special-place-ai-heaven/symforge/commit/a74fe35e23a2b752044664f3c3a32a282bdb937c))

## [8.2.0](https://github.com/special-place-ai-heaven/symforge/compare/v8.1.0...v8.2.0) (2026-06-18)


### Features

* **cli,protocol:** 009 US3 in-harness admin command + symforge-admin affordance ([1e24584](https://github.com/special-place-ai-heaven/symforge/commit/1e24584d2847603c7313678a000836f56ba4d637))
* **cli,server:** 009 scaffold + US1 collision-free serve port ([77e8035](https://github.com/special-place-ai-heaven/symforge/commit/77e80353c7a4e317feb20962b90be5092899adbb))
* **cli:** 009 Phase 3 foundational seams (profile + sinks + serve-start) ([718ad6e](https://github.com/special-place-ai-heaven/symforge/commit/718ad6ee7bbd9cccbd6f3d91578d0a524dee1935))
* **cli:** 009 US2 guided setup wizard (run_wizard + WizardOutcome) ([1dabf7e](https://github.com/special-place-ai-heaven/symforge/commit/1dabf7e0394a6134e6fad4f5795e1931b40d4c86))


### Bug Fixes

* **cli:** generous serve-start deadline (009) — fix CI flake + prod give-up ([46666b6](https://github.com/special-place-ai-heaven/symforge/commit/46666b68bad05a821302a99eaae010c32f84a65a))

## [8.1.0](https://github.com/special-place-ai-heaven/symforge/compare/v8.0.0...v8.1.0) (2026-06-18)


### Features

* **stel:** ground token economics in real bytes; remove dead expected_equiv (010 Phase E/US5) ([2018d60](https://github.com/special-place-ai-heaven/symforge/commit/2018d60f528dfdc360bf7c9ae46ebee26bc536cc))


### Bug Fixes

* recoverable cold start - surface-aware recovery + populated index (010 Phase D/US4) ([cd74602](https://github.com/special-place-ai-heaven/symforge/commit/cd74602c45fbbf3e1661dc4fdec6d0f8d345b3d7))
* **stel:** honest labels on status + economics surfaces (010 Phase A/US1) ([3d2ac1b](https://github.com/special-place-ai-heaven/symforge/commit/3d2ac1b4c35211386eb7761d6ca17fa117619515))
* **stel:** if_match guarded apply enforced at the write, serialized per-path (010 Phase C/US3) ([d936bc4](https://github.com/special-place-ai-heaven/symforge/commit/d936bc497428c8348d7e0aea0ef3823030752e24))
* **stel:** status reports the served daemon index, not empty front-end (010 Phase B/US2) ([9d764f1](https://github.com/special-place-ai-heaven/symforge/commit/9d764f163082f2803cc05766e9ba8e53cfc5bdee))

## [8.0.0](https://github.com/special-place-ai-heaven/symforge/compare/v7.31.0...v8.0.0) (2026-06-17)


### ⚠ BREAKING CHANGES

* operator/CLI/onboarding surface changed (serve IP/API, compact-3 default, install/init, harness reconfig). The embed facade is unchanged and semver-stable.

### Bug Fixes

* **server,stel:** ledger drain (P2-3), loopback normalize (P3-8), honest fusion-empty status (P3-7) ([e494fe4](https://github.com/special-place-ai-heaven/symforge/commit/e494fe4eccc8041f90d1fb919c0c4b00a1002f7f))
* **server:** load admin GUI under a key (P2-1); redact AAP preset secret (P2-5) ([c9193d5](https://github.com/special-place-ai-heaven/symforge/commit/c9193d53aa9e8d15c56e3075f20a33fb971e87c8))


### Miscellaneous Chores

* release v8.0.0 ([8fd2742](https://github.com/special-place-ai-heaven/symforge/commit/8fd2742860f736a127f4bba3eb0c700add7ead64))

## [7.31.0](https://github.com/special-place-ai-heaven/symforge/compare/v7.30.0...v7.31.0) (2026-06-17)


### Features

* **aap:** 008 AAP operator panel + presets (G-044) ([77ee6f9](https://github.com/special-place-ai-heaven/symforge/commit/77ee6f93f94d9adfcd4440a36b6da66a498a60d3))
* **intelligence:** port four LiveIndex+STEL intelligence patterns ([f7ff882](https://github.com/special-place-ai-heaven/symforge/commit/f7ff8823888ef2d060cf3838d0a5d7f110d11ebc))

## [7.30.0](https://github.com/special-place-ai-heaven/symforge/compare/v7.29.0...v7.30.0) (2026-06-16)


### Features

* **server:** close 004 review P2-C/P2-E/P2-F + 006 cosmetics ([6800640](https://github.com/special-place-ai-heaven/symforge/commit/680064013ff2d56beaf2d3e6397949bc3c7fbcc8))

## [7.29.0](https://github.com/special-place-ai-heaven/symforge/compare/v7.28.0...v7.29.0) (2026-06-16)


### Features

* **server:** 006 admin GUI — /admin + /api/v1, hashed API-key store, Origin gating ([11b4c8b](https://github.com/special-place-ai-heaven/symforge/commit/11b4c8b3d1382e7c2329fde9b7925c40107a18f7))

## [7.28.0](https://github.com/special-place-ai-heaven/symforge/compare/v7.27.0...v7.28.0) (2026-06-16)


### Features

* **server:** 004 P1-A compact-surface enforcement + P2 hardening; feat(cli): 005 harness onboarding ([b7b543c](https://github.com/special-place-ai-heaven/symforge/commit/b7b543cba6613e024734de5bd55f0fc2b4826913))
* **server:** v8 operator server spine (004 — US1/US2/US3) ([dff4bb1](https://github.com/special-place-ai-heaven/symforge/commit/dff4bb11309e48a3ae85f1c06316f407fe5afe67))

## [7.27.0](https://github.com/special-place-ai-heaven/symforge/compare/v7.26.0...v7.27.0) (2026-06-15)


### Features

* **index:** TX-04 test-path recall for T2 reference tasks ([5bbde13](https://github.com/special-place-ai-heaven/symforge/commit/5bbde13182a6ab4daa3fb52c33c040194353285f))
* **index:** TX-04 test-path recall via fair ordering and test xref ([ed0fbc6](https://github.com/special-place-ai-heaven/symforge/commit/ed0fbc6cf656ade035e05d144b87e3b95de96b05))

## [7.26.0](https://github.com/special-place-ai-heaven/symforge/compare/v7.25.0...v7.26.0) (2026-06-15)


### Features

* **xref:** TX-02 Python structured-reference recall for django T2 ([c955fc1](https://github.com/special-place-ai-heaven/symforge/commit/c955fc1c13e4e57c650595da7dd3d1cf00146cff))
* **xref:** TX-02 structured-reference recall for django T2 ([eb60a4b](https://github.com/special-place-ai-heaven/symforge/commit/eb60a4b7a69a01a8f0ab28e87115793218cd14a9))

## [7.25.0](https://github.com/special-place-ai-heaven/symforge/compare/v7.24.1...v7.25.0) (2026-06-14)


### Features

* **stel:** raise compact reference cap for TX-01 ([830ad8f](https://github.com/special-place-ai-heaven/symforge/commit/830ad8f44787d01273ea0e70600fb5c8df86f4cc)), closes [#315](https://github.com/special-place-ai-heaven/symforge/issues/315)

## [7.24.1](https://github.com/special-place-ai-heaven/symforge/compare/v7.24.0...v7.24.1) (2026-06-14)


### Bug Fixes

* **stel:** remediate Phase 2 H3 explore gate ([30e393c](https://github.com/special-place-ai-heaven/symforge/commit/30e393c7267f477e6b282a8fceb14e63ff18c826))

## [7.24.0](https://github.com/special-place-ai-heaven/symforge/compare/v7.23.0...v7.24.0) (2026-06-14)


### Features

* **stel:** harden Phase 2 L2 admission states ([f7b32fe](https://github.com/special-place-ai-heaven/symforge/commit/f7b32fe435d0c470cf77915f20a943d381968097))

## [7.23.0](https://github.com/special-place-ai-heaven/symforge/compare/v7.22.0...v7.23.0) (2026-06-14)


### Features

* **stel:** close Phase 2 multi-hop golden replay ([3d64b96](https://github.com/special-place-ai-heaven/symforge/commit/3d64b965991db91d6c6b5d2b11b7857ce52322e9))

## [7.22.0](https://github.com/special-place-ai-heaven/symforge/compare/v7.21.2...v7.22.0) (2026-06-14)


### Features

* **stel:** implement Phase 1 compact-3 surface ([29a39f3](https://github.com/special-place-ai-heaven/symforge/commit/29a39f3147b05d464b0511f7e6cb9f7700f9448f))
* **v8:** real token savings payloads and STEL architecture charter ([558cb69](https://github.com/special-place-ai-heaven/symforge/commit/558cb693f3cc5b60313b09d7b0aa091fdb0911a9))


### Bug Fixes

* **ci:** align STEL tools with allow lists and test fixtures ([d4fcd0a](https://github.com/special-place-ai-heaven/symforge/commit/d4fcd0ac0deac564eda4fa5ae2b8b7613ae461d0))
* **ci:** satisfy clippy gates for STEL integration tests ([cf87d8e](https://github.com/special-place-ai-heaven/symforge/commit/cf87d8ebe255cd7c0ca09f89deb09c2dfdff0e26))
* **health:** report token savings against windowed-read baseline ([0db0325](https://github.com/special-place-ai-heaven/symforge/commit/0db0325f37d05a10a42afe91589fde6a345871d3))
* **test:** align hook and sidecar tests with savings footer format ([66742f1](https://github.com/special-place-ai-heaven/symforge/commit/66742f14f82f94044917ffc911ffb8afc4a9f251))

## [7.21.2](https://github.com/special-place-ai-heaven/symforge/compare/v7.21.1...v7.21.2) (2026-06-12)


### Bug Fixes

* **init:** strip UTF-8 BOM when parsing client config files ([b80aaba](https://github.com/special-place-ai-heaven/symforge/commit/b80aaba378284beda1a8b9d8b88b4513565e8f6e))

## [7.21.1](https://github.com/special-place-ai-heaven/symforge/compare/v7.21.0...v7.21.1) (2026-06-11)


### Bug Fixes

* **admission:** honest accounting for excluded files (SF-004/012/025) ([b3d4ed6](https://github.com/special-place-ai-heaven/symforge/commit/b3d4ed60b488064bc0ba9174612f33a6e62e45cb))
* **config:** tolerate JSONC trailing commas and accept libyaml flow-indentation ([88081cc](https://github.com/special-place-ai-heaven/symforge/commit/88081ccdf8d7e2d4ae349f33e8c5a9a664e1224b))
* **conventions:** add Python/Go/Kotlin/Elixir heuristics and fix doubled labels ([093f561](https://github.com/special-place-ai-heaven/symforge/commit/093f561bda6d8c4e4d0cf6ab3292911a14d1dacd))
* **explore:** calibrate concept ranking precision and honesty (bounded subset) ([062516b](https://github.com/special-place-ai-heaven/symforge/commit/062516bb200ce2656f3d1f761286d3ebb662d285))
* **health:** make quarantine expected_* classifier fire off-repo, page the registry, and tell the truth about noise filters ([49ef4bd](https://github.com/special-place-ai-heaven/symforge/commit/49ef4bdde8b41913e868239f7b08e2c61177bcbb))
* **hook:** advertise valid 'symforge init' in sidecar fail-open hint ([d96cf7a](https://github.com/special-place-ai-heaven/symforge/commit/d96cf7a6efa0c414d67fc1d4cb976b5757db61df))
* **parsing:** disambiguate C-family .h headers and drop string-literal phantoms ([49f6b37](https://github.com/special-place-ai-heaven/symforge/commit/49f6b370d3e63b05f346a9438a882754ac88d129))
* **parsing:** stop JSON keys spanning the whole document ([199b45c](https://github.com/special-place-ai-heaven/symforge/commit/199b45c7ddc682715db996404908c506b661c445))
* **parsing:** track fenced code blocks in markdown section extractor ([7f1833d](https://github.com/special-place-ai-heaven/symforge/commit/7f1833d15c15689b00640cb8431dcc0416e1cb49))
* **parsing:** unescape all four key escapes in toml header lookup ([7c606aa](https://github.com/special-place-ai-heaven/symforge/commit/7c606aaf077dd15e0ec066892855681fac00a477))
* **path-shadow:** resolve install identity so a launcher shim is not a false shadow ([9882b4a](https://github.com/special-place-ai-heaven/symforge/commit/9882b4a339f58c4d3d89b51ff906d628eb55108c))
* **protocol:** identify as symforge in MCP initialize serverInfo ([25021b8](https://github.com/special-place-ai-heaven/symforge/commit/25021b893b4df931ef6101fc3c9e6761cf533a0c))
* **search:** cap per-line length in text-search snippet renderer ([ec2f6fc](https://github.com/special-place-ai-heaven/symforge/commit/ec2f6fc0a080740b0adffac9b2bc39f0cf54d556))
* **windows:** stop console windows flashing from daemon child spawns ([9cd2011](https://github.com/special-place-ai-heaven/symforge/commit/9cd2011abb70b70074310275ee6ca268cb36ba3a))

## [7.21.0](https://github.com/special-place-ai-heaven/symforge/compare/v7.20.0...v7.21.0) (2026-06-11)


### Features

* **parsing:** adopt nielsenko tree-sitter-dart 0.2.0 with field-based extraction ([1c49685](https://github.com/special-place-ai-heaven/symforge/commit/1c49685333e12161453f9cb381ea6e92c9d81564))


### Bug Fixes

* **hook:** bounded stdin read so the hook can never hang waiting for EOF ([5848933](https://github.com/special-place-ai-heaven/symforge/commit/5848933823d7c260a10e306ab11441c2ca6d3b9e))

## [7.20.0](https://github.com/special-place-ai-heaven/symforge/compare/v7.19.4...v7.20.0) (2026-06-11)


### Features

* **search:** rank Tier-2 metadata-only paths in search_files; fix get_symbol_context default budget ([c7498c7](https://github.com/special-place-ai-heaven/symforge/commit/c7498c753aadeb70fe7a2c7b2438a9e4553fb9eb))


### Bug Fixes

* **parsing,explore:** balanced-paren Angular excuser, .jsx regression fixture, honest stem-match header ([8534ce2](https://github.com/special-place-ai-heaven/symforge/commit/8534ce2ff500f9328856265d7b0ed09b4448efee))
* wave 3 — tree-sitter 0.26.9, watcher NoCache, Tier-2 search, coupling eviction, Angular excuser ([d747441](https://github.com/special-place-ai-heaven/symforge/commit/d7474417f4e38a190095951df0a5b5878321bf58))


### Performance Improvements

* **coupling:** evict dead-path pairs at cold build — 82% db shrink ([e145a21](https://github.com/special-place-ai-heaven/symforge/commit/e145a21731598eda836955824c3b585d38dc6805))
* **watcher:** use NoCache debouncer — kill FileIdMap full-tree walk on Windows ([1b791f0](https://github.com/special-place-ai-heaven/symforge/commit/1b791f0c3525434da770681682e34788d4d1ebee))

## [7.19.4](https://github.com/special-place-ai-heaven/symforge/compare/v7.19.3...v7.19.4) (2026-06-11)


### Bug Fixes

* **content:** detect and report NUL bytes in source instead of silent space rendering ([95d5385](https://github.com/special-place-ai-heaven/symforge/commit/95d5385dcc6598b54ee3ac8c13c9c5c8cf1a04f5))
* dogfood open items — .symforge growth bounds, Tier-2 UX, NUL-byte honesty ([2a43ab1](https://github.com/special-place-ai-heaven/symforge/commit/2a43ab1675c5c306e613f848cf4462e8b1854cba))
* **protocol:** honest Tier-2 metadata-only response instead of file-not-found ([3ad06f2](https://github.com/special-place-ai-heaven/symforge/commit/3ad06f2f7d72e72271d1df48d3c437c73d4e73b2))
* **state:** bound .symforge growth — tee snapshot retention + coupling.db compaction ([1cb1ec0](https://github.com/special-place-ai-heaven/symforge/commit/1cb1ec0235392193d205e685e720a07eddeafd81))

## [7.19.3](https://github.com/special-place-ai-heaven/symforge/compare/v7.19.2...v7.19.3) (2026-06-10)


### Bug Fixes

* **discovery:** admit dependency lockfiles as Tier 2 metadata-only ([170bfbc](https://github.com/special-place-ai-heaven/symforge/commit/170bfbc4aeaa04fb50e012212df0bfcf1a43cbf5))
* dogfood campaign — TSX grammar, admission tiering, watcher state, explore ranking, health accounting, output UX ([176dd33](https://github.com/special-place-ai-heaven/symforge/commit/176dd33554f887c45c8a88e1742682ff1731366d))
* **explore:** never drop query terms that match indexed symbols ([068d6e7](https://github.com/special-place-ai-heaven/symforge/commit/068d6e78f8662e987cc7f6c54d22138fd7b0fb5b))
* **health:** account every partial parse in the quarantine registry ([69630ba](https://github.com/special-place-ai-heaven/symforge/commit/69630ba85d476208518ed554412528807711d110))
* **index:** apply admission tiering on reload path (index_folder) ([98b328e](https://github.com/special-place-ai-heaven/symforge/commit/98b328e63dee1e903bb8a9490214659667b438e6))
* **index:** enforce admission tiering on single-file reindex paths ([ce32e21](https://github.com/special-place-ai-heaven/symforge/commit/ce32e21c446d76b645ba8ee6f956db4d6de05d41))
* **parsing:** parse .tsx with tree-sitter TSX grammar ([0a67523](https://github.com/special-place-ai-heaven/symforge/commit/0a67523f084c145ac825bfd036dd15f3e2996d20))
* **protocol:** output quality cluster — compact dependents, rename preview, kind labels, context-aware tips, health dedup ([5fa3bd1](https://github.com/special-place-ai-heaven/symforge/commit/5fa3bd1c0653a6101928429cc0b38511776fb687))
* **watcher:** add Starting state so health distinguishes startup from off ([b8bae3d](https://github.com/special-place-ai-heaven/symforge/commit/b8bae3d55738a5b69871aa5e8bfe1710c66aee13))

## [7.19.2](https://github.com/special-place-ai-heaven/symforge/compare/v7.19.1...v7.19.2) (2026-06-10)


### Bug Fixes

* **edit:** rebase rerouted edit bases onto the worktree target (review finding 5) ([c577597](https://github.com/special-place-ai-heaven/symforge/commit/c577597ad7036d9977afce06d1e200ef7ac342cd))

## [7.19.1](https://github.com/special-place-ai-heaven/symforge/compare/v7.19.0...v7.19.1) (2026-06-10)


### Bug Fixes

* **conventions:** label a JS-majority folded bucket as JavaScript ([a3ca20a](https://github.com/special-place-ai-heaven/symforge/commit/a3ca20a293cb1c44ee827911188a67e3ba2d677c))
* post-v7.19.0 code-review findings 1-4 (classifier memo, checkpoint receipt, anchor-only stem promotion, JS label) ([5b99c2d](https://github.com/special-place-ai-heaven/symforge/commit/5b99c2d95f58681deacc300f62a08dfe74c9f3ef))
* **protocol:** disclose local-fallback in the checkpoint_now receipt ([1585469](https://github.com/special-place-ai-heaven/symforge/commit/1585469cc9d73353ce3d8fdaed9f3a0f9327cb21))
* **rank:** restrict the SF-006 stem promotion to anchor scoring ([096391a](https://github.com/special-place-ai-heaven/symforge/commit/096391a60f475d498c2069d06536d756cac4edf7))


### Performance Improvements

* **parsing:** memoize SF-003/SF-004 expected-partial classification ([1eee2ac](https://github.com/special-place-ai-heaven/symforge/commit/1eee2ac8f3ab3ff7bafb09b021f473ce59008a00))

## [7.19.0](https://github.com/special-place-ai-heaven/symforge/compare/v7.18.1...v7.19.0) (2026-06-09)


### Features

* **ask:** tool-catalog ToolHelp intent + symforge://tools/catalog resource (SF-010) ([431169b](https://github.com/special-place-ai-heaven/symforge/commit/431169b4f4b27f641e614678d2e30c0c44ee2086))
* **embed:** flat semver-public facade with compile-time contract test ([d5437a3](https://github.com/special-place-ai-heaven/symforge/commit/d5437a346deaf8414ac98bdb3085c3da1c0c1436))
* **embed:** seal the AAP embed boundary (flat facade, musl CI, changelog) ([94293b6](https://github.com/special-place-ai-heaven/symforge/commit/94293b66c80dd83b3c70d79e28d47d56d4be7c7b))
* **health:** surface indexed untracked files; opt-in exclude gate (SF-009) ([a5b00e0](https://github.com/special-place-ai-heaven/symforge/commit/a5b00e0699f9c9100085a38106be27789fe3bc46))


### Bug Fixes

* **conventions:** language-aware detection for TS/JS projects (SF-011) ([15d92a4](https://github.com/special-place-ai-heaven/symforge/commit/15d92a4d0a89b33c996048c4b7d92f93733d0cef))
* **embed:** gate server-only refs unused under the engine-only build ([5ae290a](https://github.com/special-place-ai-heaven/symforge/commit/5ae290a31dd468fc6442282ebfaa31b9975473fd))
* **health:** classify Angular template control-flow as expected framework partial (SF-004) ([94a331a](https://github.com/special-place-ai-heaven/symforge/commit/94a331ac9ec4478652350426aee891da1f96a989))
* **parsing:** classify valid TS import-type[] as an expected grammar limitation (SF-003) ([6025bc9](https://github.com/special-place-ai-heaven/symforge/commit/6025bc958f8d8a20e4226e8269398eafe832080d))
* **protocol:** forward checkpoint_now to the daemon in proxy mode (SF-007) ([ee92e5d](https://github.com/special-place-ai-heaven/symforge/commit/ee92e5de6f09981c9aae1ada036f8393f70e9845))
* **query:** extract the leading symbol from compound ask lookups (SF-005) ([32a6159](https://github.com/special-place-ai-heaven/symforge/commit/32a615950e64a99c557e199d688cf565c1ddc53e))
* **query:** stop a method being its own caller/callee on same-name delegation (SF-002) ([1a18878](https://github.com/special-place-ai-heaven/symforge/commit/1a18878b58e5d5907030830e5b06e4a86bfe7df8))
* **rank:** apply co-change for stem queries naming the anchor + precise fallbacks (SF-006) ([a71fc84](https://github.com/special-place-ai-heaven/symforge/commit/a71fc842b25fd47d3f83db4ff7b5db59326ed90c))
* **shadow:** Windows-native PATH remediation in the ForeignPrefix arm (SF-008) ([b12ec86](https://github.com/special-place-ai-heaven/symforge/commit/b12ec86483071d6a71cf34ad6bbd950f2c97aa98))

### 7.x -- facade introduced

- **Added:** the flat `symforge::embed::*` re-export facade. Previously
  `embed` was a thin module pass-through
  (`pub use crate::{domain, git, live_index, parsing};`); it now flat-exports
  a curated, semver-public set of items and is the sole supported coupling
  surface for embedders.
- Facade surface (all items below are semver-public via `symforge::embed`):
  - From `domain`: `FileClassification`, `FileProcessingResult`,
    `LanguageId`, `ReferenceKind`, `SymbolKind`, `SymbolRecord`
  - From `live_index::query`: `SearchFilesTier`, `SearchFilesView`
  - From `live_index::search`: `search_symbols`, `search_text`,
    `SymbolSearchResult`, `TextSearchResult`, `TextSearchError`
  - From `live_index::store`: `IndexLoadSource`, `IndexedFile`, `ParseStatus`,
    `PublishedIndexState`, `PublishedIndexStatus`, `SharedIndex`,
    `SnapshotVerifyState`
  - From `live_index`: `LiveIndex`
  - From `parsing`: the `parsing` module and `process_file`
  - From `git`: the `git` module and `GitRepo`

## [7.18.1](https://github.com/special-place-ai-heaven/symforge/compare/v7.18.0...v7.18.1) (2026-06-03)


### Bug Fixes

* **daemon:** import PermissionsExt for the Unix token-file 0o600 re-assert ([2065dc8](https://github.com/special-place-ai-heaven/symforge/commit/2065dc87ca6e9d8def240070bb628748ef194857))
* **discovery:** skip Cargo build-dir variants (target-*) from indexing ([d43057b](https://github.com/special-place-ai-heaven/symforge/commit/d43057b9fd44316122ca3a1bf47a1e2a086b6bfb))
* **hook:** route editor hooks through the daemon when the sidecar is dead ([eec28fe](https://github.com/special-place-ai-heaven/symforge/commit/eec28fe0c4209de1477520ee7b4edc37c4b3acd0))
* **index:** reload local index on root mismatch to close the stale-project class ([d128b09](https://github.com/special-place-ai-heaven/symforge/commit/d128b093f9b10cc7e3c206ee69edc5b4385614ed))
* **protocol:** index-state + misuse + honesty fixes; gate server-only tests for embed ([5da24d0](https://github.com/special-place-ai-heaven/symforge/commit/5da24d0de28107242415b3cdb8ac5cc3c7f4a6b5))
* **security:** harden daemon auth, bound index resources, guard .git fast-path ([188f9cc](https://github.com/special-place-ai-heaven/symforge/commit/188f9cc0a536d3b661b6380e17db115c04db17c2))

## [7.18.0](https://github.com/special-place-ai-heaven/symforge/compare/v7.17.4...v7.18.0) (2026-06-03)


### Features

* **launcher:** warn when a different symforge shadows the install on PATH ([c77241b](https://github.com/special-place-ai-heaven/symforge/commit/c77241bcb84752229e0dddf0cc0a7e640ed5b1dc))
* **shadow:** detect and warn when a PATH shadow hides the installed symforge ([9764d33](https://github.com/special-place-ai-heaven/symforge/commit/9764d33ca36a6feb98731a7e6774860645ba4653))

## [7.17.4](https://github.com/special-place-ai-heaven/symforge/compare/v7.17.3...v7.17.4) (2026-06-03)


### Bug Fixes

* **update:** actually prune dead registry entries and retired durable bins ([f84fd31](https://github.com/special-place-ai-heaven/symforge/commit/f84fd31d3dfd4b3af1c64fa4bac23731eb222d38))

## [7.17.3](https://github.com/special-place-ai-heaven/symforge/compare/v7.17.2...v7.17.3) (2026-06-03)


### Bug Fixes

* **ci:** gate cargo-publish on release validation and make it idempotent ([9277177](https://github.com/special-place-ai-heaven/symforge/commit/92771779972fa36b8d9f8cbfb9e4cbd16601b839))
* **health:** report the running binary version in every runtime mode ([46d2252](https://github.com/special-place-ai-heaven/symforge/commit/46d2252241b5f5a4023fcb56af755d71736dfaa1))
* **security:** enforce one sensitive-path guard on every index entrypoint ([83ad311](https://github.com/special-place-ai-heaven/symforge/commit/83ad31151fb1ce40b941efede54e0c81edd498fb))

## [7.17.2](https://github.com/special-place-ai-heaven/symforge/compare/v7.17.1...v7.17.2) (2026-06-02)


### Bug Fixes

* **ci:** pin cargo-publish checkout to the release ref ([c850fed](https://github.com/special-place-ai-heaven/symforge/commit/c850fedd8cdb6d3a74f92d78da20da8f36f358a8))
* **xref:** emit references for bare-value const/static uses ([cf38312](https://github.com/special-place-ai-heaven/symforge/commit/cf38312c8832e42c7a5511c70180513ff19b4994)), closes [#257](https://github.com/special-place-ai-heaven/symforge/issues/257)

## [7.17.1](https://github.com/special-place-ai-heaven/symforge/compare/v7.17.0...v7.17.1) (2026-06-02)


### Bug Fixes

* **protocol:** invalidate stale local index on daemon-proxied project switch ([6303a3c](https://github.com/special-place-ai-heaven/symforge/commit/6303a3c0da35745489ed9cad474d1a341e8a6155))
* **query:** scope find_dependents import matching to compatible languages ([6949df8](https://github.com/special-place-ai-heaven/symforge/commit/6949df80f5db2d365ac4d7ba710283769674b5a8))

## [7.17.0](https://github.com/special-place-ai-heaven/symforge/compare/v7.16.0...v7.17.0) (2026-06-02)


### Features

* **cargo:** add engine-only `embed` feature so library consumers skip the server surface ([1fa7366](https://github.com/special-place-ai-heaven/symforge/commit/1fa736600db940c38a645deecf65f3bbed84609d))

## [7.16.0](https://github.com/special-place-ai-heaven/symforge/compare/v7.15.4...v7.16.0) (2026-06-02)


### Features

* **update:** orchestrate daemon-stop, OS-native install, verify, and client reconcile ([8e8f894](https://github.com/special-place-ai-heaven/symforge/commit/8e8f89473bb5d867904fb5405b916ab0c92318fb))


### Bug Fixes

* **daemon:** allow unsafe_code on the update daemon-stop libc::kill paths ([47a0e66](https://github.com/special-place-ai-heaven/symforge/commit/47a0e662a791afa71b78487dfb5b2c5a6f5f76c0))

## [7.15.4](https://github.com/special-place-ai-heaven/symforge/compare/v7.15.3...v7.15.4) (2026-06-01)


### Bug Fixes

* **protocol:** close trust + correctness gaps from self-audit ([089af96](https://github.com/special-place-ai-heaven/symforge/commit/089af962a3396de9bfa789f7ad866c1847db67c4))


### Performance Improvements

* **get_file_context:** compress the large-file summary note ([8a7600f](https://github.com/special-place-ai-heaven/symforge/commit/8a7600fdd89f8f73391e51842958adcd03e1f52f))
* **protocol:** collapse trust envelope to one line on clean results ([dc9d4f7](https://github.com/special-place-ai-heaven/symforge/commit/dc9d4f78b990e01ad98c9b6e0e67d9d16e59065b))

## [7.15.3](https://github.com/special-place-ai-heaven/symforge/compare/v7.15.2...v7.15.3) (2026-06-01)


### Bug Fixes

* **npm:** diagnose WSL Windows-prefix trap in launcher resolve error ([08816f4](https://github.com/special-place-ai-heaven/symforge/commit/08816f4f3db2ec13a3f885c4e9064e3705b7590f))
* **npm:** diagnose WSL Windows-prefix trap in launcher resolve error ([2c5df02](https://github.com/special-place-ai-heaven/symforge/commit/2c5df02f85285428d723fe88a15f312969101842))

## [7.15.2](https://github.com/special-place-ai-heaven/symforge/compare/v7.15.1...v7.15.2) (2026-05-30)


### Bug Fixes

* **runtime:** OS-tag sidecar/daemon runtime files for per-OS isolation ([f5075aa](https://github.com/special-place-ai-heaven/symforge/commit/f5075aa6cb89e8d2c855b1dc0fcf26972774fdbb))
* **runtime:** OS-tag sidecar/daemon runtime files for per-OS isolation ([35c1adb](https://github.com/special-place-ai-heaven/symforge/commit/35c1adb288d0d13eb796a9a6ae4b9b79e086e38e))

## [7.15.1](https://github.com/special-place-ai-heaven/symforge/compare/v7.15.0...v7.15.1) (2026-05-30)


### Bug Fixes

* **discovery:** forbid WSL Windows-profile/drive mounts as auto-index root ([b1170a2](https://github.com/special-place-ai-heaven/symforge/commit/b1170a2d17f1222472aa82e282ddaf8e8fa5946a))

## [7.15.0](https://github.com/special-place-ai-heaven/symforge/compare/v7.14.4...v7.15.0) (2026-05-29)


### Features

* **version:** warn when the daemon binary is stale vs an installed update ([5e1e50c](https://github.com/special-place-ai-heaven/symforge/commit/5e1e50cd8fb16255ca1990665a15e92ec824947c))

## [7.14.4](https://github.com/special-place-ai-heaven/symforge/compare/v7.14.3...v7.14.4) (2026-05-29)


### Bug Fixes

* **edit:** normalize line endings in batch edit_within matching ([556216f](https://github.com/special-place-ai-heaven/symforge/commit/556216fe83493bb75555272aebaef3d8c4aa01d5))
* **edit:** remove leading attributes when deleting a symbol ([ffbf734](https://github.com/special-place-ai-heaven/symforge/commit/ffbf7344e7635d24f75eca0fcad8cc5f97f3a6d9))
* prompt-context precision, watcher gitignore, and CRLF batch-edit correctness ([8f29ab3](https://github.com/special-place-ai-heaven/symforge/commit/8f29ab3af6a8a0c8450776d0908e9c66fa8cf14c))
* **prompt-context:** match repo-map request terms as whole words ([035296e](https://github.com/special-place-ai-heaven/symforge/commit/035296ea535794d0086a0caaac3e74afac1d3551))
* **prompt-context:** suppress prose-word false-positive symbol hints ([9deaee8](https://github.com/special-place-ai-heaven/symforge/commit/9deaee800909f334151c7b2ecd7ca2928db4e6b0))
* **watcher:** skip gitignored paths on incremental indexing ([fc2d9e6](https://github.com/special-place-ai-heaven/symforge/commit/fc2d9e6125a5d946a9235a15bed1331bd7850275))

## [7.14.3](https://github.com/special-place-ai-heaven/symforge/compare/v7.14.2...v7.14.3) (2026-05-25)


### Bug Fixes

* sync platform dependency versions ([4974ba1](https://github.com/special-place-ai-heaven/symforge/commit/4974ba1108594e59b10b2adad16619b9b8a0ca77))

## [7.14.2](https://github.com/special-place-ai-heaven/symforge/compare/v7.14.1...v7.14.2) (2026-05-25)


### Bug Fixes

* make npm distribution av-safe ([6e96d99](https://github.com/special-place-ai-heaven/symforge/commit/6e96d99ead459810b7a4c8b420b429dd55a81430))

## [7.14.1](https://github.com/special-place-administrator/symforge/compare/v7.14.0...v7.14.1) (2026-05-23)


### Bug Fixes

* include Rust impl method call references ([37765d2](https://github.com/special-place-administrator/symforge/commit/37765d2f453ea41d721bddcce4a6c5d48d07ff2e))

## [7.14.0](https://github.com/special-place-administrator/symforge/compare/v7.13.1...v7.14.0) (2026-05-23)


### Features

* add a persistent idempotency substrate for retry-safe mutating tool calls ([1f48c18](https://github.com/special-place-administrator/symforge/commit/1f48c180096922002afee69d823f7d86a263dd54))
* make `index_folder` replay-safe with optional idempotency keys ([ff52ae3](https://github.com/special-place-administrator/symforge/commit/ff52ae3bd4f82b83ae16732f42be0ab03b80db22))
* make structural edit tools replay-safe with optional idempotency keys ([07496c2](https://github.com/special-place-administrator/symforge/commit/07496c2c025c7c550df84352413ba7804061a576))
* add explicit checkpointing for byte-exact local index snapshots ([2fcd1ae](https://github.com/special-place-administrator/symforge/commit/2fcd1ae6627dd108091cfdb60d4273b52fe2866b))
* retire placeholder repair/run-lifecycle tools until they have real durable state ([d5d529e](https://github.com/special-place-administrator/symforge/commit/d5d529eb8853da9cb20564e69202f5ba994903bd))
* quarantine corrupt or version-incompatible snapshots instead of dropping them ([b1e89e2](https://github.com/special-place-administrator/symforge/commit/b1e89e234f97cd2764bbcaac900a1a828e4689d8))
* surface snapshot verification state and mismatch evidence in health output ([5342521](https://github.com/special-place-administrator/symforge/commit/534252171b667c782891d05296f96378c61cd7c2))
* surface parse/span quarantine counts in full and compact health output ([0c8976b](https://github.com/special-place-administrator/symforge/commit/0c8976bc6c8d618c890d8121366b302c1ac284b1))
* standardize machine-readable result status metadata across public tool outcomes ([d6f89e5](https://github.com/special-place-administrator/symforge/commit/d6f89e5799fdeb4fea61055ee75d96ed2b1993bd))
* strengthen CI with release-build, clippy, test, and package smoke gates ([6f52074](https://github.com/special-place-administrator/symforge/commit/6f520748aee8a3727653d8953958d307b94c357e))
* add exact CRLF and watcher-read regression coverage ([176640d](https://github.com/special-place-administrator/symforge/commit/176640d427785ada3274df6b54048594b724193d))
* add Windows launcher smoke coverage for the npm installer path ([95d57ce](https://github.com/special-place-administrator/symforge/commit/95d57ce3706e722474bc1911ecef5e02bfaf4bf1))
* keep the retired `trace_symbol` daemon alias available with an explicit deprecation warning ([50a2f5c](https://github.com/special-place-administrator/symforge/commit/50a2f5c0d959827704c198b2d6183dec5a0283ed))
* split read and search protocol handling into focused modules without changing behavior ([12b530f](https://github.com/special-place-administrator/symforge/commit/12b530f0e32e537f515acafeca510896bc81a65c))
* split edit protocol handling into focused modules without changing behavior ([fe39903](https://github.com/special-place-administrator/symforge/commit/fe39903994f4a303865aa68e91b0d7732d0d5bd9))
* split live-index query helpers into focused modules without changing behavior ([d27a303](https://github.com/special-place-administrator/symforge/commit/d27a3039c2d4fabc0a37802465b3584f2795dad2))
* report runtime identity, project identity, and reset state more clearly in health output ([b90f7b2](https://github.com/special-place-administrator/symforge/commit/b90f7b2467fe8e27752285bb4c8dd0a10cbf4a84))
* harden guidance ranking boundaries and noise filtering ([1289f17](https://github.com/special-place-administrator/symforge/commit/1289f1743f59620fcfddc12470bbf68dd71ebdc3))
* parse Rust raw identifiers and raw string references more accurately ([54d0208](https://github.com/special-place-administrator/symforge/commit/54d0208a1786a260ac07428c4d6c4b1722fff237))
* return actionable parser diagnostics from `validate_file_syntax` ([2c98649](https://github.com/special-place-administrator/symforge/commit/2c986498f19546378070ad8abf20bebeb14e4b63))
* close the final review register with release-readiness evidence ([0711554](https://github.com/special-place-administrator/symforge/commit/0711554ed85be18e430f412a22f5e7c1174ebbf1))


### Bug Fixes

* keep compact-health client allowlists in sync with the public tool surface ([19f49d5](https://github.com/special-place-administrator/symforge/commit/19f49d507b91190fa91147c11e0bd05f7c6f46be))
* harden daemon binding and optional local authentication behavior ([f8e9d07](https://github.com/special-place-administrator/symforge/commit/f8e9d0774396e43f933051f18a968d0121bb7070))
* make stale-daemon cleanup safer with PID, executable, and ownership checks ([0c8db53](https://github.com/special-place-administrator/symforge/commit/0c8db53bb895a710283d5df6e513b35ba432f7df))
* require clearer symbol-context disambiguation instead of returning ambiguous matches ([e5c2a4b](https://github.com/special-place-administrator/symforge/commit/e5c2a4b6aeab3e4c67add185ba91c3b693cd10b7))

## [7.13.1](https://github.com/special-place-administrator/symforge/compare/v7.13.0...v7.13.1) (2026-05-22)


### Compatibility

* document that retired daemon alias `trace_symbol` remains available with deprecation through v7.x, is planned for removal in v8.0, and stays excluded from generated client allow-lists.


### Bug Fixes

* keep all-client init on injected home ([3c7daf5](https://github.com/special-place-administrator/symforge/commit/3c7daf5f70a7b4aac4775e67f72c90cbb3f3e5b7))
* stabilize harness init paths ([9732a7d](https://github.com/special-place-administrator/symforge/commit/9732a7dbf735856d1a1d29303c3d7583694011c2))

## [7.13.0](https://github.com/special-place-administrator/symforge/compare/v7.12.0...v7.13.0) (2026-05-21)


### Features

* add CI YAML repository intelligence facts ([ee418eb](https://github.com/special-place-administrator/symforge/commit/ee418ebb0358555a32d7680d2779f6584859c80f))
* add edit tool result statuses ([ba1455f](https://github.com/special-place-administrator/symforge/commit/ba1455f3f40170d7cf9b196b0dee55795ef49290))
* **analytics:** add bounded tool call queue ([6bdde6a](https://github.com/special-place-administrator/symforge/commit/6bdde6a95b69528bfc1648c694ed7c8cebd1a99c))
* **analytics:** add CLI status summary export reset ([f968214](https://github.com/special-place-administrator/symforge/commit/f968214e91abb6c1e8a6b0b4c8822a588a90b75f))
* **analytics:** add local sqlite store foundation ([f8ffa36](https://github.com/special-place-administrator/symforge/commit/f8ffa362decad02a95340333953202ab7db6a1a2))
* surface sidecar status in health ([03bf46f](https://github.com/special-place-administrator/symforge/commit/03bf46fa2515821a040e985dbba16583e923e5c1))


### Bug Fixes

* classify obsidian internals as personal tooling ([2a4577a](https://github.com/special-place-administrator/symforge/commit/2a4577a39a76c38e33889519d689dd458d3a837c))
* preserve same-line docs in replace_symbol_body ([691e0a7](https://github.com/special-place-administrator/symforge/commit/691e0a713035309d910b78b3cdf2d540112a4d37))

## [7.12.0](https://github.com/special-place-administrator/symforge/compare/v7.11.1...v7.12.0) (2026-05-19)


### Features

* ship RTK surgical hardening ([aa66ee7](https://github.com/special-place-administrator/symforge/commit/aa66ee70455fb79d9ce6fba08987e7ca24f68be2))

## [7.11.1](https://github.com/special-place-administrator/symforge/compare/v7.11.0...v7.11.1) (2026-05-17)


### Bug Fixes

* accept max_tokens for get_file_content ([a826019](https://github.com/special-place-administrator/symforge/commit/a826019729d418f234900f7b5064279b8712fe4c))
* pin tree-sitter parser versions exactly ([036f46c](https://github.com/special-place-administrator/symforge/commit/036f46c81ebfc4f42e511acf2c90eff3d68a7589))
* tolerate borrowed raw identifiers in rust parser ([043b884](https://github.com/special-place-administrator/symforge/commit/043b884ad5a6b81cfeb85320bc34f20f6670c952))
* update tree-sitter parser crates ([9f7ff32](https://github.com/special-place-administrator/symforge/commit/9f7ff32e3c385674f11a2282d37ddcfc41d034d1))

## [7.11.0](https://github.com/special-place-administrator/symforge/compare/v7.10.0...v7.11.0) (2026-05-17)


### Features

* **edit:** enable call-time worktree routing ([cede566](https://github.com/special-place-administrator/symforge/commit/cede566ad00e5d206da3efb8ed419391fb6aa35b))
* resolve cochange ranking lazily ([7d374ef](https://github.com/special-place-administrator/symforge/commit/7d374ef98a06a33c83629a254b01f29935719f55))


### Bug Fixes

* restore worktree misuse counter gate ([5ed437c](https://github.com/special-place-administrator/symforge/commit/5ed437cea488b92ceff53df06e4c28824d7541f2))
* reuse cached frecency store for ranking ([69431df](https://github.com/special-place-administrator/symforge/commit/69431dfef589644b639e67a428f131bb824f7c13))

## [7.10.0](https://github.com/special-place-administrator/symforge/compare/v7.9.2...v7.10.0) (2026-05-16)


### Features

* **edit:** add pre-write tee snapshots ([22a5edb](https://github.com/special-place-administrator/symforge/commit/22a5edb6f59eabd39efaaeba5bdfa4fd6ae1af88))

## [7.9.2](https://github.com/special-place-administrator/symforge/compare/v7.9.1...v7.9.2) (2026-05-16)


### Bug Fixes

* close trust gate evidence and observability ([0dcbba4](https://github.com/special-place-administrator/symforge/commit/0dcbba43365df6cfcd1f70c8319b99711efc446e))

## [7.9.1](https://github.com/special-place-administrator/symforge/compare/v7.9.0...v7.9.1) (2026-05-16)


### Bug Fixes

* stabilize search and context trust gates ([c0bc663](https://github.com/special-place-administrator/symforge/commit/c0bc6637d3547244571a893e790b9b83c1de297e))

## [7.9.0](https://github.com/special-place-administrator/symforge/compare/v7.8.2...v7.9.0) (2026-05-16)


### Features

* **search-files:** fuse cochange ranking ([c90a757](https://github.com/special-place-administrator/symforge/commit/c90a7577cbc64712694128b158846cea52a1bb82))

## [7.8.2](https://github.com/special-place-administrator/symforge/compare/v7.8.1...v7.8.2) (2026-05-15)


### Bug Fixes

* **frecency:** avoid DB creation during search rerank ([6ee9f6d](https://github.com/special-place-administrator/symforge/commit/6ee9f6dbce89c14967f09aacda5deb7f2e67cc95))

## [7.8.1](https://github.com/special-place-administrator/symforge/compare/v7.8.0...v7.8.1) (2026-05-15)


### Bug Fixes

* align edit_plan symbol lines with selectors ([c8ba267](https://github.com/special-place-administrator/symforge/commit/c8ba267868e0eca59b5f157c46e255ece269062f))
* disambiguate rust method-call references ([cfc261f](https://github.com/special-place-administrator/symforge/commit/cfc261fc5605e4c45cf586a894df4132a96353a5))

## [7.8.0](https://github.com/special-place-administrator/symforge/compare/v7.7.0...v7.8.0) (2026-05-15)


### Features

* **context:** enforce render budget and collapse test modules for H.6 ([e691f10](https://github.com/special-place-administrator/symforge/commit/e691f106bff565530f5ae45e68dc543f1289914a))
* **coupling:** H.1f pre-flight generation fence for refresh_on_reconcile_tick ([b0f202b](https://github.com/special-place-administrator/symforge/commit/b0f202b7c53f7c490608f23f6c9c717c65f46c3b))
* **daemon, watcher:** cooperative cancellation token for watcher reload paths ([4fa5a97](https://github.com/special-place-administrator/symforge/commit/4fa5a9767792de2fcee080c1197fb95961016c81))
* **find_references:** qualified-path coverage via shared collector for H.5 ([42c8e16](https://github.com/special-place-administrator/symforge/commit/42c8e16b9bbe98e5addf902df0ed0f9698c9666b))
* **live-index:** add project-generation fence for SharedIndexHandle mutations ([9325fd1](https://github.com/special-place-administrator/symforge/commit/9325fd178d35bcf5fb160c0bb8873428c729ddc0))
* **temporal:** H.1e generation fence for git_temporal publication ([a2d81bc](https://github.com/special-place-administrator/symforge/commit/a2d81bc63d098694dde95ba0a7bb858086cffb37))
* **watcher:** close H.1d sibling leak surfaces ([8007a2d](https://github.com/special-place-administrator/symforge/commit/8007a2d20046b775cf39719e6952d49d1e876f84))
* **watcher:** generation-fence migration + Layer 3 bounded-backoff retry ([3d225be](https://github.com/special-place-administrator/symforge/commit/3d225bef7b41788bac57f4f3a8e93433bee9e197))


### Bug Fixes

* **find_dependents:** tighten Pass 2 collision filter for H.4 ([251d7f0](https://github.com/special-place-administrator/symforge/commit/251d7f04b20559c7c8a3afff41c1859e0836b99c))
* **health:** unify health source-of-truth across full and compact paths for H.2 ([be509a7](https://github.com/special-place-administrator/symforge/commit/be509a78ea0cb6a39bec59e15cd6ffb7097b9fbc))
* **qualified_usages:** guard prec2 byte-slice with is_char_boundary ([f5de473](https://github.com/special-place-administrator/symforge/commit/f5de473d7cca5507d1525e263551c8db27b0dbc2))
* **search_text:** emit `structural (ast-grep)` envelope label for B-P1-7 ([4d939f1](https://github.com/special-place-administrator/symforge/commit/4d939f142bb95e51605b4767a8feb728d0dce80e))
* **search_text:** resolve innermost enclosing symbol as structural label ([71feb4f](https://github.com/special-place-administrator/symforge/commit/71feb4f009a8aaf42c7578328ca478293ebd4236))

## [7.7.0](https://github.com/special-place-administrator/symforge/compare/v7.6.2...v7.7.0) (2026-05-11)


### Features

* **explore:** append rank-signal footer documenting score composition ([d9eecb5](https://github.com/special-place-administrator/symforge/commit/d9eecb53809adbe8035948cd73034b352f666110))
* **health:** surface empty-index reason as actionable banner ([9100d8b](https://github.com/special-place-administrator/symforge/commit/9100d8b77ccd48a77a31d9b734ece9d831af9c41))
* **health:** surface reconcile repairs on idle watcher line ([34e97fb](https://github.com/special-place-administrator/symforge/commit/34e97fb2caa766b29d5bf13f48af442431f39b0c))
* **query:** add vendor and personal-tooling path predicates ([e8fe429](https://github.com/special-place-administrator/symforge/commit/e8fe4299fbb7ab16fa2a11976cbcde73ad2edfa7))
* **search:** default-exclude vendor and personal-tooling paths ([f804d21](https://github.com/special-place-administrator/symforge/commit/f804d214636b305c19876b9dea669a8e5d6b003b))


### Bug Fixes

* **discovery:** allow projects named tmp/var/home not under filesystem root ([5af8ccc](https://github.com/special-place-administrator/symforge/commit/5af8ccc1519bf77186966eeb8b5c211def5a08af))
* **frecency:** defer DB open from boot to first commitment bump ([0f2b723](https://github.com/special-place-administrator/symforge/commit/0f2b723ecfa886dfcc2eca00edcd40c01fbf39f2))
* **sidecar:** SO_REUSEADDR + deterministic shutdown for parallel test fan-out ([e77b009](https://github.com/special-place-administrator/symforge/commit/e77b009a85e5a783d6179e295bfff60bc469009f))

## [7.6.2](https://github.com/special-place-administrator/symforge/compare/v7.6.1...v7.6.2) (2026-04-24)


### Bug Fixes

* **io:** add path-named context to startup file-write sites ([7c04744](https://github.com/special-place-administrator/symforge/commit/7c04744a0ef0afd62b1575084badf248c5ba694d))

## [7.6.1](https://github.com/special-place-administrator/symforge/compare/v7.6.0...v7.6.1) (2026-04-24)


### Bug Fixes

* **daemon:** fix spawn_blocking/governor races and stale PID cleanup ([f58afbc](https://github.com/special-place-administrator/symforge/commit/f58afbc72ca942cdeb05bc5cba75c49b330c5ae3))

## [7.6.0](https://github.com/special-place-administrator/symforge/compare/v7.5.2...v7.6.0) (2026-04-21)


### Features

* **get-file-content:** add offset/limit aliases and deny_unknown_fields ([5c69175](https://github.com/special-place-administrator/symforge/commit/5c691755b85f760be94b3535cb73952be70a89df))
* **get-file-content:** normalize offset/limit aliases before proxy call ([afd2f75](https://github.com/special-place-administrator/symforge/commit/afd2f750522edfb399d1fa702fbedf329bbdd3d3))
* **get-file-content:** universal 60 KB byte cap on output ([945e151](https://github.com/special-place-administrator/symforge/commit/945e151728fba3754224bffedb4411ce68b4e888))


### Bug Fixes

* **get-file-content:** address review issues A/B/C ([09fc76a](https://github.com/special-place-administrator/symforge/commit/09fc76afd2932d2e7448ffaf2095cdd08d2e1dec))
* **get-file-content:** agent-agnostic resilience — offset/limit aliases, deny_unknown_fields, 60 KB cap ([4ab20de](https://github.com/special-place-administrator/symforge/commit/4ab20de12d140f48916a6f90cdbc981bb3523bef))

## [Unreleased]

### Bug Fixes

* **get-file-content:** accept `offset`/`limit` as aliases for `start_line`/`end_line` (Read-tool idiom) so agents using the Claude Code `Read` idiom get sliced windows instead of full-file returns
* **get-file-content:** reject unknown input fields with an explicit error naming the unknown field, instead of silently ignoring them
* **get-file-content:** cap all responses at 60 KB; oversized output is truncated at a line boundary with a footer suggesting narrower read modes

## [7.5.0](https://github.com/special-place-administrator/symforge/compare/v7.4.6...v7.5.0) (2026-04-18)


### Features

* **coupling:** land co-change coupling feature (T1–3.2) ([d5d2619](https://github.com/special-place-administrator/symforge/commit/d5d2619ddd2f29aa0311631a404fc7067847e212))
* **edit-and-ranker-hooks#5:** add commit_distance helper in git.rs ([2daa4be](https://github.com/special-place-administrator/symforge/commit/2daa4be360509ec4e46a61a7fe2f4741d9a65dc3))
* **frecency-ranking#2:** SQLite-backed frecency store with bump + decay scoring ([dc31124](https://github.com/special-place-administrator/symforge/commit/dc31124e6a2b09735d23dd56bb025a0c15e0bd6f))
* **frecency-ranking#3:** wire bump hooks + no-bump discovery guards ([d804291](https://github.com/special-place-administrator/symforge/commit/d804291a4fcb679e7c9662a5736a359725f54fcd))
* **frecency-ranking#4:** add rank_by param + fusion to search_files ([74eaa02](https://github.com/special-place-administrator/symforge/commit/74eaa02ba212fe3cb1d31c3aad4fab4158d55882))
* **frecency-ranking#5:** wire graduated HEAD-change reset into LiveIndex boot path ([1adf995](https://github.com/special-place-administrator/symforge/commit/1adf995fbabb7930ace88579f8310ca72a0ce678))
* **frecency-ranking#7:** wire bump hooks to real FrecencyStore ([4a07e4c](https://github.com/special-place-administrator/symforge/commit/4a07e4c6d6aca4ec55fff62fd799b187b8903fa6))
* **frecency-ranking:** cache FrecencyStore per workspace + busy_timeout safety net ([a197f05](https://github.com/special-place-administrator/symforge/commit/a197f058dcfd05e91699fdec1ead3fccd114d269))
* **git:** add head_sha helper for HEAD resolution ([3778e7f](https://github.com/special-place-administrator/symforge/commit/3778e7fac81d1493e5a3153b136578d3efebe800))
* **worktree-awareness#2:** add src/worktree.rs with canonicalize + cache + resolve_target_path ([98c17dd](https://github.com/special-place-administrator/symforge/commit/98c17ddee1b702870e023d93d259d3be64eefa2d))
* **worktree-awareness#3:** plumb working_directory through 7 edit handlers ([f56fcd0](https://github.com/special-place-administrator/symforge/commit/f56fcd043cef664abb274e66001c602607714bab))
* **worktree-awareness#4:** health misuse counter + conventions answer ([e3062f0](https://github.com/special-place-administrator/symforge/commit/e3062f0c9809de4562878903d795dbebc23d3e66))
* **worktree-awareness#4:** register WorktreeAwareEditHook + emit reroute response ([79258d7](https://github.com/special-place-administrator/symforge/commit/79258d72a9873d2432fd8abe2e4ac0160363c628))


### Bug Fixes

* **ci:** skip merge commits in conventional-commits validator ([0789887](https://github.com/special-place-administrator/symforge/commit/0789887fed0d60a545bb3f2964cdcea1a6ba2b2a))
* **parsing#1:** clamp error-snippet window to UTF-8 char boundaries ([9a14a7d](https://github.com/special-place-administrator/symforge/commit/9a14a7d204fc5544616bd19566f09995bb82a38c))
* **parsing:** cap AST walk depth so recursive walkers don't stack-overflow ([77cabec](https://github.com/special-place-administrator/symforge/commit/77cabec7f483a324655c90c27c78cd08d297a6ff))

## [7.4.6](https://github.com/special-place-administrator/symforge/compare/v7.4.5...v7.4.6) (2026-04-12)


### Bug Fixes

* restore full self-hosting Rust parsing ([c8b5c51](https://github.com/special-place-administrator/symforge/commit/c8b5c5114fe5040b89bb44a60052a9c894af4117))

## [7.4.5](https://github.com/special-place-administrator/symforge/compare/v7.4.4...v7.4.5) (2026-04-12)


### Bug Fixes

* use dedicated indexing pool for Windows reindexing ([884f502](https://github.com/special-place-administrator/symforge/commit/884f5025de76e682441f1616af2e9ed8f0fe2d9c))

## [7.4.4](https://github.com/special-place-administrator/symforge/compare/v7.4.3...v7.4.4) (2026-04-12)


### Bug Fixes

* offload local index_folder reload to blocking pool ([5f851da](https://github.com/special-place-administrator/symforge/commit/5f851dac685ad2e9dacae7dfa12db6ac1ffa6436))

## [7.4.3](https://github.com/special-place-administrator/symforge/compare/v7.4.2...v7.4.3) (2026-04-10)


### Bug Fixes

* accept 'body' as alias for 'new_body' in replace_symbol_body ([8996c9b](https://github.com/special-place-administrator/symforge/commit/8996c9b1d8454e45be5e5173df6bce6195754da4))

## [7.4.2](https://github.com/special-place-administrator/symforge/compare/v7.4.1...v7.4.2) (2026-04-09)


### Performance Improvements

* add release profile optimization and Aho-Corasick multi-term search ([aed8ec8](https://github.com/special-place-administrator/symforge/commit/aed8ec8b975b69f0118dc4fbed3c9d852879f164))

## [7.4.1](https://github.com/special-place-administrator/symforge/compare/v7.4.0...v7.4.1) (2026-04-08)


### Bug Fixes

* add expando_char preprocessing for ast-grep structural patterns ([9bc10db](https://github.com/special-place-administrator/symforge/commit/9bc10db97fd318557c46b23f3028f37db2bbd0ad))

## [7.4.0](https://github.com/special-place-administrator/symforge/compare/v7.3.0...v7.4.0) (2026-04-08)


### Features

* add adaptive detail levels based on token budget ([6d873df](https://github.com/special-place-administrator/symforge/commit/6d873dfe7d3ed2458f7fbf38e20e01f8fe117b9e))
* add ast-grep structural search to search_text tool ([3c2f22c](https://github.com/special-place-administrator/symforge/commit/3c2f22c5bf466717e1eeab7c7a9d94f317f36d86))
* add max_tokens budget enforcement to 11 search/navigation tools ([3802398](https://github.com/special-place-administrator/symforge/commit/3802398209bb22e43251e1b948bf0fd7dd2d154d))
* add MCP tool annotations to all 30 tools ([2f9d44b](https://github.com/special-place-administrator/symforge/commit/2f9d44b706b7bfa17e35003ae2bd5681e05d5a5a))
* add per-result confidence scores to 5 search/navigation tools ([bd0e97d](https://github.com/special-place-administrator/symforge/commit/bd0e97dccf64e92ee1fa3b316506e7e56bf96108))


### Bug Fixes

* suppress PreToolUse hints when sidecar active, fix Windows init test ([0ed2a9b](https://github.com/special-place-administrator/symforge/commit/0ed2a9b6777599e00adc1530aff0132627020396))


### Performance Improvements

* eliminate per-query allocations in trigram search ([7c3dd1d](https://github.com/special-place-administrator/symforge/commit/7c3dd1d9ae9fcaf4ebf50e8d65d724118a047702))
* replace RwLock with ArcSwap for lock-free concurrent reads ([7fad483](https://github.com/special-place-administrator/symforge/commit/7fad4830f52ddabdf1e55bca684246409b9819e0))

## [7.3.0](https://github.com/special-place-administrator/symforge/compare/v7.2.0...v7.3.0) (2026-04-07)


### Features

* add Claude Desktop MCP server registration with Windows CWD fix ([c6c4377](https://github.com/special-place-administrator/symforge/commit/c6c437799841cf11ab3ffae910716781a8e4dc80))

## [7.2.0](https://github.com/special-place-administrator/symforge/compare/v7.1.0...v7.2.0) (2026-04-07)


### Features

* universal symbol name resolution and C++ qualified names ([59b7fa2](https://github.com/special-place-administrator/symforge/commit/59b7fa2b59da6fbc3a39da5690d014af360fd758))
* universal symbol name resolution for all languages ([2ecd65a](https://github.com/special-place-administrator/symforge/commit/2ecd65a94a63434c3a2fae36b1eafebd04197428))


### Bug Fixes

* resolve impl blocks when LLM drops the `impl` prefix ([23d01de](https://github.com/special-place-administrator/symforge/commit/23d01de2529757d9b4874e6fda44e4cffb32726b))

## [7.1.0](https://github.com/special-place-administrator/symforge/compare/v7.0.0...v7.1.0) (2026-04-07)


### Features

* C/C++ parser improvements, whitespace-flexible editing, insert-after fix ([207fb25](https://github.com/special-place-administrator/symforge/commit/207fb259c6c6f617345f789d04737ec28c3402a7))
* C/C++ parser improvements, whitespace-flexible editing, insert-after fix ([739c867](https://github.com/special-place-administrator/symforge/commit/739c867bdafb7e0b0b6b2e1e59d41192de9f35ea))

## [7.0.0](https://github.com/special-place-administrator/symforge/compare/v6.3.0...v7.0.0) (2026-04-03)


### ⚠ BREAKING CHANGES

* ships a broad trust-calibration pass across sidecar hints, read/query outputs, edit safety signaling, transactional batch operations, and harness init guidance deduplication.
* Line numbers in search_symbols, get_symbol_context, trace_symbol, inspect_match, and sidecar endpoints shift from 0-indexed to 1-indexed. Clients parsing these outputs numerically must account for the +1 change.
* rename Tokenizor → SymForge

### Features

* **01-01:** implement kind-tier disambiguation in resolve_symbol_selector ([2e11ac4](https://github.com/special-place-administrator/symforge/commit/2e11ac4985e690e034da2982fcf3b900d734d30b))
* **02-01:** hook diagnostics — verbose mode, port-missing vs stale, one-time hint ([4547428](https://github.com/special-place-administrator/symforge/commit/4547428aeb984e727947ea94a3f0e40451060216))
* 4 UX improvements from external review feedback (Wave 1) ([430a86a](https://github.com/special-place-administrator/symforge/commit/430a86a4fad65c9725f21037d070349e165f8cee))
* 4 UX improvements from external review feedback (Wave 2) ([0e773e6](https://github.com/special-place-administrator/symforge/commit/0e773e603ee51178d8cc1e36a851ada55c26e9f6))
* add 'ask' smart query tool + token metrics (Suggestions 2 & 10) ([291f544](https://github.com/special-place-administrator/symforge/commit/291f5448e59f7eba497e0dd732489a9eb0d25487))
* add 'summary' verbosity level with heuristic summaries (Suggestion 1) ([90cda29](https://github.com/special-place-administrator/symforge/commit/90cda292fda858c4460dd37c7ec3b48ef79fc65b))
* add AdmissionTier enum and size threshold constants ([48cc242](https://github.com/special-place-administrator/symforge/commit/48cc242852a06b463119757408b911b41efcf493))
* add binary content sniff with NUL, UTF-8, and control-byte heuristics ([e7bd071](https://github.com/special-place-administrator/symforge/commit/e7bd0713957a611e0fabd42f3f6c0e68b042782f))
* add estimate field to all read tool inputs + fix dry_run deserialization bug ([537fa16](https://github.com/special-place-administrator/symforge/commit/537fa165c33f403ce5b828c26c164e921792c9e5))
* add estimate parameter for context budget planning (Suggestion 4) ([b1e3239](https://github.com/special-place-administrator/symforge/commit/b1e3239ce622b77fb9d56bf2e7529e9ee72072cf))
* add extension denylist for admission control ([6159487](https://github.com/special-place-administrator/symforge/commit/6159487c7468fcb037ae2ed6a603eeb9c56c02b9))
* add LineEnding detection and normalization helpers (C1 prep) ([a82a727](https://github.com/special-place-administrator/symforge/commit/a82a72763a9060650553c68da33a0e2d5bd8dc95))
* add match-occurrence retrieval and watcher reconciliation health reporting ([5043a5a](https://github.com/special-place-administrator/symforge/commit/5043a5a64e74d7edc43a6f087572837ae2b7d501))
* add session recording to all 24 tools for complete context_inventory tracking ([679c7e3](https://github.com/special-place-administrator/symforge/commit/679c7e3715ba2ff0d9594c5bc39645e64f9f30c0))
* add SkippedFile struct and store integration for admission tiers ([b94aeeb](https://github.com/special-place-administrator/symforge/commit/b94aeeb8758ccce92733fefc74a97858b6ccf978))
* add word stemming to explore concept matching for inflected queries ([223356d](https://github.com/special-place-administrator/symforge/commit/223356dfd4598af8f59d7500979a29255a57356a))
* **adoption:** add hook outcome metrics ([cce4473](https://github.com/special-place-administrator/symforge/commit/cce4473e5024ade6de5f5eea2b6daef87ff38c2e))
* **adoption:** add workflow sidecar adapters ([143ac0b](https://github.com/special-place-administrator/symforge/commit/143ac0bfac5f09a978e4f85bc70c75f2028a0477))
* **adoption:** define owned workflows for hooks ([0185310](https://github.com/special-place-administrator/symforge/commit/0185310fdbae3fded168d5a4249792372f666234))
* **adoption:** steer protocol read workflows ([106cdda](https://github.com/special-place-administrator/symforge/commit/106cddaec9ecb7f0f1a82dae22cb54d95e942ff8))
* **adoption:** tighten hook routing for source workflows ([5b9426a](https://github.com/special-place-administrator/symforge/commit/5b9426a9aa3f6f02f3f27575602bb35f1b74a8f9))
* aggregate token savings across tool handlers ([25343e9](https://github.com/special-place-administrator/symforge/commit/25343e9b20774d3489ca9610955ca81aeda38e5b))
* analyze_file_impact shows clear status taxonomy (U4) ([263834f](https://github.com/special-place-administrator/symforge/commit/263834f3d8dd2a4c22911eed69a506edb7c13bd6))
* batch_edit dry_run mode (U5) ([4166196](https://github.com/special-place-administrator/symforge/commit/41661963168aced0d37c7931628c3dcf49f6b550))
* batch_rename supplemental qualified path scan with confidence classification ([e75f2d4](https://github.com/special-place-administrator/symforge/commit/e75f2d40d657ea668660d3160c884feaf396ec96))
* clean npm cache after install to reclaim disk space ([b1c4a35](https://github.com/special-place-administrator/symforge/commit/b1c4a353fc1d1985c31e363d1be22f7f4e17a440))
* **config:** add structured syntax diagnostics ([7360beb](https://github.com/special-place-administrator/symforge/commit/7360bebb290e50bc65fee0a63ef5118cdc72117c))
* convention-aware concept enrichment in explore ([fec34d2](https://github.com/special-place-administrator/symforge/commit/fec34d21a3f06b6ba491de94399814166ef7abea))
* conventions detection, edit planning, investigation mode (Suggestions 3, 8, 9) ([aebf288](https://github.com/special-place-administrator/symforge/commit/aebf28899278be7554f02200ea124ab269e49232))
* daemon fallback, callee dedup, token budget, search defaults ([d13e76b](https://github.com/special-place-administrator/symforge/commit/d13e76b77308b16d42bf721400f10ef6215cc896))
* derive fallback explore clusters ([2173acb](https://github.com/special-place-administrator/symforge/commit/2173acbe9da35ae966b7e25ac78706117335fcc6))
* **edit:** add dry_run to replace_symbol_body, insert_symbol, delete_symbol, edit_within_symbol ([1f401d8](https://github.com/special-place-administrator/symforge/commit/1f401d82444bf19bd86746b2346b8aa3082f9880))
* **edit:** track item byte ranges on symbols ([da3294c](https://github.com/special-place-administrator/symforge/commit/da3294c623589382bfa8dd2311944d868a6804e7))
* enrich explore with manifest dependencies for derive-only crates ([85005e2](https://github.com/special-place-administrator/symforge/commit/85005e267b04cb3e69d5cd466dd29320ed010036))
* explore filters noise by default (U1) ([f14b702](https://github.com/special-place-administrator/symforge/commit/f14b702b0a68ba6c88b5c96327cbdf5d701e5d72))
* **find_dependents:** show symbol names in mermaid and dot edge labels ([e358b77](https://github.com/special-place-administrator/symforge/commit/e358b77697162cd859fd41f72a301ee23f64d5f3))
* get_file_content mode enum for clearer API (U10) ([244be75](https://github.com/special-place-administrator/symforge/commit/244be753b08275b80f3bd1d8a11214a74f642f03))
* **get_repo_map:** paginate detail=full output with max_files parameter ([8c15c5d](https://github.com/special-place-administrator/symforge/commit/8c15c5d2bc55768123a754fa6a74c23bb9b6c131))
* git churn in ranking, expanded guidance blocks, improved tool descriptions ([4cf1e6e](https://github.com/special-place-administrator/symforge/commit/4cf1e6e782d79e52554c23aae98590fb5a60feb5))
* health shows partial parse file paths (U8) ([8560114](https://github.com/special-place-administrator/symforge/commit/856011485f82605d41e93651748bf64db1486c91))
* **health:** list failed files with error messages in health report ([7306089](https://github.com/special-place-administrator/symforge/commit/73060890c96058223dd04dffd91b06087fb4dd1a))
* implement admission gate with tiered file classification ([9e69e23](https://github.com/special-place-administrator/symforge/commit/9e69e238f50b3364545fa3844cbb5b03ae7ad925))
* improve error context on failures (Suggestion 7) ([8169a6e](https://github.com/special-place-administrator/symforge/commit/8169a6e2ed0c1a7d212e865456ecabf29018dfed))
* improve init trust detection and query routing ([82b433a](https://github.com/special-place-administrator/symforge/commit/82b433ad6f104437ae9e165d71481c42a58c1b43))
* **index:** Sprint 0 — index freshness guarantee via mtime tracking ([29d60d6](https://github.com/special-place-administrator/symforge/commit/29d60d6fe0e83f3c79856c38796bc02c62f62bea))
* **init:** add alwaysAllow to Claude MCP entry and expand CLAUDE.md guidance ([4ee5f53](https://github.com/special-place-administrator/symforge/commit/4ee5f535546e829850c6136b5785bd56b23c7732))
* **init:** harden client guidance rollout ([f30667c](https://github.com/special-place-administrator/symforge/commit/f30667ce885ba5040a4a40751b7401080fad8977))
* **json:** add JSONC comment stripping for tsconfig.json support ([c3c208f](https://github.com/special-place-administrator/symforge/commit/c3c208fb496449efe2cd14a7ee82562bd4088df9))
* lenient vec deserializer, semantic search ranking, Kilo Code init, SymForge rename plan ([c048274](https://github.com/special-place-administrator/symforge/commit/c04827422bb02a04ff4222864b0c09ff014ca70d))
* per-tool call counters in health output (U9) ([d41bfb5](https://github.com/special-place-administrator/symforge/commit/d41bfb5730d07b2b0271ee1947eec0306f07375c))
* per-tool token efficiency tracking (Suggestion 10) ([a588365](https://github.com/special-place-administrator/symforge/commit/a5883651c7bc384b431e7964bd3f0e1e04a4682c))
* rename Tokenizor → SymForge ([6366cd0](https://github.com/special-place-administrator/symforge/commit/6366cd0c7f51bc496cceb6ae255e22d95f109183))
* richer verbosity=signature includes visibility and return type (U6) ([eef2926](https://github.com/special-place-administrator/symforge/commit/eef2926f057e3020200bb13cc1dd47b9ee9bf76e))
* RTK adoption milestone — symbol disambiguation tests, hook diagnostics, docs links ([9bc3ead](https://github.com/special-place-administrator/symforge/commit/9bc3ead5c49813998a9987b3e2066398313d48db))
* search_symbols browse mode without query (U2) ([3326342](https://github.com/special-place-administrator/symforge/commit/33263428425acd01a9cfba460d96d0b5534257b5))
* **search_text:** annotate which term matched in OR-term searches ([e53a7f7](https://github.com/special-place-administrator/symforge/commit/e53a7f748e55afe0983d4710b6375edc01058397))
* session context tracking + context_inventory tool (Suggestion 6) ([40c8de5](https://github.com/special-place-administrator/symforge/commit/40c8de54c8e0de9e78b6c6cd3cdc03950e4d21ce))
* show Tier 2 tags and Tier 3 footer in repo_map ([05d23eb](https://github.com/special-place-administrator/symforge/commit/05d23eb7b23c06c607e6adacac00ae7edbb2c7dc))
* Sprint 14 — trust fixes + tiered admission control ([b7a9296](https://github.com/special-place-administrator/symforge/commit/b7a92963b3f9c55be08e73e04eba6bd70901b1bf))
* strip leading articles from ask queries and show original when transformed ([daea07b](https://github.com/special-place-administrator/symforge/commit/daea07b06f6cc39f6e1b93a540a612978b2e41ce))
* surface convention-enrichment annotation in explore output ([baed689](https://github.com/special-place-administrator/symforge/commit/baed689f3674ef5e2c4f4bb0a069a8553c6d8a48))
* tree-sitter partial-parse diagnostics and AST-based diff_symbols ([0b5f91c](https://github.com/special-place-administrator/symforge/commit/0b5f91cf6e2dd748558fbe827216a7060a575024))
* trust-calibrate SymForge release ([b585660](https://github.com/special-place-administrator/symforge/commit/b585660b707f2a3f32b8e2b64ab6bdb807f3753e))
* update init templates with new tools and guidance rules ([be7d687](https://github.com/special-place-administrator/symforge/commit/be7d687464f9d89a465e8a104904f18aa065c17d))
* wire admission gate into discovery walk ([51c73f7](https://github.com/special-place-administrator/symforge/commit/51c73f7b125d13a88179d9e1e2cf535e28839888))
* workflow recipe prompts + 3 new prompts (Suggestion 5) ([cb6ccdc](https://github.com/special-place-administrator/symforge/commit/cb6ccdccfeab232f6e529f8553da5df4db28b4ae))


### Bug Fixes

* 26 bug fixes across parsers, protocol, indexing, sidecar, and npm ([b2abebc](https://github.com/special-place-administrator/symforge/commit/b2abebc4710580cdb62fe984809c4ddc949cd8a6))
* 4 display/UX improvements in search, outline, repo_map, and get_symbol ([b3a449c](https://github.com/special-place-administrator/symforge/commit/b3a449c81a0802070b035cc41f8e44b46ad50a50))
* add exe/dll/so/dylib/class to denylist (C2-lite) ([14d0459](https://github.com/special-place-administrator/symforge/commit/14d04593df00b7cbc92643aeb5c7109026a045cb))
* add missing estimate=true handler to get_file_content ([72cd834](https://github.com/special-place-administrator/symforge/commit/72cd834b87ec852d7967557a66869e716c6ab2ff))
* add missing gitignore/noise_class field initializers across codebase ([c8088f9](https://github.com/special-place-administrator/symforge/commit/c8088f9f0953b004e015c2a707db89dae3597ced))
* add missing sibling_limit/overflow fields to initializers ([b25f4a5](https://github.com/special-place-administrator/symforge/commit/b25f4a5a34a007ad9a56757cd1a62ce7c9f92157))
* add NOT-for tips to 5 tool descriptions missing them ([14a8fad](https://github.com/special-place-administrator/symforge/commit/14a8fad0de46c1b3aa35711a8bbda3f8efee2c94))
* add panic hook to clean up sidecar port files on crash ([6758696](https://github.com/special-place-administrator/symforge/commit/6758696a02d052d6646721629a51c67ee8978f93))
* address all actionable feedback from 3 external code reviews ([61d2757](https://github.com/special-place-administrator/symforge/commit/61d2757a8b9bbc425b73eec512dc75c470be630d))
* around_symbol returns full indexed symbol span (B2) ([3b06c2a](https://github.com/special-place-administrator/symforge/commit/3b06c2a735ad3edd0ac691851a944d66797b06f9))
* batch schema parity + find_references supplemental text fallback ([dffb8b8](https://github.com/special-place-administrator/symforge/commit/dffb8b8276da05dd927b5b3530843ce1e958aa55))
* batch_edit dry_run byte count + auto-detect regex in search_text ([29474c2](https://github.com/special-place-administrator/symforge/commit/29474c21bd33b1da6858bdbb4179eaa3ac9611a1))
* batch_edit shows ROLLED BACK message on failure (B4) ([3ab8358](https://github.com/special-place-administrator/symforge/commit/3ab83587c7bbee77bd1f1cfe1b1980066630da8f))
* batch_insert no extra blank line before function (B1) ([3409548](https://github.com/special-place-administrator/symforge/commit/34095482b8275811cb5373003e367c0b07dcfec0))
* batch_rename atomic rollback on failure, batch_edit/batch_insert best-effort with correct index state ([6b332f3](https://github.com/special-place-administrator/symforge/commit/6b332f3f18484a8e14ed35731961eac98311b18f))
* batch_rename review fixes — atomic rollback, dead code, dedup ([0a7844e](https://github.com/special-place-administrator/symforge/commit/0a7844ee1b8ce77b462f1f6a3b51b53c1ce17a22))
* break infinite reconciliation loop caused by hash-skip mtime drift ([54a03f8](https://github.com/special-place-administrator/symforge/commit/54a03f88ffc6862e5096531b1f705589994120b9))
* **build:** silence tree-sitter-scss scanner warnings ([80c69e4](https://github.com/special-place-administrator/symforge/commit/80c69e4e6765ba64ba41522952b8e8b5e02e08b8))
* **bundle:** resolve impl suggestions and dependency-aware limits ([d5bfa6a](https://github.com/special-place-administrator/symforge/commit/d5bfa6aa85e3dfd719340301e1eff01d4bb1c069))
* capture qualified calls inside Rust macro bodies, surface callees in default get_symbol_context ([048b578](https://github.com/special-place-administrator/symforge/commit/048b57840b6fd820241f011f2f8533871acb7bed))
* **ci:** enforce conventional commits and verify main pushes ([5ec0b78](https://github.com/special-place-administrator/symforge/commit/5ec0b789af1012550db40128c9e501635e14de0a))
* **ci:** force Node 24 for GitHub Actions runtime ([98b666a](https://github.com/special-place-administrator/symforge/commit/98b666afe6a2157ec85b80a1c91cfa812247cfbd))
* **ci:** make npm publish idempotent ([bdddc47](https://github.com/special-place-administrator/symforge/commit/bdddc47bf1558be1f5068e0b6a25dcfa4a9f7aab))
* **ci:** tolerate force-pushed conventional commit ranges ([8a70ffa](https://github.com/special-place-administrator/symforge/commit/8a70ffaa8cd3e401b0f19563c59ac99cf08a9290))
* **ci:** use cargo check for workflow verification ([5c6a13b](https://github.com/special-place-administrator/symforge/commit/5c6a13b5cea9be1efc4df14fbbda5b21072df338))
* code review feedback — tests and safety fixes ([c2454ea](https://github.com/special-place-administrator/symforge/commit/c2454ea2bbd1ec0c2f2acb357bd9f158fd101584))
* codex audit — uncommitted symbol diff, daemon tool dispatch, lenient vec deserialization ([26f2528](https://github.com/special-place-administrator/symforge/commit/26f2528d34f6057621f12e828ae1171269966618))
* complete audit remediation — language tests, deferred fixes, dedup ([c04e849](https://github.com/special-place-administrator/symforge/commit/c04e84968e406e1662b5f36fa7df2ae923ab15fe))
* complete parking_lot::RwLock migration across live_index and protocol ([c48d865](https://github.com/special-place-administrator/symforge/commit/c48d865c2e9c717b89da9d446a51f326af5d3052))
* comprehensive codebase audit — 18 bug fixes across parsers, core engine, and protocol ([3b0cd44](https://github.com/special-place-administrator/symforge/commit/3b0cd442841748ebb30e05d2b23d13b57246ee5e))
* CSS @layer/[@container](https://github.com/container) extraction — use generic at_rule node kind ([97fc47f](https://github.com/special-place-administrator/symforge/commit/97fc47fd201c89888231e21e4f665d919c73b3fc))
* daemon lifecycle hardening — stale lock detection, fast-fail proxy, cleanup (DL1-DL4) ([8350d7e](https://github.com/special-place-administrator/symforge/commit/8350d7e3b5de2bb16d85d69a817ca459fb43e829))
* daemon proxy deadlock under concurrent tool calls + request governor ([541dd68](https://github.com/special-place-administrator/symforge/commit/541dd688e9956d75818733740764320513e9c8ab))
* **dependents:** filter false positives from non-pub symbol name collisions ([0bf3c77](https://github.com/special-place-administrator/symforge/commit/0bf3c77b1d41ea7ba383d18b83029ba15f0855a6))
* **diff_symbols:** show omission note in compact mode when files have no symbol changes ([c6eade8](https://github.com/special-place-administrator/symforge/commit/c6eade8fc0770c042c26b9a0b258a7b619537e21))
* **diff_symbols:** skip type keywords in C# const declarations ([00049d2](https://github.com/special-place-administrator/symforge/commit/00049d264058dafbbbb2ab72816cdfc8dd608164))
* emit strict MCP array schemas for optional list params ([3519470](https://github.com/special-place-administrator/symforge/commit/3519470c2cafc36cd1d4c7e9b4455b8f3020623f))
* explore depth=2 shows symbol-level callers, get_symbol uses tier disambiguation ([9a22035](https://github.com/special-place-administrator/symforge/commit/9a22035872fb0ad58026a9dc50d66f0440e98f4b))
* explore depth=2 shows symbol-level callers, get_symbol uses tier… ([4c1f588](https://github.com/special-place-administrator/symforge/commit/4c1f588fc1bd7282f74251eadb587913f89658a2))
* find_dependents resolves workspace crate paths ([418652a](https://github.com/special-place-administrator/symforge/commit/418652a42bd3e1443602cb87cd1eed2d7e4c0574))
* find_dependents resolves workspace crate paths (B4) ([f02819d](https://github.com/special-place-administrator/symforge/commit/f02819db942530bcbb974fe946d05224bb953ab6)), closes [#89](https://github.com/special-place-administrator/symforge/issues/89)
* find_dependents_for_file catches qualified calls without imports ([8e1fd7d](https://github.com/special-place-administrator/symforge/commit/8e1fd7d442c74fc20a5fa1bd6bbd69a295d42cc9))
* **find_references:** explain why classes/structs have no implementations ([7566e2a](https://github.com/special-place-administrator/symforge/commit/7566e2a3bc9a928d55b6266307738029d63487e9))
* **get_file_content:** explain why zero-symbol files have no matches ([d4420f8](https://github.com/special-place-administrator/symforge/commit/d4420f8df45c949f6bc3be1731eca17fe620c7db))
* get_file_context sections filter masked by 800-byte hook budget ([5ff4c9e](https://github.com/special-place-administrator/symforge/commit/5ff4c9e3031e099d7321c5b906ba3109f031e3f7))
* **get_symbol_context:** auto-resolve path and show empty-references message ([8b4caf5](https://github.com/special-place-administrator/symforge/commit/8b4caf5b49e6ac402744b23eddd1926762421b62))
* Go method names, SCSS $variable extraction, language filter completeness ([4156d41](https://github.com/special-place-administrator/symforge/commit/4156d41d24af8739494482ea4ba868a69fec747d))
* handle SIGTERM for daemon graceful shutdown (C5) ([3faef1f](https://github.com/special-place-administrator/symforge/commit/3faef1f772ef679f137229cc7fc9d47891c132f6))
* improve ask and edit tool ergonomics ([6ad6a33](https://github.com/special-place-administrator/symforge/commit/6ad6a33cd7eb47c3236a330c9703ec1962565e2a))
* improve reconciliation logging to diagnose stale-file loops ([cff17ed](https://github.com/special-place-administrator/symforge/commit/cff17edd4fac7250275654b90fba7c88709317ea))
* index safety hardening and tool output correctness ([c952759](https://github.com/special-place-administrator/symforge/commit/c952759567b0a1e7a2de4cd56ccb0576eaa792a8))
* index safety hardening and tool output correctness ([59720c5](https://github.com/special-place-administrator/symforge/commit/59720c5fc9e48eccb2fc41d291a804b0a69cbd55))
* **init:** canonicalize SymForge Codex guidance and allowlists ([7680757](https://github.com/special-place-administrator/symforge/commit/76807570e24995dfc05ad6df022cbd1fbab25bfa))
* investigation_suggest no longer reports empty state when session has activity ([fb85a8e](https://github.com/special-place-administrator/symforge/commit/fb85a8e5163ca9ce81ecbe777fd9bc57cad63d61))
* **kilo:** trigger release for strict-provider compatibility ([a852955](https://github.com/special-place-administrator/symforge/commit/a852955707cc9da1133f9a872d8d7b3b955988e7))
* lenient SingleEdit deserialization — accept shorthand DSL strings ([d61fd79](https://github.com/special-place-administrator/symforge/commit/d61fd7924117c7a2eee7ee703c4f1a875abc1ae1))
* make SymForge MCP schemas compatible with strict OpenAI clients ([aaa42f2](https://github.com/special-place-administrator/symforge/commit/aaa42f2aa6cb17af2a7d149abd5d0483f8086513))
* new tools broken in daemon mode — missing proxy_tool_call ([cdde2a9](https://github.com/special-place-administrator/symforge/commit/cdde2a977fc0a78622c14c5227585271201bb926))
* non-ASCII panic in doc scanning and deterministic circuit-breaker (CR1, CR2) ([1e52aaf](https://github.com/special-place-administrator/symforge/commit/1e52aaf7468d425fac21371398a631a93d6c5bfe))
* normalize exact get_file_content paths and backfill mtime_secs in integration fixtures ([fb398b1](https://github.com/special-place-administrator/symforge/commit/fb398b1dcbfdc59055fea328e995bdb1d9ba114c))
* **npm:** keep global auto-init out of workspaces ([1626dfa](https://github.com/special-place-administrator/symforge/commit/1626dfa89a6da5a9e14b0107df3eec7a0b325c61))
* **npm:** persist wrapper install metadata ([eeac029](https://github.com/special-place-administrator/symforge/commit/eeac0298ef08253fdf70042ba5d2f78f142faea2))
* pin CI/release workflows to Rust 1.94.0 matching rust-toolchain.toml ([41d23ab](https://github.com/special-place-administrator/symforge/commit/41d23ab3fd83205773f9289cf95cd142fd2cb1b9))
* pin Rust toolchain to 1.94.0 via rust-toolchain.toml ([fed0e20](https://github.com/special-place-administrator/symforge/commit/fed0e20560de0356cb86bf5dc9319af2867e770c))
* prevent async runtime starvation under concurrent subagent load ([74f1d54](https://github.com/special-place-administrator/symforge/commit/74f1d54f0f26dba97a619fb5b69e645c1d702034))
* prevent async runtime starvation under concurrent subagent load ([2ed134a](https://github.com/special-place-administrator/symforge/commit/2ed134aa34a82f258eb37be4121c341272cc85d6))
* prevent non-ASCII panic in find_qualified_usages (batch_rename crash) ([8555d0c](https://github.com/special-place-administrator/symforge/commit/8555d0ce0b3ed39acf7d170c0878d4e94267a2ef))
* qualified Rust caller resolution + context_inventory daemon proxy ([175b53e](https://github.com/special-place-administrator/symforge/commit/175b53edef61b7541310a430f87acffb08eea563))
* reindex from disk after writes, not from in-memory buffer ([d605498](https://github.com/special-place-administrator/symforge/commit/d6054988db18ad6cf82e3a82cca2c054a1c5f52b))
* **release:** add noncommercial licensing and kill-all npm updates ([17354c6](https://github.com/special-place-administrator/symforge/commit/17354c6adba9e75a09bc3929b753881552ec929a))
* reliability improvements for what_changed, ask routing, health detail, and startup test ([ec8b0a6](https://github.com/special-place-administrator/symforge/commit/ec8b0a6cc02a6a2bcc925e14e1239c27bc32edd2))
* reliability improvements for what_changed, ask, health, and startup ([181e6fa](https://github.com/special-place-administrator/symforge/commit/181e6fae3ef8cf48f2af62aff850fcef7aad2b53))
* remediate reviewer feedback from external codebase testing ([80303a9](https://github.com/special-place-administrator/symforge/commit/80303a9a9558d05ad281740552fdc95b349270f3))
* remove stale args from for_current_code_search() and suppress unused variable warning ([9652e53](https://github.com/special-place-administrator/symforge/commit/9652e53ca1c4a22d1968ba8f552191e830b47386))
* replace std::sync::Mutex with parking_lot::Mutex to prevent poison cascades ([04651d0](https://github.com/special-place-administrator/symforge/commit/04651d09f5fccbad4e4ee267b2cf4c2ee953ea44))
* resolve 16 bugs across mtime propagation, line indexing, correctness, and concurrency ([8cfda64](https://github.com/special-place-administrator/symforge/commit/8cfda649bf2bd0a017fa72643bce088f817cd1bc))
* resolve 4 bugs from code review ([31b9a0c](https://github.com/special-place-administrator/symforge/commit/31b9a0c78b5576262c74946adaf00aad8262ebcb))
* resolve 5 tool bugs from hands-on review ([6d11014](https://github.com/special-place-administrator/symforge/commit/6d1101448f993946699028e26ecf8852f81073be))
* resolve all clippy warnings and add SAFETY comments ([b687aa4](https://github.com/special-place-administrator/symforge/commit/b687aa45d5e83d3562cad64dd90a29aae8a45f62))
* restore missing [[package]] header in Cargo.lock after rebase conflict resolution ([67d9327](https://github.com/special-place-administrator/symforge/commit/67d932778c02a9899ffec904560868927604d968))
* revert worker_threads override — spawn_blocking handles concurrency ([a5d5d4e](https://github.com/special-place-administrator/symforge/commit/a5d5d4e77dfd2d438a42ef2161fd1c7111584abd))
* review feedback — Q3 robust name extraction, Q6 UTF-8 safe truncation ([41e17d2](https://github.com/special-place-administrator/symforge/commit/41e17d23a4b4ce9e89d9fdfbceb5ba089a9880a0))
* rewrite open_project_session with double-checked locking (C6) ([b04b0d0](https://github.com/special-place-administrator/symforge/commit/b04b0d099fb035ca1bac9c76c49d542cae1d8102))
* saturate token-estimate casts, harden unwrap, fix cargo fmt ([9b76caa](https://github.com/special-place-administrator/symforge/commit/9b76caa22b90e87f44490caa54ceb4f17e99a22d))
* scope query heuristics and route confidence ([df290bc](https://github.com/special-place-administrator/symforge/commit/df290bc0230746c17da1424acb215f8ed57cf360))
* security patches, parser improvements, parallelism fixes, and review follow-ups ([2b1d5cb](https://github.com/special-place-administrator/symforge/commit/2b1d5cbafed5100ea833d0f4b41da41b1d87cb27))
* show_line_numbers works with around_symbol and around_match (B3) ([4befe8a](https://github.com/special-place-administrator/symforge/commit/4befe8a8f8e734e722088632c23ac81489bf42ce))
* sidecar reliability + reviewer feedback remediation ([8b41990](https://github.com/special-place-administrator/symforge/commit/8b419904451053df06d82f06ba7921f435395af0))
* surface tool panics as immediate error responses instead of stalls ([31ae935](https://github.com/special-place-administrator/symforge/commit/31ae935642876711383897ba3b779ea4c2dc7b52))
* Swift enum/extension/protocol detection and Angular template robustness ([af34df2](https://github.com/special-place-administrator/symforge/commit/af34df266b7cb34ba4dbd24853b585554bba7308))
* symbol kind filter accepts semantic aliases (variable, function, etc.) ([2e80fb5](https://github.com/special-place-administrator/symforge/commit/2e80fb5cd96b441e256e4a7c7afb5fad20fbbfbe))
* **tests:** remove unused unix import in edit tests ([919aff6](https://github.com/special-place-administrator/symforge/commit/919aff668a88636a000c10b9f2ac1c4e3a01aba8))
* **test:** update assertion for changed zero-symbol message ([90a5722](https://github.com/special-place-administrator/symforge/commit/90a57229f697bfc541adc4d58ea35f1f2dc53295))
* thread LineEnding through all edit helpers for CRLF preservation (C1) ([dda40b4](https://github.com/special-place-administrator/symforge/commit/dda40b4c0c8a99259a93af4c9ff65bb696e9e337))
* tighten query and format heuristics ([5806f1a](https://github.com/special-place-administrator/symforge/commit/5806f1a89370e84b24ced44157c81cde8b04684a))
* **trust:** calibrate temporal signals and health output ([e2fafbe](https://github.com/special-place-administrator/symforge/commit/e2fafbea393f55fde6e2b22d499c1ad3f0d96b3c))
* **trust:** tighten discovery and context signals ([0c0fbe7](https://github.com/special-place-administrator/symforge/commit/0c0fbe72e4c2f2318654be1944abc500311e14df))
* update 5 stale test assertions to match improved error messages ([4ebb8b5](https://github.com/special-place-administrator/symforge/commit/4ebb8b56a09b538bfcc171dfdee07a35576ceb90))
* update installer test assertion for execFileSyncFn version check ([f6ed05d](https://github.com/special-place-administrator/symforge/commit/f6ed05dd601105a4a3249cf2844b4da91210c560))
* update rollback tests for tempfile-based atomic writes ([548c2bb](https://github.com/special-place-administrator/symforge/commit/548c2bbede27be2a233fe35a2d7f6b8aa0aee45b))
* use unique temp files in atomic_write_file (C3) ([dddcb16](https://github.com/special-place-administrator/symforge/commit/dddcb16eb85dc294354691e9fc470adbca5ce9bd))
* validate splice overlap in batch_rename (C4) ([0c80b74](https://github.com/special-place-administrator/symforge/commit/0c80b74903261a09837a7038998bf3d61898d274))
* watcher recv_timeout blocks tokio worker — use try_recv + async sleep ([a4b7d34](https://github.com/special-place-administrator/symforge/commit/a4b7d34db100eac9528325f6f3bdbdd58827d54d))
* wave 1 audit remediation — 12 safety and correctness fixes ([b02bd12](https://github.com/special-place-administrator/symforge/commit/b02bd1203ba78ee404e204dda80ae54328ba3642))
* wave 2 audit remediation — 10 reliability and consistency fixes ([a293819](https://github.com/special-place-administrator/symforge/commit/a2938196992b09c8ddb2a0fc40a732ff499627e0))
* wave 3 audit remediation — polish, docs, and remaining fixes ([c7c2ba8](https://github.com/special-place-administrator/symforge/commit/c7c2ba8f6129565f16a3346026ae35606f8f60f5))
* widen common-name warning in find_references to trigger on ref c… ([32b22b4](https://github.com/special-place-administrator/symforge/commit/32b22b432d54e1a02fced916ebfbdb08d21b8c1a))
* widen common-name warning in find_references to trigger on ref count alone ([2c3cc4b](https://github.com/special-place-administrator/symforge/commit/2c3cc4b472d1df4645b3008d32451ffe1a104082))
* wire session tracking into tool handlers + InsertTarget string shorthand ([5c7feb3](https://github.com/special-place-administrator/symforge/commit/5c7feb3cefed0ea9af8980a5622d82532d88e7b5))
* wrap daemon sidecar handlers with governor + spawn_blocking ([d665e41](https://github.com/special-place-administrator/symforge/commit/d665e415a5f889229ef7c5dc8a18a4c9cadc36bd))
* wrap env var manipulation in unsafe blocks for Rust 2024 edition compliance ([c363499](https://github.com/special-place-administrator/symforge/commit/c3634999e2c91fcbc57a2fb92decc5f6a217a77f))
* wrap repair_file_indices in catch_unwind to prevent double-panic abort ([e2d2e97](https://github.com/special-place-administrator/symforge/commit/e2d2e976f4bef08ca678ad5e2a2142f5f5c48f2a))

## [6.3.0](https://github.com/special-place-administrator/symforge/compare/v6.2.0...v6.3.0) (2026-04-03)


### Features

* enrich explore with manifest dependencies for derive-only crates ([85005e2](https://github.com/special-place-administrator/symforge/commit/85005e267b04cb3e69d5cd466dd29320ed010036))

## [6.2.0](https://github.com/special-place-administrator/symforge/compare/v6.1.0...v6.2.0) (2026-04-03)


### Features

* surface convention-enrichment annotation in explore output ([baed689](https://github.com/special-place-administrator/symforge/commit/baed689f3674ef5e2c4f4bb0a069a8553c6d8a48))

## [6.1.0](https://github.com/special-place-administrator/symforge/compare/v6.0.6...v6.1.0) (2026-04-03)


### Features

* add session recording to all 24 tools for complete context_inventory tracking ([679c7e3](https://github.com/special-place-administrator/symforge/commit/679c7e3715ba2ff0d9594c5bc39645e64f9f30c0))
* add word stemming to explore concept matching for inflected queries ([223356d](https://github.com/special-place-administrator/symforge/commit/223356dfd4598af8f59d7500979a29255a57356a))
* convention-aware concept enrichment in explore ([fec34d2](https://github.com/special-place-administrator/symforge/commit/fec34d21a3f06b6ba491de94399814166ef7abea))
* strip leading articles from ask queries and show original when transformed ([daea07b](https://github.com/special-place-administrator/symforge/commit/daea07b06f6cc39f6e1b93a540a612978b2e41ce))
* tree-sitter partial-parse diagnostics and AST-based diff_symbols ([0b5f91c](https://github.com/special-place-administrator/symforge/commit/0b5f91cf6e2dd748558fbe827216a7060a575024))


### Bug Fixes

* investigation_suggest no longer reports empty state when session has activity ([fb85a8e](https://github.com/special-place-administrator/symforge/commit/fb85a8e5163ca9ce81ecbe777fd9bc57cad63d61))

## [6.0.6](https://github.com/special-place-administrator/symforge/compare/v6.0.5...v6.0.6) (2026-04-03)


### Bug Fixes

* capture qualified calls inside Rust macro bodies, surface callees in default get_symbol_context ([048b578](https://github.com/special-place-administrator/symforge/commit/048b57840b6fd820241f011f2f8533871acb7bed))

## [6.0.5](https://github.com/special-place-administrator/symforge/compare/v6.0.4...v6.0.5) (2026-04-03)


### Bug Fixes

* saturate token-estimate casts, harden unwrap, fix cargo fmt ([9b76caa](https://github.com/special-place-administrator/symforge/commit/9b76caa22b90e87f44490caa54ceb4f17e99a22d))

## [6.0.4](https://github.com/special-place-administrator/symforge/compare/v6.0.3...v6.0.4) (2026-04-02)


### Bug Fixes

* scope query heuristics and route confidence ([df290bc](https://github.com/special-place-administrator/symforge/commit/df290bc0230746c17da1424acb215f8ed57cf360))
* tighten query and format heuristics ([5806f1a](https://github.com/special-place-administrator/symforge/commit/5806f1a89370e84b24ced44157c81cde8b04684a))

## [6.0.3](https://github.com/special-place-administrator/symforge/compare/v6.0.2...v6.0.3) (2026-04-02)


### Bug Fixes

* resolve all clippy warnings and add SAFETY comments ([b687aa4](https://github.com/special-place-administrator/symforge/commit/b687aa45d5e83d3562cad64dd90a29aae8a45f62))

## [6.0.2](https://github.com/special-place-administrator/symforge/compare/v6.0.1...v6.0.2) (2026-04-02)


### Bug Fixes

* reliability improvements for what_changed, ask routing, health detail, and startup test ([ec8b0a6](https://github.com/special-place-administrator/symforge/commit/ec8b0a6cc02a6a2bcc925e14e1239c27bc32edd2))
* reliability improvements for what_changed, ask, health, and startup ([181e6fa](https://github.com/special-place-administrator/symforge/commit/181e6fae3ef8cf48f2af62aff850fcef7aad2b53))

## [6.0.1](https://github.com/special-place-administrator/symforge/compare/v6.0.0...v6.0.1) (2026-04-02)


### Bug Fixes

* improve ask and edit tool ergonomics ([6ad6a33](https://github.com/special-place-administrator/symforge/commit/6ad6a33cd7eb47c3236a330c9703ec1962565e2a))

## [6.0.0](https://github.com/special-place-administrator/symforge/compare/v5.1.2...v6.0.0) (2026-04-02)


### ⚠ BREAKING CHANGES

* ships a broad trust-calibration pass across sidecar hints, read/query outputs, edit safety signaling, transactional batch operations, and harness init guidance deduplication.
* Line numbers in search_symbols, get_symbol_context, trace_symbol, inspect_match, and sidecar endpoints shift from 0-indexed to 1-indexed. Clients parsing these outputs numerically must account for the +1 change.
* rename Tokenizor → SymForge

### Features

* **01-01:** implement kind-tier disambiguation in resolve_symbol_selector ([2e11ac4](https://github.com/special-place-administrator/symforge/commit/2e11ac4985e690e034da2982fcf3b900d734d30b))
* **02-01:** hook diagnostics — verbose mode, port-missing vs stale, one-time hint ([4547428](https://github.com/special-place-administrator/symforge/commit/4547428aeb984e727947ea94a3f0e40451060216))
* 4 UX improvements from external review feedback (Wave 1) ([430a86a](https://github.com/special-place-administrator/symforge/commit/430a86a4fad65c9725f21037d070349e165f8cee))
* 4 UX improvements from external review feedback (Wave 2) ([0e773e6](https://github.com/special-place-administrator/symforge/commit/0e773e603ee51178d8cc1e36a851ada55c26e9f6))
* add 'ask' smart query tool + token metrics (Suggestions 2 & 10) ([291f544](https://github.com/special-place-administrator/symforge/commit/291f5448e59f7eba497e0dd732489a9eb0d25487))
* add 'summary' verbosity level with heuristic summaries (Suggestion 1) ([90cda29](https://github.com/special-place-administrator/symforge/commit/90cda292fda858c4460dd37c7ec3b48ef79fc65b))
* add AdmissionTier enum and size threshold constants ([48cc242](https://github.com/special-place-administrator/symforge/commit/48cc242852a06b463119757408b911b41efcf493))
* add binary content sniff with NUL, UTF-8, and control-byte heuristics ([e7bd071](https://github.com/special-place-administrator/symforge/commit/e7bd0713957a611e0fabd42f3f6c0e68b042782f))
* add estimate field to all read tool inputs + fix dry_run deserialization bug ([537fa16](https://github.com/special-place-administrator/symforge/commit/537fa165c33f403ce5b828c26c164e921792c9e5))
* add estimate parameter for context budget planning (Suggestion 4) ([b1e3239](https://github.com/special-place-administrator/symforge/commit/b1e3239ce622b77fb9d56bf2e7529e9ee72072cf))
* add extension denylist for admission control ([6159487](https://github.com/special-place-administrator/symforge/commit/6159487c7468fcb037ae2ed6a603eeb9c56c02b9))
* add first-class config file indexing and gated edit support for JSON/TOML/YAML/Markdown/.env ([4bbac75](https://github.com/special-place-administrator/symforge/commit/4bbac7599509e62fbd4bc94551eddc277fc8d68f))
* add frontend asset parsing (HTML, CSS, SCSS) ([a91b625](https://github.com/special-place-administrator/symforge/commit/a91b625739c997da8b0a1e5f8cf41b46979aeb65))
* add Html, Css, Scss to LanguageId with extension mapping ([283c592](https://github.com/special-place-administrator/symforge/commit/283c59214990c6f316247830c271d868be86a701))
* add LineEnding detection and normalization helpers (C1 prep) ([a82a727](https://github.com/special-place-administrator/symforge/commit/a82a72763a9060650553c68da33a0e2d5bd8dc95))
* add match-occurrence retrieval and watcher reconciliation health reporting ([5043a5a](https://github.com/special-place-administrator/symforge/commit/5043a5a64e74d7edc43a6f087572837ae2b7d501))
* add SkippedFile struct and store integration for admission tiers ([b94aeeb](https://github.com/special-place-administrator/symforge/commit/b94aeeb8758ccce92733fefc74a97858b6ccf978))
* add tree-sitter-html, tree-sitter-css, tree-sitter-scss dependencies ([3be5ee3](https://github.com/special-place-administrator/symforge/commit/3be5ee3dd9544cd9ff03e8d5a3dfe579764547bb))
* add unified edit_capability_for_language, rename check_edit_capability ([1742a17](https://github.com/special-place-administrator/symforge/commit/1742a1744842f376c611a7ab8b5cd24e7d214803))
* **adoption:** add hook outcome metrics ([cce4473](https://github.com/special-place-administrator/symforge/commit/cce4473e5024ade6de5f5eea2b6daef87ff38c2e))
* **adoption:** add workflow sidecar adapters ([143ac0b](https://github.com/special-place-administrator/symforge/commit/143ac0bfac5f09a978e4f85bc70c75f2028a0477))
* **adoption:** define owned workflows for hooks ([0185310](https://github.com/special-place-administrator/symforge/commit/0185310fdbae3fded168d5a4249792372f666234))
* **adoption:** steer protocol read workflows ([106cdda](https://github.com/special-place-administrator/symforge/commit/106cddaec9ecb7f0f1a82dae22cb54d95e942ff8))
* **adoption:** tighten hook routing for source workflows ([5b9426a](https://github.com/special-place-administrator/symforge/commit/5b9426a9aa3f6f02f3f27575602bb35f1b74a8f9))
* aggregate token savings across tool handlers ([25343e9](https://github.com/special-place-administrator/symforge/commit/25343e9b20774d3489ca9610955ca81aeda38e5b))
* analyze_file_impact shows clear status taxonomy (U4) ([263834f](https://github.com/special-place-administrator/symforge/commit/263834f3d8dd2a4c22911eed69a506edb7c13bd6))
* batch_edit dry_run mode (U5) ([4166196](https://github.com/special-place-administrator/symforge/commit/41661963168aced0d37c7931628c3dcf49f6b550))
* batch_rename supplemental qualified path scan with confidence classification ([e75f2d4](https://github.com/special-place-administrator/symforge/commit/e75f2d40d657ea668660d3160c884feaf396ec96))
* clean npm cache after install to reclaim disk space ([b1c4a35](https://github.com/special-place-administrator/symforge/commit/b1c4a353fc1d1985c31e363d1be22f7f4e17a440))
* **config:** add structured syntax diagnostics ([7360beb](https://github.com/special-place-administrator/symforge/commit/7360bebb290e50bc65fee0a63ef5118cdc72117c))
* conventions detection, edit planning, investigation mode (Suggestions 3, 8, 9) ([aebf288](https://github.com/special-place-administrator/symforge/commit/aebf28899278be7554f02200ea124ab269e49232))
* daemon fallback, callee dedup, token budget, search defaults ([d13e76b](https://github.com/special-place-administrator/symforge/commit/d13e76b77308b16d42bf721400f10ef6215cc896))
* derive fallback explore clusters ([2173acb](https://github.com/special-place-administrator/symforge/commit/2173acbe9da35ae966b7e25ac78706117335fcc6))
* **edit:** add dry_run to replace_symbol_body, insert_symbol, delete_symbol, edit_within_symbol ([1f401d8](https://github.com/special-place-administrator/symforge/commit/1f401d82444bf19bd86746b2346b8aa3082f9880))
* **edit:** track item byte ranges on symbols ([da3294c](https://github.com/special-place-administrator/symforge/commit/da3294c623589382bfa8dd2311944d868a6804e7))
* explore filters noise by default (U1) ([f14b702](https://github.com/special-place-administrator/symforge/commit/f14b702b0a68ba6c88b5c96327cbdf5d701e5d72))
* **find_dependents:** show symbol names in mermaid and dot edge labels ([e358b77](https://github.com/special-place-administrator/symforge/commit/e358b77697162cd859fd41f72a301ee23f64d5f3))
* get_file_content mode enum for clearer API (U10) ([244be75](https://github.com/special-place-administrator/symforge/commit/244be753b08275b80f3bd1d8a11214a74f642f03))
* **get_repo_map:** paginate detail=full output with max_files parameter ([8c15c5d](https://github.com/special-place-administrator/symforge/commit/8c15c5d2bc55768123a754fa6a74c23bb9b6c131))
* git churn in ranking, expanded guidance blocks, improved tool descriptions ([4cf1e6e](https://github.com/special-place-administrator/symforge/commit/4cf1e6e782d79e52554c23aae98590fb5a60feb5))
* health shows partial parse file paths (U8) ([8560114](https://github.com/special-place-administrator/symforge/commit/856011485f82605d41e93651748bf64db1486c91))
* **health:** list failed files with error messages in health report ([7306089](https://github.com/special-place-administrator/symforge/commit/73060890c96058223dd04dffd91b06087fb4dd1a))
* implement admission gate with tiered file classification ([9e69e23](https://github.com/special-place-administrator/symforge/commit/9e69e238f50b3364545fa3844cbb5b03ae7ad925))
* implement CSS symbol extractor with tests ([39719f4](https://github.com/special-place-administrator/symforge/commit/39719f4962657e824f9a82b9c8040be48af71cfd))
* implement HTML/Angular symbol extractor with tests ([4627b52](https://github.com/special-place-administrator/symforge/commit/4627b520009e2c8395f39593644499cae428fe75))
* implement SCSS symbol extractor with tests ([2112b1a](https://github.com/special-place-administrator/symforge/commit/2112b1a7776db40d5d63ccd12da753fba085aaa9))
* improve error context on failures (Suggestion 7) ([8169a6e](https://github.com/special-place-administrator/symforge/commit/8169a6e2ed0c1a7d212e865456ecabf29018dfed))
* improve explore relevance ranking (Q1) ([5b829ca](https://github.com/special-place-administrator/symforge/commit/5b829cab9138885daf8479b3fb3a594bc35838d5))
* improve init trust detection and query routing ([82b433a](https://github.com/special-place-administrator/symforge/commit/82b433ad6f104437ae9e165d71481c42a58c1b43))
* **index:** Sprint 0 — index freshness guarantee via mtime tracking ([29d60d6](https://github.com/special-place-administrator/symforge/commit/29d60d6fe0e83f3c79856c38796bc02c62f62bea))
* **init:** add alwaysAllow to Claude MCP entry and expand CLAUDE.md guidance ([4ee5f53](https://github.com/special-place-administrator/symforge/commit/4ee5f535546e829850c6136b5785bd56b23c7732))
* **init:** harden client guidance rollout ([f30667c](https://github.com/special-place-administrator/symforge/commit/f30667ce885ba5040a4a40751b7401080fad8977))
* **json:** add JSONC comment stripping for tsconfig.json support ([c3c208f](https://github.com/special-place-administrator/symforge/commit/c3c208fb496449efe2cd14a7ee82562bd4088df9))
* lenient vec deserializer, semantic search ranking, Kilo Code init, SymForge rename plan ([c048274](https://github.com/special-place-administrator/symforge/commit/c04827422bb02a04ff4222864b0c09ff014ca70d))
* per-tool call counters in health output (U9) ([d41bfb5](https://github.com/special-place-administrator/symforge/commit/d41bfb5730d07b2b0271ee1947eec0306f07375c))
* per-tool token efficiency tracking (Suggestion 10) ([a588365](https://github.com/special-place-administrator/symforge/commit/a5883651c7bc384b431e7964bd3f0e1e04a4682c))
* quality improvements from 3-project eval (Q1-Q6) ([8d23ff4](https://github.com/special-place-administrator/symforge/commit/8d23ff4749250d4ad85f12324280543fd8c5e403))
* quality improvements from eval feedback (Q3-Q6) ([79ac714](https://github.com/special-place-administrator/symforge/commit/79ac714eb67a2d504be76a4beec7479cfe154385))
* rename Tokenizor → SymForge ([6366cd0](https://github.com/special-place-administrator/symforge/commit/6366cd0c7f51bc496cceb6ae255e22d95f109183))
* richer verbosity=signature includes visibility and return type (U6) ([eef2926](https://github.com/special-place-administrator/symforge/commit/eef2926f057e3020200bb13cc1dd47b9ee9bf76e))
* RTK adoption milestone — symbol disambiguation tests, hook diagnostics, docs links ([9bc3ead](https://github.com/special-place-administrator/symforge/commit/9bc3ead5c49813998a9987b3e2066398313d48db))
* search_symbols browse mode without query (U2) ([3326342](https://github.com/special-place-administrator/symforge/commit/33263428425acd01a9cfba460d96d0b5534257b5))
* **search_text:** annotate which term matched in OR-term searches ([e53a7f7](https://github.com/special-place-administrator/symforge/commit/e53a7f748e55afe0983d4710b6375edc01058397))
* session context tracking + context_inventory tool (Suggestion 6) ([40c8de5](https://github.com/special-place-administrator/symforge/commit/40c8de54c8e0de9e78b6c6cd3cdc03950e4d21ce))
* show Tier 2 tags and Tier 3 footer in repo_map ([05d23eb](https://github.com/special-place-administrator/symforge/commit/05d23eb7b23c06c607e6adacac00ae7edbb2c7dc))
* Sprint 14 — trust fixes + tiered admission control ([b7a9296](https://github.com/special-place-administrator/symforge/commit/b7a92963b3f9c55be08e73e04eba6bd70901b1bf))
* trust-calibrate SymForge release ([b585660](https://github.com/special-place-administrator/symforge/commit/b585660b707f2a3f32b8e2b64ab6bdb807f3753e))
* update init templates with new tools and guidance rules ([be7d687](https://github.com/special-place-administrator/symforge/commit/be7d687464f9d89a465e8a104904f18aa065c17d))
* wire admission gate into discovery walk ([51c73f7](https://github.com/special-place-administrator/symforge/commit/51c73f7b125d13a88179d9e1e2cf535e28839888))
* wire HTML, CSS, SCSS extractors into parsing pipeline ([e740f94](https://github.com/special-place-administrator/symforge/commit/e740f947007acee5db43a321bb38152e1fed63cf))
* workflow recipe prompts + 3 new prompts (Suggestion 5) ([cb6ccdc](https://github.com/special-place-administrator/symforge/commit/cb6ccdccfeab232f6e529f8553da5df4db28b4ae))


### Bug Fixes

* 26 bug fixes across parsers, protocol, indexing, sidecar, and npm ([b2abebc](https://github.com/special-place-administrator/symforge/commit/b2abebc4710580cdb62fe984809c4ddc949cd8a6))
* 4 display/UX improvements in search, outline, repo_map, and get_symbol ([b3a449c](https://github.com/special-place-administrator/symforge/commit/b3a449c81a0802070b035cc41f8e44b46ad50a50))
* add exe/dll/so/dylib/class to denylist (C2-lite) ([14d0459](https://github.com/special-place-administrator/symforge/commit/14d04593df00b7cbc92643aeb5c7109026a045cb))
* add missing estimate=true handler to get_file_content ([72cd834](https://github.com/special-place-administrator/symforge/commit/72cd834b87ec852d7967557a66869e716c6ab2ff))
* add missing gitignore/noise_class field initializers across codebase ([c8088f9](https://github.com/special-place-administrator/symforge/commit/c8088f9f0953b004e015c2a707db89dae3597ced))
* add missing sibling_limit/overflow fields to initializers ([b25f4a5](https://github.com/special-place-administrator/symforge/commit/b25f4a5a34a007ad9a56757cd1a62ce7c9f92157))
* add NOT-for tips to 5 tool descriptions missing them ([14a8fad](https://github.com/special-place-administrator/symforge/commit/14a8fad0de46c1b3aa35711a8bbda3f8efee2c94))
* add panic hook to clean up sidecar port files on crash ([6758696](https://github.com/special-place-administrator/symforge/commit/6758696a02d052d6646721629a51c67ee8978f93))
* address all actionable feedback from 3 external code reviews ([61d2757](https://github.com/special-place-administrator/symforge/commit/61d2757a8b9bbc425b73eec512dc75c470be630d))
* around_symbol returns full indexed symbol span (B2) ([3b06c2a](https://github.com/special-place-administrator/symforge/commit/3b06c2a735ad3edd0ac691851a944d66797b06f9))
* batch schema parity + find_references supplemental text fallback ([dffb8b8](https://github.com/special-place-administrator/symforge/commit/dffb8b8276da05dd927b5b3530843ce1e958aa55))
* batch_edit dry_run byte count + auto-detect regex in search_text ([29474c2](https://github.com/special-place-administrator/symforge/commit/29474c21bd33b1da6858bdbb4179eaa3ac9611a1))
* batch_edit shows ROLLED BACK message on failure (B4) ([3ab8358](https://github.com/special-place-administrator/symforge/commit/3ab83587c7bbee77bd1f1cfe1b1980066630da8f))
* batch_insert no extra blank line before function (B1) ([3409548](https://github.com/special-place-administrator/symforge/commit/34095482b8275811cb5373003e367c0b07dcfec0))
* batch_rename atomic rollback on failure, batch_edit/batch_insert best-effort with correct index state ([6b332f3](https://github.com/special-place-administrator/symforge/commit/6b332f3f18484a8e14ed35731961eac98311b18f))
* batch_rename catches path-qualified usages ([c2243ff](https://github.com/special-place-administrator/symforge/commit/c2243ff058e0ca29848272641eed8c27eec47131))
* batch_rename catches path-qualified usages via literal scan ([2824745](https://github.com/special-place-administrator/symforge/commit/282474529928f46e3dec525470244baa3fb68873))
* batch_rename review fixes — atomic rollback, dead code, dedup ([0a7844e](https://github.com/special-place-administrator/symforge/commit/0a7844ee1b8ce77b462f1f6a3b51b53c1ce17a22))
* break infinite reconciliation loop caused by hash-skip mtime drift ([54a03f8](https://github.com/special-place-administrator/symforge/commit/54a03f88ffc6862e5096531b1f705589994120b9))
* **build:** silence tree-sitter-scss scanner warnings ([80c69e4](https://github.com/special-place-administrator/symforge/commit/80c69e4e6765ba64ba41522952b8e8b5e02e08b8))
* **bundle:** resolve impl suggestions and dependency-aware limits ([d5bfa6a](https://github.com/special-place-administrator/symforge/commit/d5bfa6aa85e3dfd719340301e1eff01d4bb1c069))
* **ci:** enforce conventional commits and verify main pushes ([5ec0b78](https://github.com/special-place-administrator/symforge/commit/5ec0b789af1012550db40128c9e501635e14de0a))
* **ci:** force Node 24 for GitHub Actions runtime ([98b666a](https://github.com/special-place-administrator/symforge/commit/98b666afe6a2157ec85b80a1c91cfa812247cfbd))
* **ci:** make npm publish idempotent ([bdddc47](https://github.com/special-place-administrator/symforge/commit/bdddc47bf1558be1f5068e0b6a25dcfa4a9f7aab))
* **ci:** tolerate force-pushed conventional commit ranges ([8a70ffa](https://github.com/special-place-administrator/symforge/commit/8a70ffaa8cd3e401b0f19563c59ac99cf08a9290))
* **ci:** use cargo check for workflow verification ([5c6a13b](https://github.com/special-place-administrator/symforge/commit/5c6a13b5cea9be1efc4df14fbbda5b21072df338))
* code review feedback — tests and safety fixes ([c2454ea](https://github.com/special-place-administrator/symforge/commit/c2454ea2bbd1ec0c2f2acb357bd9f158fd101584))
* codex audit — uncommitted symbol diff, daemon tool dispatch, lenient vec deserialization ([26f2528](https://github.com/special-place-administrator/symforge/commit/26f2528d34f6057621f12e828ae1171269966618))
* complete audit remediation — language tests, deferred fixes, dedup ([c04e849](https://github.com/special-place-administrator/symforge/commit/c04e84968e406e1662b5f36fa7df2ae923ab15fe))
* complete parking_lot::RwLock migration across live_index and protocol ([c48d865](https://github.com/special-place-administrator/symforge/commit/c48d865c2e9c717b89da9d446a51f326af5d3052))
* comprehensive codebase audit — 18 bug fixes across parsers, core engine, and protocol ([3b0cd44](https://github.com/special-place-administrator/symforge/commit/3b0cd442841748ebb30e05d2b23d13b57246ee5e))
* compute real line numbers for TOML symbols ([d939caa](https://github.com/special-place-administrator/symforge/commit/d939caa7d3a587efa7482dc9f4790e7b102e15ac))
* compute real line numbers for TOML symbols ([7dd4697](https://github.com/special-place-administrator/symforge/commit/7dd46973f52228193cc98ccb8d01361b75eef808))
* CSS @layer/[@container](https://github.com/container) extraction — use generic at_rule node kind ([97fc47f](https://github.com/special-place-administrator/symforge/commit/97fc47fd201c89888231e21e4f665d919c73b3fc))
* daemon lifecycle hardening — stale lock detection, fast-fail proxy, cleanup (DL1-DL4) ([8350d7e](https://github.com/special-place-administrator/symforge/commit/8350d7e3b5de2bb16d85d69a817ca459fb43e829))
* daemon proxy deadlock under concurrent tool calls + request governor ([541dd68](https://github.com/special-place-administrator/symforge/commit/541dd688e9956d75818733740764320513e9c8ab))
* delete_symbol orphaned docs, diff_symbols code_only, glob auto-prefix ([3b1cc4e](https://github.com/special-place-administrator/symforge/commit/3b1cc4ed6ae8591ca8afc720158f2241cbec80de))
* delete_symbol orphaned docs, diff_symbols code_only, glob auto-prefix ([b793579](https://github.com/special-place-administrator/symforge/commit/b793579b2f1bdfdd7fb266bfa9bf7dd76590ea9e))
* **dependents:** filter false positives from non-pub symbol name collisions ([0bf3c77](https://github.com/special-place-administrator/symforge/commit/0bf3c77b1d41ea7ba383d18b83029ba15f0855a6))
* **diff_symbols:** show omission note in compact mode when files have no symbol changes ([c6eade8](https://github.com/special-place-administrator/symforge/commit/c6eade8fc0770c042c26b9a0b258a7b619537e21))
* **diff_symbols:** skip type keywords in C# const declarations ([00049d2](https://github.com/special-place-administrator/symforge/commit/00049d264058dafbbbb2ab72816cdfc8dd608164))
* emit strict MCP array schemas for optional list params ([3519470](https://github.com/special-place-administrator/symforge/commit/3519470c2cafc36cd1d4c7e9b4455b8f3020623f))
* explore depth=2 shows symbol-level callers, get_symbol uses tier disambiguation ([9a22035](https://github.com/special-place-administrator/symforge/commit/9a22035872fb0ad58026a9dc50d66f0440e98f4b))
* explore depth=2 shows symbol-level callers, get_symbol uses tier… ([4c1f588](https://github.com/special-place-administrator/symforge/commit/4c1f588fc1bd7282f74251eadb587913f89658a2))
* find_dependents resolves workspace crate paths ([418652a](https://github.com/special-place-administrator/symforge/commit/418652a42bd3e1443602cb87cd1eed2d7e4c0574))
* find_dependents resolves workspace crate paths (B4) ([f02819d](https://github.com/special-place-administrator/symforge/commit/f02819db942530bcbb974fe946d05224bb953ab6)), closes [#89](https://github.com/special-place-administrator/symforge/issues/89)
* find_dependents_for_file catches qualified calls without imports ([8e1fd7d](https://github.com/special-place-administrator/symforge/commit/8e1fd7d442c74fc20a5fa1bd6bbd69a295d42cc9))
* **find_references:** explain why classes/structs have no implementations ([7566e2a](https://github.com/special-place-administrator/symforge/commit/7566e2a3bc9a928d55b6266307738029d63487e9))
* **get_file_content:** explain why zero-symbol files have no matches ([d4420f8](https://github.com/special-place-administrator/symforge/commit/d4420f8df45c949f6bc3be1731eca17fe620c7db))
* get_file_context sections filter masked by 800-byte hook budget ([5ff4c9e](https://github.com/special-place-administrator/symforge/commit/5ff4c9e3031e099d7321c5b906ba3109f031e3f7))
* **get_symbol_context:** auto-resolve path and show empty-references message ([8b4caf5](https://github.com/special-place-administrator/symforge/commit/8b4caf5b49e6ac402744b23eddd1926762421b62))
* Go method names, SCSS $variable extraction, language filter completeness ([4156d41](https://github.com/special-place-administrator/symforge/commit/4156d41d24af8739494482ea4ba868a69fec747d))
* handle SIGTERM for daemon graceful shutdown (C5) ([3faef1f](https://github.com/special-place-administrator/symforge/commit/3faef1f772ef679f137229cc7fc9d47891c132f6))
* improve reconciliation logging to diagnose stale-file loops ([cff17ed](https://github.com/special-place-administrator/symforge/commit/cff17edd4fac7250275654b90fba7c88709317ea))
* index safety hardening and tool output correctness ([c952759](https://github.com/special-place-administrator/symforge/commit/c952759567b0a1e7a2de4cd56ccb0576eaa792a8))
* index safety hardening and tool output correctness ([59720c5](https://github.com/special-place-administrator/symforge/commit/59720c5fc9e48eccb2fc41d291a804b0a69cbd55))
* **init:** canonicalize SymForge Codex guidance and allowlists ([7680757](https://github.com/special-place-administrator/symforge/commit/76807570e24995dfc05ad6df022cbd1fbab25bfa))
* **kilo:** trigger release for strict-provider compatibility ([a852955](https://github.com/special-place-administrator/symforge/commit/a852955707cc9da1133f9a872d8d7b3b955988e7))
* lenient SingleEdit deserialization — accept shorthand DSL strings ([d61fd79](https://github.com/special-place-administrator/symforge/commit/d61fd7924117c7a2eee7ee703c4f1a875abc1ae1))
* make SymForge MCP schemas compatible with strict OpenAI clients ([aaa42f2](https://github.com/special-place-administrator/symforge/commit/aaa42f2aa6cb17af2a7d149abd5d0483f8086513))
* new tools broken in daemon mode — missing proxy_tool_call ([cdde2a9](https://github.com/special-place-administrator/symforge/commit/cdde2a977fc0a78622c14c5227585271201bb926))
* non-ASCII panic in doc scanning and deterministic circuit-breaker (CR1, CR2) ([1e52aaf](https://github.com/special-place-administrator/symforge/commit/1e52aaf7468d425fac21371398a631a93d6c5bfe))
* normalize exact get_file_content paths and backfill mtime_secs in integration fixtures ([fb398b1](https://github.com/special-place-administrator/symforge/commit/fb398b1dcbfdc59055fea328e995bdb1d9ba114c))
* **npm:** keep global auto-init out of workspaces ([1626dfa](https://github.com/special-place-administrator/symforge/commit/1626dfa89a6da5a9e14b0107df3eec7a0b325c61))
* **npm:** persist wrapper install metadata ([eeac029](https://github.com/special-place-administrator/symforge/commit/eeac0298ef08253fdf70042ba5d2f78f142faea2))
* pin CI/release workflows to Rust 1.94.0 matching rust-toolchain.toml ([41d23ab](https://github.com/special-place-administrator/symforge/commit/41d23ab3fd83205773f9289cf95cd142fd2cb1b9))
* pin Rust toolchain to 1.94.0 via rust-toolchain.toml ([fed0e20](https://github.com/special-place-administrator/symforge/commit/fed0e20560de0356cb86bf5dc9319af2867e770c))
* prevent async runtime starvation under concurrent subagent load ([74f1d54](https://github.com/special-place-administrator/symforge/commit/74f1d54f0f26dba97a619fb5b69e645c1d702034))
* prevent async runtime starvation under concurrent subagent load ([2ed134a](https://github.com/special-place-administrator/symforge/commit/2ed134aa34a82f258eb37be4121c341272cc85d6))
* prevent non-ASCII panic in find_qualified_usages (batch_rename crash) ([8555d0c](https://github.com/special-place-administrator/symforge/commit/8555d0ce0b3ed39acf7d170c0878d4e94267a2ef))
* qualified Rust caller resolution + context_inventory daemon proxy ([175b53e](https://github.com/special-place-administrator/symforge/commit/175b53edef61b7541310a430f87acffb08eea563))
* recurse into mixin/function bodies, guard empty at-rule names ([8a8e717](https://github.com/special-place-administrator/symforge/commit/8a8e7178c079078581ac8c6e339128814e16478a))
* reindex from disk after writes, not from in-memory buffer ([d605498](https://github.com/special-place-administrator/symforge/commit/d6054988db18ad6cf82e3a82cca2c054a1c5f52b))
* **release:** add noncommercial licensing and kill-all npm updates ([17354c6](https://github.com/special-place-administrator/symforge/commit/17354c6adba9e75a09bc3929b753881552ec929a))
* remediate reviewer feedback from external codebase testing ([80303a9](https://github.com/special-place-administrator/symforge/commit/80303a9a9558d05ad281740552fdc95b349270f3))
* remove stale args from for_current_code_search() and suppress unused variable warning ([9652e53](https://github.com/special-place-administrator/symforge/commit/9652e53ca1c4a22d1968ba8f552191e830b47386))
* replace std::sync::Mutex with parking_lot::Mutex to prevent poison cascades ([04651d0](https://github.com/special-place-administrator/symforge/commit/04651d09f5fccbad4e4ee267b2cf4c2ee953ea44))
* resolve 16 bugs across mtime propagation, line indexing, correctness, and concurrency ([8cfda64](https://github.com/special-place-administrator/symforge/commit/8cfda649bf2bd0a017fa72643bce088f817cd1bc))
* resolve 4 bugs from code review ([31b9a0c](https://github.com/special-place-administrator/symforge/commit/31b9a0c78b5576262c74946adaf00aad8262ebcb))
* resolve 5 tool bugs from hands-on review ([6d11014](https://github.com/special-place-administrator/symforge/commit/6d1101448f993946699028e26ecf8852f81073be))
* restore missing [[package]] header in Cargo.lock after rebase conflict resolution ([67d9327](https://github.com/special-place-administrator/symforge/commit/67d932778c02a9899ffec904560868927604d968))
* revert worker_threads override — spawn_blocking handles concurrency ([a5d5d4e](https://github.com/special-place-administrator/symforge/commit/a5d5d4e77dfd2d438a42ef2161fd1c7111584abd))
* review feedback — Q3 robust name extraction, Q6 UTF-8 safe truncation ([41e17d2](https://github.com/special-place-administrator/symforge/commit/41e17d23a4b4ce9e89d9fdfbceb5ba089a9880a0))
* rewrite open_project_session with double-checked locking (C6) ([b04b0d0](https://github.com/special-place-administrator/symforge/commit/b04b0d099fb035ca1bac9c76c49d542cae1d8102))
* security patches, parser improvements, parallelism fixes, and review follow-ups ([2b1d5cb](https://github.com/special-place-administrator/symforge/commit/2b1d5cbafed5100ea833d0f4b41da41b1d87cb27))
* show_line_numbers works with around_symbol and around_match (B3) ([4befe8a](https://github.com/special-place-administrator/symforge/commit/4befe8a8f8e734e722088632c23ac81489bf42ce))
* sidecar reliability + reviewer feedback remediation ([8b41990](https://github.com/special-place-administrator/symforge/commit/8b419904451053df06d82f06ba7921f435395af0))
* surface tool panics as immediate error responses instead of stalls ([31ae935](https://github.com/special-place-administrator/symforge/commit/31ae935642876711383897ba3b779ea4c2dc7b52))
* Swift enum/extension/protocol detection and Angular template robustness ([af34df2](https://github.com/special-place-administrator/symforge/commit/af34df266b7cb34ba4dbd24853b585554bba7308))
* symbol kind filter accepts semantic aliases (variable, function, etc.) ([2e80fb5](https://github.com/special-place-administrator/symforge/commit/2e80fb5cd96b441e256e4a7c7afb5fad20fbbfbe))
* **tests:** remove unused unix import in edit tests ([919aff6](https://github.com/special-place-administrator/symforge/commit/919aff668a88636a000c10b9f2ac1c4e3a01aba8))
* **test:** update assertion for changed zero-symbol message ([90a5722](https://github.com/special-place-administrator/symforge/commit/90a57229f697bfc541adc4d58ea35f1f2dc53295))
* thread LineEnding through all edit helpers for CRLF preservation (C1) ([dda40b4](https://github.com/special-place-administrator/symforge/commit/dda40b4c0c8a99259a93af4c9ff65bb696e9e337))
* **trust:** calibrate temporal signals and health output ([e2fafbe](https://github.com/special-place-administrator/symforge/commit/e2fafbea393f55fde6e2b22d499c1ad3f0d96b3c))
* **trust:** tighten discovery and context signals ([0c0fbe7](https://github.com/special-place-administrator/symforge/commit/0c0fbe72e4c2f2318654be1944abc500311e14df))
* update 5 stale test assertions to match improved error messages ([4ebb8b5](https://github.com/special-place-administrator/symforge/commit/4ebb8b56a09b538bfcc171dfdee07a35576ceb90))
* update installer test assertion for execFileSyncFn version check ([f6ed05d](https://github.com/special-place-administrator/symforge/commit/f6ed05dd601105a4a3249cf2844b4da91210c560))
* update rollback tests for tempfile-based atomic writes ([548c2bb](https://github.com/special-place-administrator/symforge/commit/548c2bbede27be2a233fe35a2d7f6b8aa0aee45b))
* use unique temp files in atomic_write_file (C3) ([dddcb16](https://github.com/special-place-administrator/symforge/commit/dddcb16eb85dc294354691e9fc470adbca5ce9bd))
* validate splice overlap in batch_rename (C4) ([0c80b74](https://github.com/special-place-administrator/symforge/commit/0c80b74903261a09837a7038998bf3d61898d274))
* watcher recv_timeout blocks tokio worker — use try_recv + async sleep ([a4b7d34](https://github.com/special-place-administrator/symforge/commit/a4b7d34db100eac9528325f6f3bdbdd58827d54d))
* wave 1 audit remediation — 12 safety and correctness fixes ([b02bd12](https://github.com/special-place-administrator/symforge/commit/b02bd1203ba78ee404e204dda80ae54328ba3642))
* wave 2 audit remediation — 10 reliability and consistency fixes ([a293819](https://github.com/special-place-administrator/symforge/commit/a2938196992b09c8ddb2a0fc40a732ff499627e0))
* wave 3 audit remediation — polish, docs, and remaining fixes ([c7c2ba8](https://github.com/special-place-administrator/symforge/commit/c7c2ba8f6129565f16a3346026ae35606f8f60f5))
* widen common-name warning in find_references to trigger on ref c… ([32b22b4](https://github.com/special-place-administrator/symforge/commit/32b22b432d54e1a02fced916ebfbdb08d21b8c1a))
* widen common-name warning in find_references to trigger on ref count alone ([2c3cc4b](https://github.com/special-place-administrator/symforge/commit/2c3cc4b472d1df4645b3008d32451ffe1a104082))
* wire session tracking into tool handlers + InsertTarget string shorthand ([5c7feb3](https://github.com/special-place-administrator/symforge/commit/5c7feb3cefed0ea9af8980a5622d82532d88e7b5))
* wrap daemon sidecar handlers with governor + spawn_blocking ([d665e41](https://github.com/special-place-administrator/symforge/commit/d665e415a5f889229ef7c5dc8a18a4c9cadc36bd))
* wrap env var manipulation in unsafe blocks for Rust 2024 edition compliance ([c363499](https://github.com/special-place-administrator/symforge/commit/c3634999e2c91fcbc57a2fb92decc5f6a217a77f))
* wrap repair_file_indices in catch_unwind to prevent double-panic abort ([e2d2e97](https://github.com/special-place-administrator/symforge/commit/e2d2e976f4bef08ca678ad5e2a2142f5f5c48f2a))

## [5.1.2](https://github.com/special-place-administrator/symforge/compare/v5.1.1...v5.1.2) (2026-04-02)


### Bug Fixes

* **trust:** tighten discovery and context signals ([0c0fbe7](https://github.com/special-place-administrator/symforge/commit/0c0fbe72e4c2f2318654be1944abc500311e14df))

## [5.1.1](https://github.com/special-place-administrator/symforge/compare/v5.1.0...v5.1.1) (2026-04-01)


### Bug Fixes

* **build:** silence tree-sitter-scss scanner warnings ([80c69e4](https://github.com/special-place-administrator/symforge/commit/80c69e4e6765ba64ba41522952b8e8b5e02e08b8))
* **ci:** tolerate force-pushed conventional commit ranges ([8a70ffa](https://github.com/special-place-administrator/symforge/commit/8a70ffaa8cd3e401b0f19563c59ac99cf08a9290))
* **trust:** calibrate temporal signals and health output ([e2fafbe](https://github.com/special-place-administrator/symforge/commit/e2fafbea393f55fde6e2b22d499c1ad3f0d96b3c))

## [5.1.0](https://github.com/special-place-administrator/symforge/compare/v5.0.0...v5.1.0) (2026-04-01)


### Features

* derive fallback explore clusters ([2173acb](https://github.com/special-place-administrator/symforge/commit/2173acbe9da35ae966b7e25ac78706117335fcc6))
* improve init trust detection and query routing ([82b433a](https://github.com/special-place-administrator/symforge/commit/82b433ad6f104437ae9e165d71481c42a58c1b43))

## [5.0.0](https://github.com/special-place-administrator/symforge/compare/v4.9.10...v5.0.0) (2026-04-01)


### ⚠ BREAKING CHANGES

* ships a broad trust-calibration pass across sidecar hints, read/query outputs, edit safety signaling, transactional batch operations, and harness init guidance deduplication.

### Features

* trust-calibrate SymForge release ([b585660](https://github.com/special-place-administrator/symforge/commit/b585660b707f2a3f32b8e2b64ab6bdb807f3753e))

## [4.9.10](https://github.com/special-place-administrator/symforge/compare/v4.9.9...v4.9.10) (2026-04-01)


### Bug Fixes

* **tests:** remove unused unix import in edit tests ([919aff6](https://github.com/special-place-administrator/symforge/commit/919aff668a88636a000c10b9f2ac1c4e3a01aba8))

## [4.9.9](https://github.com/special-place-administrator/symforge/compare/v4.9.8...v4.9.9) (2026-03-31)


### Bug Fixes

* **ci:** make npm publish idempotent ([bdddc47](https://github.com/special-place-administrator/symforge/commit/bdddc47bf1558be1f5068e0b6a25dcfa4a9f7aab))

## [4.9.8](https://github.com/special-place-administrator/symforge/compare/v4.9.7...v4.9.8) (2026-03-31)


### Bug Fixes

* **ci:** force Node 24 for GitHub Actions runtime ([98b666a](https://github.com/special-place-administrator/symforge/commit/98b666afe6a2157ec85b80a1c91cfa812247cfbd))

## [4.9.7](https://github.com/special-place-administrator/symforge/compare/v4.9.6...v4.9.7) (2026-03-30)


### Bug Fixes

* **ci:** enforce conventional commits and verify main pushes ([5ec0b78](https://github.com/special-place-administrator/symforge/commit/5ec0b789af1012550db40128c9e501635e14de0a))
* **ci:** use cargo check for workflow verification ([5c6a13b](https://github.com/special-place-administrator/symforge/commit/5c6a13b5cea9be1efc4df14fbbda5b21072df338))

## [4.9.6](https://github.com/special-place-administrator/symforge/compare/v4.9.5...v4.9.6) (2026-03-30)


### Bug Fixes

* find_dependents_for_file catches qualified calls without imports ([8e1fd7d](https://github.com/special-place-administrator/symforge/commit/8e1fd7d442c74fc20a5fa1bd6bbd69a295d42cc9))

## [4.9.5](https://github.com/special-place-administrator/symforge/compare/v4.9.4...v4.9.5) (2026-03-30)


### Bug Fixes

* update 5 stale test assertions to match improved error messages ([4ebb8b5](https://github.com/special-place-administrator/symforge/commit/4ebb8b56a09b538bfcc171dfdee07a35576ceb90))

## [4.9.4](https://github.com/special-place-administrator/symforge/compare/v4.9.3...v4.9.4) (2026-03-30)


### Bug Fixes

* qualified Rust caller resolution + context_inventory daemon proxy ([175b53e](https://github.com/special-place-administrator/symforge/commit/175b53edef61b7541310a430f87acffb08eea563))

## [4.9.3](https://github.com/special-place-administrator/symforge/compare/v4.9.2...v4.9.3) (2026-03-30)


### Bug Fixes

* lenient SingleEdit deserialization — accept shorthand DSL strings ([d61fd79](https://github.com/special-place-administrator/symforge/commit/d61fd7924117c7a2eee7ee703c4f1a875abc1ae1))

## [4.9.2](https://github.com/special-place-administrator/symforge/compare/v4.9.1...v4.9.2) (2026-03-30)


### Bug Fixes

* codex audit — uncommitted symbol diff, daemon tool dispatch, lenient vec deserialization ([26f2528](https://github.com/special-place-administrator/symforge/commit/26f2528d34f6057621f12e828ae1171269966618))

## [4.9.1](https://github.com/special-place-administrator/symforge/compare/v4.9.0...v4.9.1) (2026-03-30)


### Bug Fixes

* add missing estimate=true handler to get_file_content ([72cd834](https://github.com/special-place-administrator/symforge/commit/72cd834b87ec852d7967557a66869e716c6ab2ff))

## [4.9.0](https://github.com/special-place-administrator/symforge/compare/v4.8.3...v4.9.0) (2026-03-30)


### Features

* add estimate field to all read tool inputs + fix dry_run deserialization bug ([537fa16](https://github.com/special-place-administrator/symforge/commit/537fa165c33f403ce5b828c26c164e921792c9e5))


### Bug Fixes

* remove stale args from for_current_code_search() and suppress unused variable warning ([9652e53](https://github.com/special-place-administrator/symforge/commit/9652e53ca1c4a22d1968ba8f552191e830b47386))

## [4.8.3](https://github.com/special-place-administrator/symforge/compare/v4.8.2...v4.8.3) (2026-03-30)


### Bug Fixes

* batch schema parity + find_references supplemental text fallback ([dffb8b8](https://github.com/special-place-administrator/symforge/commit/dffb8b8276da05dd927b5b3530843ce1e958aa55))

## [4.8.2](https://github.com/special-place-administrator/symforge/compare/v4.8.1...v4.8.2) (2026-03-30)


### Bug Fixes

* wire session tracking into tool handlers + InsertTarget string shorthand ([5c7feb3](https://github.com/special-place-administrator/symforge/commit/5c7feb3cefed0ea9af8980a5622d82532d88e7b5))

## [4.8.1](https://github.com/special-place-administrator/symforge/compare/v4.8.0...v4.8.1) (2026-03-30)


### Bug Fixes

* new tools broken in daemon mode — missing proxy_tool_call ([cdde2a9](https://github.com/special-place-administrator/symforge/commit/cdde2a977fc0a78622c14c5227585271201bb926))

## [4.8.0](https://github.com/special-place-administrator/symforge/compare/v4.7.2...v4.8.0) (2026-03-30)


### Features

* update init templates with new tools and guidance rules ([be7d687](https://github.com/special-place-administrator/symforge/commit/be7d687464f9d89a465e8a104904f18aa065c17d))

## [4.7.2](https://github.com/special-place-administrator/symforge/compare/v4.7.1...v4.7.2) (2026-03-30)


### Bug Fixes

* break infinite reconciliation loop caused by hash-skip mtime drift ([54a03f8](https://github.com/special-place-administrator/symforge/commit/54a03f88ffc6862e5096531b1f705589994120b9))

## [4.7.1](https://github.com/special-place-administrator/symforge/compare/v4.7.0...v4.7.1) (2026-03-30)


### Bug Fixes

* improve reconciliation logging to diagnose stale-file loops ([cff17ed](https://github.com/special-place-administrator/symforge/commit/cff17edd4fac7250275654b90fba7c88709317ea))

## [4.7.0](https://github.com/special-place-administrator/symforge/compare/v4.6.0...v4.7.0) (2026-03-30)


### Features

* conventions detection, edit planning, investigation mode (Suggestions 3, 8, 9) ([aebf288](https://github.com/special-place-administrator/symforge/commit/aebf28899278be7554f02200ea124ab269e49232))

## [4.6.0](https://github.com/special-place-administrator/symforge/compare/v4.5.0...v4.6.0) (2026-03-30)


### Features

* session context tracking + context_inventory tool (Suggestion 6) ([40c8de5](https://github.com/special-place-administrator/symforge/commit/40c8de54c8e0de9e78b6c6cd3cdc03950e4d21ce))

## [4.5.0](https://github.com/special-place-administrator/symforge/compare/v4.4.0...v4.5.0) (2026-03-30)


### Features

* add estimate parameter for context budget planning (Suggestion 4) ([b1e3239](https://github.com/special-place-administrator/symforge/commit/b1e3239ce622b77fb9d56bf2e7529e9ee72072cf))

## [4.4.0](https://github.com/special-place-administrator/symforge/compare/v4.3.0...v4.4.0) (2026-03-30)


### Features

* add 'summary' verbosity level with heuristic summaries (Suggestion 1) ([90cda29](https://github.com/special-place-administrator/symforge/commit/90cda292fda858c4460dd37c7ec3b48ef79fc65b))

## [4.3.0](https://github.com/special-place-administrator/symforge/compare/v4.2.0...v4.3.0) (2026-03-30)


### Features

* workflow recipe prompts + 3 new prompts (Suggestion 5) ([cb6ccdc](https://github.com/special-place-administrator/symforge/commit/cb6ccdccfeab232f6e529f8553da5df4db28b4ae))

## [4.2.0](https://github.com/special-place-administrator/symforge/compare/v4.1.0...v4.2.0) (2026-03-30)


### Features

* add 'ask' smart query tool + token metrics (Suggestions 2 & 10) ([291f544](https://github.com/special-place-administrator/symforge/commit/291f5448e59f7eba497e0dd732489a9eb0d25487))
* per-tool token efficiency tracking (Suggestion 10) ([a588365](https://github.com/special-place-administrator/symforge/commit/a5883651c7bc384b431e7964bd3f0e1e04a4682c))

## [4.1.0](https://github.com/special-place-administrator/symforge/compare/v4.0.0...v4.1.0) (2026-03-30)


### Features

* improve error context on failures (Suggestion 7) ([8169a6e](https://github.com/special-place-administrator/symforge/commit/8169a6e2ed0c1a7d212e865456ecabf29018dfed))

## [4.0.0](https://github.com/special-place-administrator/symforge/compare/v3.1.6...v4.0.0) (2026-03-26)


### ⚠ BREAKING CHANGES

* Line numbers in search_symbols, get_symbol_context, trace_symbol, inspect_match, and sidecar endpoints shift from 0-indexed to 1-indexed. Clients parsing these outputs numerically must account for the +1 change.
* rename Tokenizor → SymForge

### Features

* **01-01:** implement kind-tier disambiguation in resolve_symbol_selector ([2e11ac4](https://github.com/special-place-administrator/symforge/commit/2e11ac4985e690e034da2982fcf3b900d734d30b))
* **02-01:** hook diagnostics — verbose mode, port-missing vs stale, one-time hint ([4547428](https://github.com/special-place-administrator/symforge/commit/4547428aeb984e727947ea94a3f0e40451060216))
* 4 UX improvements from external review feedback (Wave 1) ([430a86a](https://github.com/special-place-administrator/symforge/commit/430a86a4fad65c9725f21037d070349e165f8cee))
* 4 UX improvements from external review feedback (Wave 2) ([0e773e6](https://github.com/special-place-administrator/symforge/commit/0e773e603ee51178d8cc1e36a851ada55c26e9f6))
* add .env file extractor ([44386b1](https://github.com/special-place-administrator/symforge/commit/44386b17adfb95f45372f2cd850588e1cf475304))
* add AdmissionTier enum and size threshold constants ([48cc242](https://github.com/special-place-administrator/symforge/commit/48cc242852a06b463119757408b911b41efcf493))
* add binary content sniff with NUL, UTF-8, and control-byte heuristics ([e7bd071](https://github.com/special-place-administrator/symforge/commit/e7bd0713957a611e0fabd42f3f6c0e68b042782f))
* add ConfigExtractor trait, EditCapability enum, key escaping ([a46f029](https://github.com/special-place-administrator/symforge/commit/a46f0299a62540e5d83c6665bae1b3125f92e955))
* add doc_byte_range field to SymbolRecord ([5699030](https://github.com/special-place-administrator/symforge/commit/569903096ad933cb1099afa0688de821aae9c6d2))
* add DocCommentSpec and scan_doc_range algorithm ([61ab5bb](https://github.com/special-place-administrator/symforge/commit/61ab5bb1ddda789f0e69a5f27181ab54a76d4e02))
* add extension denylist for admission control ([6159487](https://github.com/special-place-administrator/symforge/commit/6159487c7468fcb037ae2ed6a603eeb9c56c02b9))
* add first-class config file indexing and gated edit support for JSON/TOML/YAML/Markdown/.env ([4bbac75](https://github.com/special-place-administrator/symforge/commit/4bbac7599509e62fbd4bc94551eddc277fc8d68f))
* add frontend asset parsing (HTML, CSS, SCSS) ([a91b625](https://github.com/special-place-administrator/symforge/commit/a91b625739c997da8b0a1e5f8cf41b46979aeb65))
* add Html, Css, Scss to LanguageId with extension mapping ([283c592](https://github.com/special-place-administrator/symforge/commit/283c59214990c6f316247830c271d868be86a701))
* add JSON key-path extractor ([a3485d3](https://github.com/special-place-administrator/symforge/commit/a3485d3ef4af680770036df9b1f09d3f243509c3))
* add Json/Toml/Yaml/Markdown/Env to LanguageId, Key/Section to SymbolKind, is_config to FileClassification ([7ccd265](https://github.com/special-place-administrator/symforge/commit/7ccd2650cc9ae88018f15fe7968914e3bdb8aada))
* add LineEnding detection and normalization helpers (C1 prep) ([a82a727](https://github.com/special-place-administrator/symforge/commit/a82a72763a9060650553c68da33a0e2d5bd8dc95))
* add Markdown section extractor ([cc1a128](https://github.com/special-place-administrator/symforge/commit/cc1a128ff48908ee6828476ef951058f09c15ace))
* add match-occurrence retrieval and watcher reconciliation health reporting ([5043a5a](https://github.com/special-place-administrator/symforge/commit/5043a5a64e74d7edc43a6f087572837ae2b7d501))
* add module-path boosting to explore (Phase 0) ([2f7dac0](https://github.com/special-place-administrator/symforge/commit/2f7dac03d228beb673c16c418d78815a5e145619))
* add per-language DocCommentSpec and wire into push_symbol ([5a0fff2](https://github.com/special-place-administrator/symforge/commit/5a0fff26d9020c5aefe02d4a319727ffc99121ff))
* add SkippedFile struct and store integration for admission tiers ([b94aeeb](https://github.com/special-place-administrator/symforge/commit/b94aeeb8758ccce92733fefc74a97858b6ccf978))
* add TOML key-path extractor ([932b977](https://github.com/special-place-administrator/symforge/commit/932b977e402b8f5503988efeba135bf8dea06873))
* add tooling preference guide and challenge line to README ([8cd028c](https://github.com/special-place-administrator/symforge/commit/8cd028cd320d62b75af84da1614955f630d0a07d))
* add tree-sitter-html, tree-sitter-css, tree-sitter-scss dependencies ([3be5ee3](https://github.com/special-place-administrator/symforge/commit/3be5ee3dd9544cd9ff03e8d5a3dfe579764547bb))
* add unified edit_capability_for_language, rename check_edit_capability ([1742a17](https://github.com/special-place-administrator/symforge/commit/1742a1744842f376c611a7ab8b5cd24e7d214803))
* add YAML key-path extractor with serde_yml ([c5919e2](https://github.com/special-place-administrator/symforge/commit/c5919e20ddc5707889e32b764bf5afdac58ed1fb))
* **adoption:** add hook outcome metrics ([cce4473](https://github.com/special-place-administrator/symforge/commit/cce4473e5024ade6de5f5eea2b6daef87ff38c2e))
* **adoption:** add workflow sidecar adapters ([143ac0b](https://github.com/special-place-administrator/symforge/commit/143ac0bfac5f09a978e4f85bc70c75f2028a0477))
* **adoption:** define owned workflows for hooks ([0185310](https://github.com/special-place-administrator/symforge/commit/0185310fdbae3fded168d5a4249792372f666234))
* **adoption:** steer protocol read workflows ([106cdda](https://github.com/special-place-administrator/symforge/commit/106cddaec9ecb7f0f1a82dae22cb54d95e942ff8))
* **adoption:** tighten hook routing for source workflows ([5b9426a](https://github.com/special-place-administrator/symforge/commit/5b9426a9aa3f6f02f3f27575602bb35f1b74a8f9))
* aggregate token savings across tool handlers ([25343e9](https://github.com/special-place-administrator/symforge/commit/25343e9b20774d3489ca9610955ca81aeda38e5b))
* analyze_file_impact shows clear status taxonomy (U4) ([263834f](https://github.com/special-place-administrator/symforge/commit/263834f3d8dd2a4c22911eed69a506edb7c13bd6))
* batch_edit dry_run mode (U5) ([4166196](https://github.com/special-place-administrator/symforge/commit/41661963168aced0d37c7931628c3dcf49f6b550))
* batch_rename supplemental qualified path scan with confidence classification ([e75f2d4](https://github.com/special-place-administrator/symforge/commit/e75f2d40d657ea668660d3160c884feaf396ec96))
* bump index snapshot version to 3 for doc_byte_range ([c002fcc](https://github.com/special-place-administrator/symforge/commit/c002fccfe02f569a28b62615433d99ea7a3be1e0))
* clean npm cache after install to reclaim disk space ([b1c4a35](https://github.com/special-place-administrator/symforge/commit/b1c4a353fc1d1985c31e363d1be22f7f4e17a440))
* concept+remainder merging in explore ([c6e93bd](https://github.com/special-place-administrator/symforge/commit/c6e93bd04ea9035a9c3a9ab279539f9ebb8ba1d1))
* config file parsing — all extractors, pipeline integration, edit gating, test fixes ([bde2f3d](https://github.com/special-place-administrator/symforge/commit/bde2f3d1a80bdd72cc22ed10d227963e4a651d44))
* **config:** add structured syntax diagnostics ([7360beb](https://github.com/special-place-administrator/symforge/commit/7360bebb290e50bc65fee0a63ef5118cdc72117c))
* daemon fallback, callee dedup, token budget, search defaults ([d13e76b](https://github.com/special-place-administrator/symforge/commit/d13e76b77308b16d42bf721400f10ef6215cc896))
* edit tools use doc_byte_range for splice boundaries ([cee3ff2](https://github.com/special-place-administrator/symforge/commit/cee3ff29d43078448555b4479a4de399d9731b9e))
* **edit:** add dry_run to replace_symbol_body, insert_symbol, delete_symbol, edit_within_symbol ([1f401d8](https://github.com/special-place-administrator/symforge/commit/1f401d82444bf19bd86746b2346b8aa3082f9880))
* **edit:** track item byte ranges on symbols ([da3294c](https://github.com/special-place-administrator/symforge/commit/da3294c623589382bfa8dd2311944d868a6804e7))
* expand CONCEPT_MAP and add word-boundary matching ([f94e07d](https://github.com/special-place-administrator/symforge/commit/f94e07dc29cb51f2055cf05ebea91946f02f1f1a))
* explore filters noise by default (U1) ([f14b702](https://github.com/special-place-administrator/symforge/commit/f14b702b0a68ba6c88b5c96327cbdf5d701e5d72))
* **find_dependents:** show symbol names in mermaid and dot edge labels ([e358b77](https://github.com/special-place-administrator/symforge/commit/e358b77697162cd859fd41f72a301ee23f64d5f3))
* gate edit tools by config file EditCapability ([7613d11](https://github.com/special-place-administrator/symforge/commit/7613d112cfa8c688c85d498808c4f7c740fcb9ce))
* get_file_content falls back to raw disk read for non-source files ([9bf8ba5](https://github.com/special-place-administrator/symforge/commit/9bf8ba5cdc7811b1d24c340d78880a01510b8130))
* get_file_content mode enum for clearer API (U10) ([244be75](https://github.com/special-place-administrator/symforge/commit/244be753b08275b80f3bd1d8a11214a74f642f03))
* **get_repo_map:** paginate detail=full output with max_files parameter ([8c15c5d](https://github.com/special-place-administrator/symforge/commit/8c15c5d2bc55768123a754fa6a74c23bb9b6c131))
* git churn in ranking, expanded guidance blocks, improved tool descriptions ([4cf1e6e](https://github.com/special-place-administrator/symforge/commit/4cf1e6e782d79e52554c23aae98590fb5a60feb5))
* health shows partial parse file paths (U8) ([8560114](https://github.com/special-place-administrator/symforge/commit/856011485f82605d41e93651748bf64db1486c91))
* **health:** list failed files with error messages in health report ([7306089](https://github.com/special-place-administrator/symforge/commit/73060890c96058223dd04dffd91b06087fb4dd1a))
* implement admission gate with tiered file classification ([9e69e23](https://github.com/special-place-administrator/symforge/commit/9e69e238f50b3364545fa3844cbb5b03ae7ad925))
* implement CSS symbol extractor with tests ([39719f4](https://github.com/special-place-administrator/symforge/commit/39719f4962657e824f9a82b9c8040be48af71cfd))
* implement HTML/Angular symbol extractor with tests ([4627b52](https://github.com/special-place-administrator/symforge/commit/4627b520009e2c8395f39593644499cae428fe75))
* implement SCSS symbol extractor with tests ([2112b1a](https://github.com/special-place-administrator/symforge/commit/2112b1a7776db40d5d63ccd12da753fba085aaa9))
* improve explore relevance ranking (Q1) ([5b829ca](https://github.com/special-place-administrator/symforge/commit/5b829cab9138885daf8479b3fb3a594bc35838d5))
* include doc comments in symbol body extraction ([679682b](https://github.com/special-place-administrator/symforge/commit/679682b03d9a9548b8b67639c3257b6a5a63ff9c))
* **index:** Sprint 0 — index freshness guarantee via mtime tracking ([29d60d6](https://github.com/special-place-administrator/symforge/commit/29d60d6fe0e83f3c79856c38796bc02c62f62bea))
* **init:** add alwaysAllow to Claude MCP entry and expand CLAUDE.md guidance ([4ee5f53](https://github.com/special-place-administrator/symforge/commit/4ee5f535546e829850c6136b5785bd56b23c7732))
* **init:** harden client guidance rollout ([f30667c](https://github.com/special-place-administrator/symforge/commit/f30667ce885ba5040a4a40751b7401080fad8977))
* integrate config extractors into parsing pipeline ([961c25b](https://github.com/special-place-administrator/symforge/commit/961c25b36a75ab4ea033ce5921f4368ab41a4495))
* **json:** add JSONC comment stripping for tsconfig.json support ([c3c208f](https://github.com/special-place-administrator/symforge/commit/c3c208fb496449efe2cd14a7ee82562bd4088df9))
* lenient vec deserializer, semantic search ranking, Kilo Code init, SymForge rename plan ([c048274](https://github.com/special-place-administrator/symforge/commit/c04827422bb02a04ff4222864b0c09ff014ca70d))
* per-tool call counters in health output (U9) ([d41bfb5](https://github.com/special-place-administrator/symforge/commit/d41bfb5730d07b2b0271ee1947eec0306f07375c))
* PreToolUse hook intercepts Grep/Read/Glob/Edit with Tokenizor suggestions ([1c78000](https://github.com/special-place-administrator/symforge/commit/1c780008662d9fb1c5cf1d7e573df64e04a23807))
* PreToolUse hook now intercepts config files for Tokenizor suggestions ([ee88bff](https://github.com/special-place-administrator/symforge/commit/ee88bff2f5341e026cbed90b6da7a1dcaaef33eb))
* quality improvements from 3-project eval (Q1-Q6) ([8d23ff4](https://github.com/special-place-administrator/symforge/commit/8d23ff4749250d4ad85f12324280543fd8c5e403))
* quality improvements from eval feedback (Q3-Q6) ([79ac714](https://github.com/special-place-administrator/symforge/commit/79ac714eb67a2d504be76a4beec7479cfe154385))
* rename Tokenizor → SymForge ([6366cd0](https://github.com/special-place-administrator/symforge/commit/6366cd0c7f51bc496cceb6ae255e22d95f109183))
* richer verbosity=signature includes visibility and return type (U6) ([eef2926](https://github.com/special-place-administrator/symforge/commit/eef2926f057e3020200bb13cc1dd47b9ee9bf76e))
* RTK adoption milestone — symbol disambiguation tests, hook diagnostics, docs links ([9bc3ead](https://github.com/special-place-administrator/symforge/commit/9bc3ead5c49813998a9987b3e2066398313d48db))
* search_symbols browse mode without query (U2) ([3326342](https://github.com/special-place-administrator/symforge/commit/33263428425acd01a9cfba460d96d0b5534257b5))
* **search_text:** annotate which term matched in OR-term searches ([e53a7f7](https://github.com/special-place-administrator/symforge/commit/e53a7f748e55afe0983d4710b6375edc01058397))
* show Tier 2 tags and Tier 3 footer in repo_map ([05d23eb](https://github.com/special-place-administrator/symforge/commit/05d23eb7b23c06c607e6adacac00ae7edbb2c7dc))
* Sprint 14 — trust fixes + tiered admission control ([b7a9296](https://github.com/special-place-administrator/symforge/commit/b7a92963b3f9c55be08e73e04eba6bd70901b1bf))
* wire admission gate into discovery walk ([51c73f7](https://github.com/special-place-administrator/symforge/commit/51c73f7b125d13a88179d9e1e2cf535e28839888))
* wire HTML, CSS, SCSS extractors into parsing pipeline ([e740f94](https://github.com/special-place-administrator/symforge/commit/e740f947007acee5db43a321bb38152e1fed63cf))


### Bug Fixes

* 26 bug fixes across parsers, protocol, indexing, sidecar, and npm ([b2abebc](https://github.com/special-place-administrator/symforge/commit/b2abebc4710580cdb62fe984809c4ddc949cd8a6))
* 4 display/UX improvements in search, outline, repo_map, and get_symbol ([b3a449c](https://github.com/special-place-administrator/symforge/commit/b3a449c81a0802070b035cc41f8e44b46ad50a50))
* add 'burst' to file watching concept symbol_queries ([930d8e8](https://github.com/special-place-administrator/symforge/commit/930d8e87b053af0c1035e6518ca8b0c3ea46b1ee))
* add exe/dll/so/dylib/class to denylist (C2-lite) ([14d0459](https://github.com/special-place-administrator/symforge/commit/14d04593df00b7cbc92643aeb5c7109026a045cb))
* add missing gitignore/noise_class field initializers across codebase ([c8088f9](https://github.com/special-place-administrator/symforge/commit/c8088f9f0953b004e015c2a707db89dae3597ced))
* add missing sibling_limit/overflow fields to initializers ([b25f4a5](https://github.com/special-place-administrator/symforge/commit/b25f4a5a34a007ad9a56757cd1a62ce7c9f92157))
* add NOT-for tips to 5 tool descriptions missing them ([14a8fad](https://github.com/special-place-administrator/symforge/commit/14a8fad0de46c1b3aa35711a8bbda3f8efee2c94))
* add panic hook to clean up sidecar port files on crash ([6758696](https://github.com/special-place-administrator/symforge/commit/6758696a02d052d6646721629a51c67ee8978f93))
* add total hit limit to find_references ([d592e13](https://github.com/special-place-administrator/symforge/commit/d592e136df4d78c04be59c6a3e73edc7d1fad2c2))
* address all actionable feedback from 3 external code reviews ([61d2757](https://github.com/special-place-administrator/symforge/commit/61d2757a8b9bbc425b73eec512dc75c470be630d))
* around_line error, diff note, language-scoped warnings, dry-run ([a6a5f70](https://github.com/special-place-administrator/symforge/commit/a6a5f701fc1bfb56f7e13cb01f732383e101950a))
* around_symbol returns full indexed symbol span (B2) ([3b06c2a](https://github.com/special-place-administrator/symforge/commit/3b06c2a735ad3edd0ac691851a944d66797b06f9))
* auto-correct double-escaped regex patterns in search_text ([e98cd4d](https://github.com/special-place-administrator/symforge/commit/e98cd4d6671e129b1bc775ec4dde28129931b22e))
* batch_edit dry_run byte count + auto-detect regex in search_text ([29474c2](https://github.com/special-place-administrator/symforge/commit/29474c21bd33b1da6858bdbb4179eaa3ac9611a1))
* batch_edit shows ROLLED BACK message on failure (B4) ([3ab8358](https://github.com/special-place-administrator/symforge/commit/3ab83587c7bbee77bd1f1cfe1b1980066630da8f))
* batch_insert no extra blank line before function (B1) ([3409548](https://github.com/special-place-administrator/symforge/commit/34095482b8275811cb5373003e367c0b07dcfec0))
* batch_rename atomic rollback on failure, batch_edit/batch_insert best-effort with correct index state ([6b332f3](https://github.com/special-place-administrator/symforge/commit/6b332f3f18484a8e14ed35731961eac98311b18f))
* batch_rename catches path-qualified usages ([c2243ff](https://github.com/special-place-administrator/symforge/commit/c2243ff058e0ca29848272641eed8c27eec47131))
* batch_rename catches path-qualified usages via literal scan ([2824745](https://github.com/special-place-administrator/symforge/commit/282474529928f46e3dec525470244baa3fb68873))
* batch_rename review fixes — atomic rollback, dead code, dedup ([0a7844e](https://github.com/special-place-administrator/symforge/commit/0a7844ee1b8ce77b462f1f6a3b51b53c1ce17a22))
* **bundle:** resolve impl suggestions and dependency-aware limits ([d5bfa6a](https://github.com/special-place-administrator/symforge/commit/d5bfa6aa85e3dfd719340301e1eff01d4bb1c069))
* code review feedback — tests and safety fixes ([c2454ea](https://github.com/special-place-administrator/symforge/commit/c2454ea2bbd1ec0c2f2acb357bd9f158fd101584))
* complete audit remediation — language tests, deferred fixes, dedup ([c04e849](https://github.com/special-place-administrator/symforge/commit/c04e84968e406e1662b5f36fa7df2ae923ab15fe))
* complete parking_lot::RwLock migration across live_index and protocol ([c48d865](https://github.com/special-place-administrator/symforge/commit/c48d865c2e9c717b89da9d446a51f326af5d3052))
* comprehensive codebase audit — 18 bug fixes across parsers, core engine, and protocol ([3b0cd44](https://github.com/special-place-administrator/symforge/commit/3b0cd442841748ebb30e05d2b23d13b57246ee5e))
* compute real line numbers for TOML symbols ([d939caa](https://github.com/special-place-administrator/symforge/commit/d939caa7d3a587efa7482dc9f4790e7b102e15ac))
* compute real line numbers for TOML symbols ([7dd4697](https://github.com/special-place-administrator/symforge/commit/7dd46973f52228193cc98ccb8d01361b75eef808))
* CSS @layer/[@container](https://github.com/container) extraction — use generic at_rule node kind ([97fc47f](https://github.com/special-place-administrator/symforge/commit/97fc47fd201c89888231e21e4f665d919c73b3fc))
* daemon lifecycle hardening — stale lock detection, fast-fail proxy, cleanup (DL1-DL4) ([8350d7e](https://github.com/special-place-administrator/symforge/commit/8350d7e3b5de2bb16d85d69a817ca459fb43e829))
* daemon proxy deadlock under concurrent tool calls + request governor ([541dd68](https://github.com/special-place-administrator/symforge/commit/541dd688e9956d75818733740764320513e9c8ab))
* delete_symbol orphaned docs, diff_symbols code_only, glob auto-prefix ([3b1cc4e](https://github.com/special-place-administrator/symforge/commit/3b1cc4ed6ae8591ca8afc720158f2241cbec80de))
* delete_symbol orphaned docs, diff_symbols code_only, glob auto-prefix ([b793579](https://github.com/special-place-administrator/symforge/commit/b793579b2f1bdfdd7fb266bfa9bf7dd76590ea9e))
* **dependents:** filter false positives from non-pub symbol name collisions ([0bf3c77](https://github.com/special-place-administrator/symforge/commit/0bf3c77b1d41ea7ba383d18b83029ba15f0855a6))
* **diff_symbols:** show omission note in compact mode when files have no symbol changes ([c6eade8](https://github.com/special-place-administrator/symforge/commit/c6eade8fc0770c042c26b9a0b258a7b619537e21))
* **diff_symbols:** skip type keywords in C# const declarations ([00049d2](https://github.com/special-place-administrator/symforge/commit/00049d264058dafbbbb2ab72816cdfc8dd608164))
* edit_within splice range + multi-line block comment detection ([4dd4ea8](https://github.com/special-place-administrator/symforge/commit/4dd4ea84de658b5170d09d42c0200d3bd171ae2b))
* emit strict MCP array schemas for optional list params ([3519470](https://github.com/special-place-administrator/symforge/commit/3519470c2cafc36cd1d4c7e9b4455b8f3020623f))
* explore depth=2 shows symbol-level callers, get_symbol uses tier disambiguation ([9a22035](https://github.com/special-place-administrator/symforge/commit/9a22035872fb0ad58026a9dc50d66f0440e98f4b))
* explore depth=2 shows symbol-level callers, get_symbol uses tier… ([4c1f588](https://github.com/special-place-administrator/symforge/commit/4c1f588fc1bd7282f74251eadb587913f89658a2))
* explore multi-term scoring with enclosing symbol injection ([5f36dab](https://github.com/special-place-administrator/symforge/commit/5f36dab73ac26247945d34f769e182e48e6bfbe6))
* explore text search max_per_file too low for symbol injection ([4a5b67e](https://github.com/special-place-administrator/symforge/commit/4a5b67edf156e27cfe21e1f8e4c0b86fea03ff9e))
* filter explore noise from CONCEPT_MAP self-matching and generic terms ([8addfaa](https://github.com/special-place-administrator/symforge/commit/8addfaaa4646144458ea1c71b1a9fa1de7728826))
* find_dependents resolves workspace crate paths ([418652a](https://github.com/special-place-administrator/symforge/commit/418652a42bd3e1443602cb87cd1eed2d7e4c0574))
* find_dependents resolves workspace crate paths (B4) ([f02819d](https://github.com/special-place-administrator/symforge/commit/f02819db942530bcbb974fe946d05224bb953ab6)), closes [#89](https://github.com/special-place-administrator/symforge/issues/89)
* find_references file count + get_repo_map full path filter ([89cc588](https://github.com/special-place-administrator/symforge/commit/89cc5880c4c7ffb8ed2e09dd9c8bd9d7e573fa52))
* **find_references:** explain why classes/structs have no implementations ([7566e2a](https://github.com/special-place-administrator/symforge/commit/7566e2a3bc9a928d55b6266307738029d63487e9))
* follow_refs shows same-file callers and empty-result signal ([b3acea1](https://github.com/special-place-administrator/symforge/commit/b3acea139692468421ed85ef655ff958baad008d))
* Gemini CLI init writes correct timeout (120000ms) and trust setting ([b8616eb](https://github.com/special-place-administrator/symforge/commit/b8616eb1f5621872e050940b6756c9a04e707668))
* **get_file_content:** explain why zero-symbol files have no matches ([d4420f8](https://github.com/special-place-administrator/symforge/commit/d4420f8df45c949f6bc3be1731eca17fe620c7db))
* get_file_context sections filter masked by 800-byte hook budget ([5ff4c9e](https://github.com/special-place-administrator/symforge/commit/5ff4c9e3031e099d7321c5b906ba3109f031e3f7))
* **get_symbol_context:** auto-resolve path and show empty-references message ([8b4caf5](https://github.com/special-place-administrator/symforge/commit/8b4caf5b49e6ac402744b23eddd1926762421b62))
* Go method names, SCSS $variable extraction, language filter completeness ([4156d41](https://github.com/special-place-administrator/symforge/commit/4156d41d24af8739494482ea4ba868a69fec747d))
* handle SIGTERM for daemon graceful shutdown (C5) ([3faef1f](https://github.com/special-place-administrator/symforge/commit/3faef1f772ef679f137229cc7fc9d47891c132f6))
* index purge on file delete, richer default symbol context, path-scoped implementations ([ec634b5](https://github.com/special-place-administrator/symforge/commit/ec634b5aae1d7dcec5137b70757282efb9c578d2))
* index purge on file delete, richer default symbol context, path-scoped implementations ([1cb084b](https://github.com/special-place-administrator/symforge/commit/1cb084b0444f89d825cae0d2d60e631e0cbd54c5))
* index safety hardening and tool output correctness ([c952759](https://github.com/special-place-administrator/symforge/commit/c952759567b0a1e7a2de4cd56ccb0576eaa792a8))
* index safety hardening and tool output correctness ([59720c5](https://github.com/special-place-administrator/symforge/commit/59720c5fc9e48eccb2fc41d291a804b0a69cbd55))
* **init:** canonicalize SymForge Codex guidance and allowlists ([7680757](https://github.com/special-place-administrator/symforge/commit/76807570e24995dfc05ad6df022cbd1fbab25bfa))
* insert_before uses blank line separator when no doc comments ([2253f7d](https://github.com/special-place-administrator/symforge/commit/2253f7da0c14cb4c6d858442af375e5d8552bebe))
* **kilo:** trigger release for strict-provider compatibility ([a852955](https://github.com/special-place-administrator/symforge/commit/a852955707cc9da1133f9a872d8d7b3b955988e7))
* make SymForge MCP schemas compatible with strict OpenAI clients ([aaa42f2](https://github.com/special-place-administrator/symforge/commit/aaa42f2aa6cb17af2a7d149abd5d0483f8086513))
* non-ASCII panic in doc scanning and deterministic circuit-breaker (CR1, CR2) ([1e52aaf](https://github.com/special-place-administrator/symforge/commit/1e52aaf7468d425fac21371398a631a93d6c5bfe))
* non-blocking cold-start indexing for faster MCP discovery ([acb8743](https://github.com/special-place-administrator/symforge/commit/acb874307fc01eaf162cf76de4cba2dc1e942ba8))
* normalize exact get_file_content paths and backfill mtime_secs in integration fixtures ([fb398b1](https://github.com/special-place-administrator/symforge/commit/fb398b1dcbfdc59055fea328e995bdb1d9ba114c))
* **npm:** keep global auto-init out of workspaces ([1626dfa](https://github.com/special-place-administrator/symforge/commit/1626dfa89a6da5a9e14b0107df3eec7a0b325c61))
* **npm:** persist wrapper install metadata ([eeac029](https://github.com/special-place-administrator/symforge/commit/eeac0298ef08253fdf70042ba5d2f78f142faea2))
* pin CI/release workflows to Rust 1.94.0 matching rust-toolchain.toml ([41d23ab](https://github.com/special-place-administrator/symforge/commit/41d23ab3fd83205773f9289cf95cd142fd2cb1b9))
* pin Rust toolchain to 1.94.0 via rust-toolchain.toml ([fed0e20](https://github.com/special-place-administrator/symforge/commit/fed0e20560de0356cb86bf5dc9319af2867e770c))
* prevent async runtime starvation under concurrent subagent load ([74f1d54](https://github.com/special-place-administrator/symforge/commit/74f1d54f0f26dba97a619fb5b69e645c1d702034))
* prevent async runtime starvation under concurrent subagent load ([2ed134a](https://github.com/special-place-administrator/symforge/commit/2ed134aa34a82f258eb37be4121c341272cc85d6))
* prevent non-ASCII panic in find_qualified_usages (batch_rename crash) ([8555d0c](https://github.com/special-place-administrator/symforge/commit/8555d0ce0b3ed39acf7d170c0878d4e94267a2ef))
* recurse into mixin/function bodies, guard empty at-rule names ([8a8e717](https://github.com/special-place-administrator/symforge/commit/8a8e7178c079078581ac8c6e339128814e16478a))
* reindex from disk after writes, not from in-memory buffer ([d605498](https://github.com/special-place-administrator/symforge/commit/d6054988db18ad6cf82e3a82cca2c054a1c5f52b))
* **release:** add noncommercial licensing and kill-all npm updates ([17354c6](https://github.com/special-place-administrator/symforge/commit/17354c6adba9e75a09bc3929b753881552ec929a))
* rem_euclid for timestamps, generic pub(...) visibility in diff_symbols ([f597c78](https://github.com/special-place-administrator/symforge/commit/f597c78fabcec1ce18b4e20665516cd8fd772537))
* remediate reviewer feedback from external codebase testing ([80303a9](https://github.com/special-place-administrator/symforge/commit/80303a9a9558d05ad281740552fdc95b349270f3))
* replace std::sync::Mutex with parking_lot::Mutex to prevent poison cascades ([04651d0](https://github.com/special-place-administrator/symforge/commit/04651d09f5fccbad4e4ee267b2cf4c2ee953ea44))
* resolve 16 bugs across mtime propagation, line indexing, correctness, and concurrency ([8cfda64](https://github.com/special-place-administrator/symforge/commit/8cfda649bf2bd0a017fa72643bce088f817cd1bc))
* resolve 4 bugs from code review ([31b9a0c](https://github.com/special-place-administrator/symforge/commit/31b9a0c78b5576262c74946adaf00aad8262ebcb))
* resolve 5 tool bugs from hands-on review ([6d11014](https://github.com/special-place-administrator/symforge/commit/6d1101448f993946699028e26ecf8852f81073be))
* restore missing [[package]] header in Cargo.lock after rebase conflict resolution ([67d9327](https://github.com/special-place-administrator/symforge/commit/67d932778c02a9899ffec904560868927604d968))
* revert worker_threads override — spawn_blocking handles concurrency ([a5d5d4e](https://github.com/special-place-administrator/symforge/commit/a5d5d4e77dfd2d438a42ef2161fd1c7111584abd))
* review feedback — Q3 robust name extraction, Q6 UTF-8 safe truncation ([41e17d2](https://github.com/special-place-administrator/symforge/commit/41e17d23a4b4ce9e89d9fdfbceb5ba089a9880a0))
* rewrite open_project_session with double-checked locking (C6) ([b04b0d0](https://github.com/special-place-administrator/symforge/commit/b04b0d099fb035ca1bac9c76c49d542cae1d8102))
* search_symbols file count + find_references missing cross-file type refs ([8d40874](https://github.com/special-place-administrator/symforge/commit/8d4087446f8f7c980f5e5abe6b16366e6cc5f697))
* security patches, parser improvements, parallelism fixes, and review follow-ups ([2b1d5cb](https://github.com/special-place-administrator/symforge/commit/2b1d5cbafed5100ea833d0f4b41da41b1d87cb27))
* show_line_numbers works with around_symbol and around_match (B3) ([4befe8a](https://github.com/special-place-administrator/symforge/commit/4befe8a8f8e734e722088632c23ac81489bf42ce))
* sidecar reliability + reviewer feedback remediation ([8b41990](https://github.com/special-place-administrator/symforge/commit/8b419904451053df06d82f06ba7921f435395af0))
* surface tool panics as immediate error responses instead of stalls ([31ae935](https://github.com/special-place-administrator/symforge/commit/31ae935642876711383897ba3b779ea4c2dc7b52))
* Swift enum/extension/protocol detection and Angular template robustness ([af34df2](https://github.com/special-place-administrator/symforge/commit/af34df266b7cb34ba4dbd24853b585554bba7308))
* symbol kind filter accepts semantic aliases (variable, function, etc.) ([2e80fb5](https://github.com/special-place-administrator/symforge/commit/2e80fb5cd96b441e256e4a7c7afb5fad20fbbfbe))
* **test:** update assertion for changed zero-symbol message ([90a5722](https://github.com/special-place-administrator/symforge/commit/90a57229f697bfc541adc4d58ea35f1f2dc53295))
* thread LineEnding through all edit helpers for CRLF preservation (C1) ([dda40b4](https://github.com/special-place-administrator/symforge/commit/dda40b4c0c8a99259a93af4c9ff65bb696e9e337))
* update installer test assertion for execFileSyncFn version check ([f6ed05d](https://github.com/special-place-administrator/symforge/commit/f6ed05dd601105a4a3249cf2844b4da91210c560))
* update rollback tests for tempfile-based atomic writes ([548c2bb](https://github.com/special-place-administrator/symforge/commit/548c2bbede27be2a233fe35a2d7f6b8aa0aee45b))
* use unique temp files in atomic_write_file (C3) ([dddcb16](https://github.com/special-place-administrator/symforge/commit/dddcb16eb85dc294354691e9fc470adbca5ce9bd))
* UX improvements from third review ([648218f](https://github.com/special-place-administrator/symforge/commit/648218fe4b70378133ec115dd93cd5a089b44bbc))
* validate splice overlap in batch_rename (C4) ([0c80b74](https://github.com/special-place-administrator/symforge/commit/0c80b74903261a09837a7038998bf3d61898d274))
* watcher recv_timeout blocks tokio worker — use try_recv + async sleep ([a4b7d34](https://github.com/special-place-administrator/symforge/commit/a4b7d34db100eac9528325f6f3bdbdd58827d54d))
* wave 1 audit remediation — 12 safety and correctness fixes ([b02bd12](https://github.com/special-place-administrator/symforge/commit/b02bd1203ba78ee404e204dda80ae54328ba3642))
* wave 2 audit remediation — 10 reliability and consistency fixes ([a293819](https://github.com/special-place-administrator/symforge/commit/a2938196992b09c8ddb2a0fc40a732ff499627e0))
* wave 3 audit remediation — polish, docs, and remaining fixes ([c7c2ba8](https://github.com/special-place-administrator/symforge/commit/c7c2ba8f6129565f16a3346026ae35606f8f60f5))
* widen common-name warning in find_references to trigger on ref c… ([32b22b4](https://github.com/special-place-administrator/symforge/commit/32b22b432d54e1a02fced916ebfbdb08d21b8c1a))
* widen common-name warning in find_references to trigger on ref count alone ([2c3cc4b](https://github.com/special-place-administrator/symforge/commit/2c3cc4b472d1df4645b3008d32451ffe1a104082))
* wrap daemon sidecar handlers with governor + spawn_blocking ([d665e41](https://github.com/special-place-administrator/symforge/commit/d665e415a5f889229ef7c5dc8a18a4c9cadc36bd))
* wrap env var manipulation in unsafe blocks for Rust 2024 edition compliance ([c363499](https://github.com/special-place-administrator/symforge/commit/c3634999e2c91fcbc57a2fb92decc5f6a217a77f))
* wrap repair_file_indices in catch_unwind to prevent double-panic abort ([e2d2e97](https://github.com/special-place-administrator/symforge/commit/e2d2e976f4bef08ca678ad5e2a2142f5f5c48f2a))


### Performance Improvements

* incremental reverse index updates on file mutation ([e85c445](https://github.com/special-place-administrator/symforge/commit/e85c445b7d7e017a961e4de5da851a6ca0e0cd01))

## [3.1.5](https://github.com/special-place-administrator/symforge/compare/v3.1.4...v3.1.5) (2026-03-25)


### Bug Fixes

* emit strict MCP array schemas for optional list params ([3519470](https://github.com/special-place-administrator/symforge/commit/3519470c2cafc36cd1d4c7e9b4455b8f3020623f))
* make SymForge MCP schemas compatible with strict OpenAI clients ([aaa42f2](https://github.com/special-place-administrator/symforge/commit/aaa42f2aa6cb17af2a7d149abd5d0483f8086513))

## [3.1.4](https://github.com/special-place-administrator/symforge/compare/v3.1.3...v3.1.4) (2026-03-23)


### Bug Fixes

* add panic hook to clean up sidecar port files on crash ([6758696](https://github.com/special-place-administrator/symforge/commit/6758696a02d052d6646721629a51c67ee8978f93))
* replace std::sync::Mutex with parking_lot::Mutex to prevent poison cascades ([04651d0](https://github.com/special-place-administrator/symforge/commit/04651d09f5fccbad4e4ee267b2cf4c2ee953ea44))
* sidecar reliability + reviewer feedback remediation ([8b41990](https://github.com/special-place-administrator/symforge/commit/8b419904451053df06d82f06ba7921f435395af0))
* wrap daemon sidecar handlers with governor + spawn_blocking ([d665e41](https://github.com/special-place-administrator/symforge/commit/d665e415a5f889229ef7c5dc8a18a4c9cadc36bd))
* wrap repair_file_indices in catch_unwind to prevent double-panic abort ([e2d2e97](https://github.com/special-place-administrator/symforge/commit/e2d2e976f4bef08ca678ad5e2a2142f5f5c48f2a))

## [3.1.3](https://github.com/special-place-administrator/symforge/compare/v3.1.2...v3.1.3) (2026-03-22)


### Bug Fixes

* explore depth=2 shows symbol-level callers, get_symbol uses tier disambiguation ([9a22035](https://github.com/special-place-administrator/symforge/commit/9a22035872fb0ad58026a9dc50d66f0440e98f4b))
* explore depth=2 shows symbol-level callers, get_symbol uses tier… ([4c1f588](https://github.com/special-place-administrator/symforge/commit/4c1f588fc1bd7282f74251eadb587913f89658a2))

## [3.1.2](https://github.com/special-place-administrator/symforge/compare/v3.1.1...v3.1.2) (2026-03-21)


### Bug Fixes

* widen common-name warning in find_references to trigger on ref c… ([32b22b4](https://github.com/special-place-administrator/symforge/commit/32b22b432d54e1a02fced916ebfbdb08d21b8c1a))
* widen common-name warning in find_references to trigger on ref count alone ([2c3cc4b](https://github.com/special-place-administrator/symforge/commit/2c3cc4b472d1df4645b3008d32451ffe1a104082))

## [3.1.1](https://github.com/special-place-administrator/symforge/compare/v3.1.0...v3.1.1) (2026-03-21)


### Bug Fixes

* add NOT-for tips to 5 tool descriptions missing them ([14a8fad](https://github.com/special-place-administrator/symforge/commit/14a8fad0de46c1b3aa35711a8bbda3f8efee2c94))

## [3.1.0](https://github.com/special-place-administrator/symforge/compare/v3.0.1...v3.1.0) (2026-03-21)


### Features

* 4 UX improvements from external review feedback (Wave 1) ([430a86a](https://github.com/special-place-administrator/symforge/commit/430a86a4fad65c9725f21037d070349e165f8cee))
* 4 UX improvements from external review feedback (Wave 2) ([0e773e6](https://github.com/special-place-administrator/symforge/commit/0e773e603ee51178d8cc1e36a851ada55c26e9f6))

## [3.0.1](https://github.com/special-place-administrator/symforge/compare/v3.0.0...v3.0.1) (2026-03-21)


### Bug Fixes

* 4 display/UX improvements in search, outline, repo_map, and get_symbol ([b3a449c](https://github.com/special-place-administrator/symforge/commit/b3a449c81a0802070b035cc41f8e44b46ad50a50))

## [3.0.0](https://github.com/special-place-administrator/symforge/compare/v2.0.11...v3.0.0) (2026-03-20)


### ⚠ BREAKING CHANGES

* Line numbers in search_symbols, get_symbol_context, trace_symbol, inspect_match, and sidecar endpoints shift from 0-indexed to 1-indexed. Clients parsing these outputs numerically must account for the +1 change.
* rename Tokenizor → SymForge

### Features

* **01-01:** implement kind-tier disambiguation in resolve_symbol_selector ([2e11ac4](https://github.com/special-place-administrator/symforge/commit/2e11ac4985e690e034da2982fcf3b900d734d30b))
* **02-01:** hook diagnostics — verbose mode, port-missing vs stale, one-time hint ([4547428](https://github.com/special-place-administrator/symforge/commit/4547428aeb984e727947ea94a3f0e40451060216))
* add .env file extractor ([44386b1](https://github.com/special-place-administrator/symforge/commit/44386b17adfb95f45372f2cd850588e1cf475304))
* add AdmissionTier enum and size threshold constants ([48cc242](https://github.com/special-place-administrator/symforge/commit/48cc242852a06b463119757408b911b41efcf493))
* add binary content sniff with NUL, UTF-8, and control-byte heuristics ([e7bd071](https://github.com/special-place-administrator/symforge/commit/e7bd0713957a611e0fabd42f3f6c0e68b042782f))
* add ConfigExtractor trait, EditCapability enum, key escaping ([a46f029](https://github.com/special-place-administrator/symforge/commit/a46f0299a62540e5d83c6665bae1b3125f92e955))
* add depth parameter to explore for enriched symbol analysis ([a81fdad](https://github.com/special-place-administrator/symforge/commit/a81fdad79b2ff06b96e9e841041e617675182652))
* add doc_byte_range field to SymbolRecord ([5699030](https://github.com/special-place-administrator/symforge/commit/569903096ad933cb1099afa0688de821aae9c6d2))
* add DocCommentSpec and scan_doc_range algorithm ([61ab5bb](https://github.com/special-place-administrator/symforge/commit/61ab5bb1ddda789f0e69a5f27181ab54a76d4e02))
* add extension denylist for admission control ([6159487](https://github.com/special-place-administrator/symforge/commit/6159487c7468fcb037ae2ed6a603eeb9c56c02b9))
* add first-class config file indexing and gated edit support for JSON/TOML/YAML/Markdown/.env ([4bbac75](https://github.com/special-place-administrator/symforge/commit/4bbac7599509e62fbd4bc94551eddc277fc8d68f))
* add frontend asset parsing (HTML, CSS, SCSS) ([a91b625](https://github.com/special-place-administrator/symforge/commit/a91b625739c997da8b0a1e5f8cf41b46979aeb65))
* add git2 library wrapper for in-process git operations ([dc5e146](https://github.com/special-place-administrator/symforge/commit/dc5e146cccc1a8f78af7916104cf9ae87c2ab375))
* add Html, Css, Scss to LanguageId with extension mapping ([283c592](https://github.com/special-place-administrator/symforge/commit/283c59214990c6f316247830c271d868be86a701))
* add JSON key-path extractor ([a3485d3](https://github.com/special-place-administrator/symforge/commit/a3485d3ef4af680770036df9b1f09d3f243509c3))
* add Json/Toml/Yaml/Markdown/Env to LanguageId, Key/Section to SymbolKind, is_config to FileClassification ([7ccd265](https://github.com/special-place-administrator/symforge/commit/7ccd2650cc9ae88018f15fe7968914e3bdb8aada))
* add LineEnding detection and normalization helpers (C1 prep) ([a82a727](https://github.com/special-place-administrator/symforge/commit/a82a72763a9060650553c68da33a0e2d5bd8dc95))
* add Markdown section extractor ([cc1a128](https://github.com/special-place-administrator/symforge/commit/cc1a128ff48908ee6828476ef951058f09c15ace))
* add match-occurrence retrieval and watcher reconciliation health reporting ([5043a5a](https://github.com/special-place-administrator/symforge/commit/5043a5a64e74d7edc43a6f087572837ae2b7d501))
* add module-path boosting to explore (Phase 0) ([2f7dac0](https://github.com/special-place-administrator/symforge/commit/2f7dac03d228beb673c16c418d78815a5e145619))
* add per-language DocCommentSpec and wire into push_symbol ([5a0fff2](https://github.com/special-place-administrator/symforge/commit/5a0fff26d9020c5aefe02d4a319727ffc99121ff))
* add routing hint, code_only flag, and update stale tool descriptions ([b941eff](https://github.com/special-place-administrator/symforge/commit/b941effdef0b608b01bb6394330f65459107f403))
* add SkippedFile struct and store integration for admission tiers ([b94aeeb](https://github.com/special-place-administrator/symforge/commit/b94aeeb8758ccce92733fefc74a97858b6ccf978))
* add TOML key-path extractor ([932b977](https://github.com/special-place-administrator/symforge/commit/932b977e402b8f5503988efeba135bf8dea06873))
* add tooling preference guide and challenge line to README ([8cd028c](https://github.com/special-place-administrator/symforge/commit/8cd028cd320d62b75af84da1614955f630d0a07d))
* add tree-sitter-html, tree-sitter-css, tree-sitter-scss dependencies ([3be5ee3](https://github.com/special-place-administrator/symforge/commit/3be5ee3dd9544cd9ff03e8d5a3dfe579764547bb))
* add unified edit_capability_for_language, rename check_edit_capability ([1742a17](https://github.com/special-place-administrator/symforge/commit/1742a1744842f376c611a7ab8b5cd24e7d214803))
* add YAML key-path extractor with serde_yml ([c5919e2](https://github.com/special-place-administrator/symforge/commit/c5919e20ddc5707889e32b764bf5afdac58ed1fb))
* **adoption:** add hook outcome metrics ([cce4473](https://github.com/special-place-administrator/symforge/commit/cce4473e5024ade6de5f5eea2b6daef87ff38c2e))
* **adoption:** add workflow sidecar adapters ([143ac0b](https://github.com/special-place-administrator/symforge/commit/143ac0bfac5f09a978e4f85bc70c75f2028a0477))
* **adoption:** define owned workflows for hooks ([0185310](https://github.com/special-place-administrator/symforge/commit/0185310fdbae3fded168d5a4249792372f666234))
* **adoption:** steer protocol read workflows ([106cdda](https://github.com/special-place-administrator/symforge/commit/106cddaec9ecb7f0f1a82dae22cb54d95e942ff8))
* **adoption:** tighten hook routing for source workflows ([5b9426a](https://github.com/special-place-administrator/symforge/commit/5b9426a9aa3f6f02f3f27575602bb35f1b74a8f9))
* aggregate token savings across tool handlers ([25343e9](https://github.com/special-place-administrator/symforge/commit/25343e9b20774d3489ca9610955ca81aeda38e5b))
* analyze_file_impact shows clear status taxonomy (U4) ([263834f](https://github.com/special-place-administrator/symforge/commit/263834f3d8dd2a4c22911eed69a506edb7c13bd6))
* batch_edit dry_run mode (U5) ([4166196](https://github.com/special-place-administrator/symforge/commit/41661963168aced0d37c7931628c3dcf49f6b550))
* batch_rename supplemental qualified path scan with confidence classification ([e75f2d4](https://github.com/special-place-administrator/symforge/commit/e75f2d40d657ea668660d3160c884feaf396ec96))
* bump index snapshot version to 3 for doc_byte_range ([c002fcc](https://github.com/special-place-administrator/symforge/commit/c002fccfe02f569a28b62615433d99ea7a3be1e0))
* clean npm cache after install to reclaim disk space ([b1c4a35](https://github.com/special-place-administrator/symforge/commit/b1c4a353fc1d1985c31e363d1be22f7f4e17a440))
* concept+remainder merging in explore ([c6e93bd](https://github.com/special-place-administrator/symforge/commit/c6e93bd04ea9035a9c3a9ab279539f9ebb8ba1d1))
* config file parsing — all extractors, pipeline integration, edit gating, test fixes ([bde2f3d](https://github.com/special-place-administrator/symforge/commit/bde2f3d1a80bdd72cc22ed10d227963e4a651d44))
* **config:** add structured syntax diagnostics ([7360beb](https://github.com/special-place-administrator/symforge/commit/7360bebb290e50bc65fee0a63ef5118cdc72117c))
* daemon fallback, callee dedup, token budget, search defaults ([d13e76b](https://github.com/special-place-administrator/symforge/commit/d13e76b77308b16d42bf721400f10ef6215cc896))
* edit tools use doc_byte_range for splice boundaries ([cee3ff2](https://github.com/special-place-administrator/symforge/commit/cee3ff29d43078448555b4479a4de399d9731b9e))
* **edit:** add dry_run to replace_symbol_body, insert_symbol, delete_symbol, edit_within_symbol ([1f401d8](https://github.com/special-place-administrator/symforge/commit/1f401d82444bf19bd86746b2346b8aa3082f9880))
* **edit:** add Tier 2 batch tools — batch_edit, batch_rename, batch_insert ([7090b15](https://github.com/special-place-administrator/symforge/commit/7090b15f23de9dd2813c87d6d2ce3619aaef8c77))
* **edit:** Tier 2 batch tools — batch_edit, batch_rename, batch_insert ([859271d](https://github.com/special-place-administrator/symforge/commit/859271d7a1b7f2954335002e2aa3c8588cae2109))
* **edit:** track item byte ranges on symbols ([da3294c](https://github.com/special-place-administrator/symforge/commit/da3294c623589382bfa8dd2311944d868a6804e7))
* expand CONCEPT_MAP and add word-boundary matching ([f94e07d](https://github.com/special-place-administrator/symforge/commit/f94e07dc29cb51f2055cf05ebea91946f02f1f1a))
* explore filters noise by default (U1) ([f14b702](https://github.com/special-place-administrator/symforge/commit/f14b702b0a68ba6c88b5c96327cbdf5d701e5d72))
* **find_dependents:** show symbol names in mermaid and dot edge labels ([e358b77](https://github.com/special-place-administrator/symforge/commit/e358b77697162cd859fd41f72a301ee23f64d5f3))
* gate edit tools by config file EditCapability ([7613d11](https://github.com/special-place-administrator/symforge/commit/7613d112cfa8c688c85d498808c4f7c740fcb9ce))
* get_file_content falls back to raw disk read for non-source files ([9bf8ba5](https://github.com/special-place-administrator/symforge/commit/9bf8ba5cdc7811b1d24c340d78880a01510b8130))
* get_file_content mode enum for clearer API (U10) ([244be75](https://github.com/special-place-administrator/symforge/commit/244be753b08275b80f3bd1d8a11214a74f642f03))
* **get_repo_map:** paginate detail=full output with max_files parameter ([8c15c5d](https://github.com/special-place-administrator/symforge/commit/8c15c5d2bc55768123a754fa6a74c23bb9b6c131))
* git churn in ranking, expanded guidance blocks, improved tool descriptions ([4cf1e6e](https://github.com/special-place-administrator/symforge/commit/4cf1e6e782d79e52554c23aae98590fb5a60feb5))
* health shows partial parse file paths (U8) ([8560114](https://github.com/special-place-administrator/symforge/commit/856011485f82605d41e93651748bf64db1486c91))
* **health:** list failed files with error messages in health report ([7306089](https://github.com/special-place-administrator/symforge/commit/73060890c96058223dd04dffd91b06087fb4dd1a))
* implement admission gate with tiered file classification ([9e69e23](https://github.com/special-place-administrator/symforge/commit/9e69e238f50b3364545fa3844cbb5b03ae7ad925))
* implement CSS symbol extractor with tests ([39719f4](https://github.com/special-place-administrator/symforge/commit/39719f4962657e824f9a82b9c8040be48af71cfd))
* implement HTML/Angular symbol extractor with tests ([4627b52](https://github.com/special-place-administrator/symforge/commit/4627b520009e2c8395f39593644499cae428fe75))
* implement SCSS symbol extractor with tests ([2112b1a](https://github.com/special-place-administrator/symforge/commit/2112b1a7776db40d5d63ccd12da753fba085aaa9))
* improve explore relevance ranking (Q1) ([5b829ca](https://github.com/special-place-administrator/symforge/commit/5b829cab9138885daf8479b3fb3a594bc35838d5))
* include doc comments in symbol body extraction ([679682b](https://github.com/special-place-administrator/symforge/commit/679682b03d9a9548b8b67639c3257b6a5a63ff9c))
* **index:** Sprint 0 — index freshness guarantee via mtime tracking ([29d60d6](https://github.com/special-place-administrator/symforge/commit/29d60d6fe0e83f3c79856c38796bc02c62f62bea))
* **init:** add alwaysAllow to Claude MCP entry and expand CLAUDE.md guidance ([4ee5f53](https://github.com/special-place-administrator/symforge/commit/4ee5f535546e829850c6136b5785bd56b23c7732))
* **init:** harden client guidance rollout ([f30667c](https://github.com/special-place-administrator/symforge/commit/f30667ce885ba5040a4a40751b7401080fad8977))
* integrate config extractors into parsing pipeline ([961c25b](https://github.com/special-place-administrator/symforge/commit/961c25b36a75ab4ea033ce5921f4368ab41a4495))
* **json:** add JSONC comment stripping for tsconfig.json support ([c3c208f](https://github.com/special-place-administrator/symforge/commit/c3c208fb496449efe2cd14a7ee82562bd4088df9))
* lenient vec deserializer, semantic search ranking, Kilo Code init, SymForge rename plan ([c048274](https://github.com/special-place-administrator/symforge/commit/c04827422bb02a04ff4222864b0c09ff014ca70d))
* per-tool call counters in health output (U9) ([d41bfb5](https://github.com/special-place-administrator/symforge/commit/d41bfb5730d07b2b0271ee1947eec0306f07375c))
* PreToolUse hook intercepts Grep/Read/Glob/Edit with Tokenizor suggestions ([1c78000](https://github.com/special-place-administrator/symforge/commit/1c780008662d9fb1c5cf1d7e573df64e04a23807))
* PreToolUse hook now intercepts config files for Tokenizor suggestions ([ee88bff](https://github.com/special-place-administrator/symforge/commit/ee88bff2f5341e026cbed90b6da7a1dcaaef33eb))
* quality improvements from 3-project eval (Q1-Q6) ([8d23ff4](https://github.com/special-place-administrator/symforge/commit/8d23ff4749250d4ad85f12324280543fd8c5e403))
* quality improvements from eval feedback (Q3-Q6) ([79ac714](https://github.com/special-place-administrator/symforge/commit/79ac714eb67a2d504be76a4beec7479cfe154385))
* rename Tokenizor → SymForge ([6366cd0](https://github.com/special-place-administrator/symforge/commit/6366cd0c7f51bc496cceb6ae255e22d95f109183))
* replace git CLI with git2 library in tools and diff_symbols ([db3824a](https://github.com/special-place-administrator/symforge/commit/db3824aff0197cdc7408a82d71add37e6ae2b2e2))
* replace git log CLI with git2 library in temporal analysis ([f6877eb](https://github.com/special-place-administrator/symforge/commit/f6877ebc81e3d8f6a6ebc6001cdbecc29979292c))
* richer verbosity=signature includes visibility and return type (U6) ([eef2926](https://github.com/special-place-administrator/symforge/commit/eef2926f057e3020200bb13cc1dd47b9ee9bf76e))
* RTK adoption milestone — symbol disambiguation tests, hook diagnostics, docs links ([9bc3ead](https://github.com/special-place-administrator/symforge/commit/9bc3ead5c49813998a9987b3e2066398313d48db))
* search_symbols browse mode without query (U2) ([3326342](https://github.com/special-place-administrator/symforge/commit/33263428425acd01a9cfba460d96d0b5534257b5))
* **search_text:** annotate which term matched in OR-term searches ([e53a7f7](https://github.com/special-place-administrator/symforge/commit/e53a7f748e55afe0983d4710b6375edc01058397))
* show Tier 2 tags and Tier 3 footer in repo_map ([05d23eb](https://github.com/special-place-administrator/symforge/commit/05d23eb7b23c06c607e6adacac00ae7edbb2c7dc))
* Sprint 14 — trust fixes + tiered admission control ([b7a9296](https://github.com/special-place-administrator/symforge/commit/b7a92963b3f9c55be08e73e04eba6bd70901b1bf))
* update README for 24 tools, add CLAUDE.md, rename prompts to tokenizor-* prefix ([949738f](https://github.com/special-place-administrator/symforge/commit/949738f88ce47fa3ede4a5e919127787678017bb))
* wire admission gate into discovery walk ([51c73f7](https://github.com/special-place-administrator/symforge/commit/51c73f7b125d13a88179d9e1e2cf535e28839888))
* wire HTML, CSS, SCSS extractors into parsing pipeline ([e740f94](https://github.com/special-place-administrator/symforge/commit/e740f947007acee5db43a321bb38152e1fed63cf))


### Bug Fixes

* 26 bug fixes across parsers, protocol, indexing, sidecar, and npm ([b2abebc](https://github.com/special-place-administrator/symforge/commit/b2abebc4710580cdb62fe984809c4ddc949cd8a6))
* add 'burst' to file watching concept symbol_queries ([930d8e8](https://github.com/special-place-administrator/symforge/commit/930d8e87b053af0c1035e6518ca8b0c3ea46b1ee))
* add exe/dll/so/dylib/class to denylist (C2-lite) ([14d0459](https://github.com/special-place-administrator/symforge/commit/14d04593df00b7cbc92643aeb5c7109026a045cb))
* add missing gitignore/noise_class field initializers across codebase ([c8088f9](https://github.com/special-place-administrator/symforge/commit/c8088f9f0953b004e015c2a707db89dae3597ced))
* add missing sibling_limit/overflow fields to initializers ([b25f4a5](https://github.com/special-place-administrator/symforge/commit/b25f4a5a34a007ad9a56757cd1a62ce7c9f92157))
* add total hit limit to find_references ([d592e13](https://github.com/special-place-administrator/symforge/commit/d592e136df4d78c04be59c6a3e73edc7d1fad2c2))
* address all actionable feedback from 3 external code reviews ([61d2757](https://github.com/special-place-administrator/symforge/commit/61d2757a8b9bbc425b73eec512dc75c470be630d))
* address review findings — diff_symbols filter, search prefix matching, impact messaging, chunk line numbers ([44298df](https://github.com/special-place-administrator/symforge/commit/44298df66c3b742f2736fcd33151884b2118cbe6))
* address review findings — OR search terms, range validation, depth 3, schema docs, insert spacing, token counter ([249f987](https://github.com/special-place-administrator/symforge/commit/249f9876196de831e1dc5d6a34b8dd5cf284e1f1))
* around_line error, diff note, language-scoped warnings, dry-run ([a6a5f70](https://github.com/special-place-administrator/symforge/commit/a6a5f701fc1bfb56f7e13cb01f732383e101950a))
* around_symbol returns full indexed symbol span (B2) ([3b06c2a](https://github.com/special-place-administrator/symforge/commit/3b06c2a735ad3edd0ac691851a944d66797b06f9))
* auto-correct double-escaped regex patterns in search_text ([e98cd4d](https://github.com/special-place-administrator/symforge/commit/e98cd4d6671e129b1bc775ec4dde28129931b22e))
* auto-indent replace_symbol_body + update edit tool descriptions ([a113c7b](https://github.com/special-place-administrator/symforge/commit/a113c7b5444656cb3935a22defdede73ba538c2f))
* auto-indent replace_symbol_body + update edit tool descriptions ([d1d22ca](https://github.com/special-place-administrator/symforge/commit/d1d22ca3b26b59fcd107ad62e294abe10a0de678))
* auto-indent replace_symbol_body + update edit tool descriptions ([39f8fec](https://github.com/special-place-administrator/symforge/commit/39f8fec7b95ccdb2d383c9089f6d267f4a86b69c))
* auto-indent replace_symbol_body + update edit tool descriptions ([a021b5b](https://github.com/special-place-administrator/symforge/commit/a021b5bd22ea75be5cb3e0599c8abbb2c0c1011a))
* batch_edit dry_run byte count + auto-detect regex in search_text ([29474c2](https://github.com/special-place-administrator/symforge/commit/29474c21bd33b1da6858bdbb4179eaa3ac9611a1))
* batch_edit shows ROLLED BACK message on failure (B4) ([3ab8358](https://github.com/special-place-administrator/symforge/commit/3ab83587c7bbee77bd1f1cfe1b1980066630da8f))
* batch_insert no extra blank line before function (B1) ([3409548](https://github.com/special-place-administrator/symforge/commit/34095482b8275811cb5373003e367c0b07dcfec0))
* batch_rename atomic rollback on failure, batch_edit/batch_insert best-effort with correct index state ([6b332f3](https://github.com/special-place-administrator/symforge/commit/6b332f3f18484a8e14ed35731961eac98311b18f))
* batch_rename catches path-qualified usages ([c2243ff](https://github.com/special-place-administrator/symforge/commit/c2243ff058e0ca29848272641eed8c27eec47131))
* batch_rename catches path-qualified usages via literal scan ([2824745](https://github.com/special-place-administrator/symforge/commit/282474529928f46e3dec525470244baa3fb68873))
* batch_rename review fixes — atomic rollback, dead code, dedup ([0a7844e](https://github.com/special-place-administrator/symforge/commit/0a7844ee1b8ce77b462f1f6a3b51b53c1ce17a22))
* **bundle:** resolve impl suggestions and dependency-aware limits ([d5bfa6a](https://github.com/special-place-administrator/symforge/commit/d5bfa6aa85e3dfd719340301e1eff01d4bb1c069))
* code review feedback — tests and safety fixes ([c2454ea](https://github.com/special-place-administrator/symforge/commit/c2454ea2bbd1ec0c2f2acb357bd9f158fd101584))
* complete audit remediation — language tests, deferred fixes, dedup ([c04e849](https://github.com/special-place-administrator/symforge/commit/c04e84968e406e1662b5f36fa7df2ae923ab15fe))
* complete parking_lot::RwLock migration across live_index and protocol ([c48d865](https://github.com/special-place-administrator/symforge/commit/c48d865c2e9c717b89da9d446a51f326af5d3052))
* comprehensive codebase audit — 18 bug fixes across parsers, core engine, and protocol ([3b0cd44](https://github.com/special-place-administrator/symforge/commit/3b0cd442841748ebb30e05d2b23d13b57246ee5e))
* compute real line numbers for TOML symbols ([d939caa](https://github.com/special-place-administrator/symforge/commit/d939caa7d3a587efa7482dc9f4790e7b102e15ac))
* compute real line numbers for TOML symbols ([7dd4697](https://github.com/special-place-administrator/symforge/commit/7dd46973f52228193cc98ccb8d01361b75eef808))
* CSS @layer/[@container](https://github.com/container) extraction — use generic at_rule node kind ([97fc47f](https://github.com/special-place-administrator/symforge/commit/97fc47fd201c89888231e21e4f665d919c73b3fc))
* daemon lifecycle hardening — stale lock detection, fast-fail proxy, cleanup (DL1-DL4) ([8350d7e](https://github.com/special-place-administrator/symforge/commit/8350d7e3b5de2bb16d85d69a817ca459fb43e829))
* daemon proxy deadlock under concurrent tool calls + request governor ([541dd68](https://github.com/special-place-administrator/symforge/commit/541dd688e9956d75818733740764320513e9c8ab))
* delete_symbol orphaned docs, diff_symbols code_only, glob auto-prefix ([3b1cc4e](https://github.com/special-place-administrator/symforge/commit/3b1cc4ed6ae8591ca8afc720158f2241cbec80de))
* delete_symbol orphaned docs, diff_symbols code_only, glob auto-prefix ([b793579](https://github.com/special-place-administrator/symforge/commit/b793579b2f1bdfdd7fb266bfa9bf7dd76590ea9e))
* **dependents:** filter false positives from non-pub symbol name collisions ([0bf3c77](https://github.com/special-place-administrator/symforge/commit/0bf3c77b1d41ea7ba383d18b83029ba15f0855a6))
* **diff_symbols:** show omission note in compact mode when files have no symbol changes ([c6eade8](https://github.com/special-place-administrator/symforge/commit/c6eade8fc0770c042c26b9a0b258a7b619537e21))
* **diff_symbols:** skip type keywords in C# const declarations ([00049d2](https://github.com/special-place-administrator/symforge/commit/00049d264058dafbbbb2ab72816cdfc8dd608164))
* disable git2 SSH/HTTPS features to remove OpenSSL dependency ([0167936](https://github.com/special-place-administrator/symforge/commit/0167936069c2481cdbb07fb4e4bb5acdbd483131))
* edit_within splice range + multi-line block comment detection ([4dd4ea8](https://github.com/special-place-administrator/symforge/commit/4dd4ea84de658b5170d09d42c0200d3bd171ae2b))
* explore multi-term scoring with enclosing symbol injection ([5f36dab](https://github.com/special-place-administrator/symforge/commit/5f36dab73ac26247945d34f769e182e48e6bfbe6))
* explore text search max_per_file too low for symbol injection ([4a5b67e](https://github.com/special-place-administrator/symforge/commit/4a5b67edf156e27cfe21e1f8e4c0b86fea03ff9e))
* filter explore noise from CONCEPT_MAP self-matching and generic terms ([8addfaa](https://github.com/special-place-administrator/symforge/commit/8addfaaa4646144458ea1c71b1a9fa1de7728826))
* find_dependents follows pub use re-export chains for Rust modules ([a48aee2](https://github.com/special-place-administrator/symforge/commit/a48aee2b7180dc0b669f72b8b94f4e36b0284e0a))
* find_dependents resolves workspace crate paths ([418652a](https://github.com/special-place-administrator/symforge/commit/418652a42bd3e1443602cb87cd1eed2d7e4c0574))
* find_dependents resolves workspace crate paths (B4) ([f02819d](https://github.com/special-place-administrator/symforge/commit/f02819db942530bcbb974fe946d05224bb953ab6)), closes [#89](https://github.com/special-place-administrator/symforge/issues/89)
* find_references file count + get_repo_map full path filter ([89cc588](https://github.com/special-place-administrator/symforge/commit/89cc5880c4c7ffb8ed2e09dd9c8bd9d7e573fa52))
* **find_references:** explain why classes/structs have no implementations ([7566e2a](https://github.com/special-place-administrator/symforge/commit/7566e2a3bc9a928d55b6266307738029d63487e9))
* follow_refs shows same-file callers and empty-result signal ([b3acea1](https://github.com/special-place-administrator/symforge/commit/b3acea139692468421ed85ef655ff958baad008d))
* Gemini CLI init writes correct timeout (120000ms) and trust setting ([b8616eb](https://github.com/special-place-administrator/symforge/commit/b8616eb1f5621872e050940b6756c9a04e707668))
* **get_file_content:** explain why zero-symbol files have no matches ([d4420f8](https://github.com/special-place-administrator/symforge/commit/d4420f8df45c949f6bc3be1731eca17fe620c7db))
* get_file_context sections filter masked by 800-byte hook budget ([5ff4c9e](https://github.com/special-place-administrator/symforge/commit/5ff4c9e3031e099d7321c5b906ba3109f031e3f7))
* **get_symbol_context:** auto-resolve path and show empty-references message ([8b4caf5](https://github.com/special-place-administrator/symforge/commit/8b4caf5b49e6ac402744b23eddd1926762421b62))
* Go method names, SCSS $variable extraction, language filter completeness ([4156d41](https://github.com/special-place-administrator/symforge/commit/4156d41d24af8739494482ea4ba868a69fec747d))
* handle SIGTERM for daemon graceful shutdown (C5) ([3faef1f](https://github.com/special-place-administrator/symforge/commit/3faef1f772ef679f137229cc7fc9d47891c132f6))
* index purge on file delete, richer default symbol context, path-scoped implementations ([ec634b5](https://github.com/special-place-administrator/symforge/commit/ec634b5aae1d7dcec5137b70757282efb9c578d2))
* index purge on file delete, richer default symbol context, path-scoped implementations ([1cb084b](https://github.com/special-place-administrator/symforge/commit/1cb084b0444f89d825cae0d2d60e631e0cbd54c5))
* index safety hardening and tool output correctness ([c952759](https://github.com/special-place-administrator/symforge/commit/c952759567b0a1e7a2de4cd56ccb0576eaa792a8))
* index safety hardening and tool output correctness ([59720c5](https://github.com/special-place-administrator/symforge/commit/59720c5fc9e48eccb2fc41d291a804b0a69cbd55))
* **init:** canonicalize SymForge Codex guidance and allowlists ([7680757](https://github.com/special-place-administrator/symforge/commit/76807570e24995dfc05ad6df022cbd1fbab25bfa))
* insert_before uses blank line separator when no doc comments ([2253f7d](https://github.com/special-place-administrator/symforge/commit/2253f7da0c14cb4c6d858442af375e5d8552bebe))
* **kilo:** trigger release for strict-provider compatibility ([a852955](https://github.com/special-place-administrator/symforge/commit/a852955707cc9da1133f9a872d8d7b3b955988e7))
* non-ASCII panic in doc scanning and deterministic circuit-breaker (CR1, CR2) ([1e52aaf](https://github.com/special-place-administrator/symforge/commit/1e52aaf7468d425fac21371398a631a93d6c5bfe))
* non-blocking cold-start indexing for faster MCP discovery ([acb8743](https://github.com/special-place-administrator/symforge/commit/acb874307fc01eaf162cf76de4cba2dc1e942ba8))
* normalize exact get_file_content paths and backfill mtime_secs in integration fixtures ([fb398b1](https://github.com/special-place-administrator/symforge/commit/fb398b1dcbfdc59055fea328e995bdb1d9ba114c))
* **npm:** keep global auto-init out of workspaces ([1626dfa](https://github.com/special-place-administrator/symforge/commit/1626dfa89a6da5a9e14b0107df3eec7a0b325c61))
* **npm:** persist wrapper install metadata ([eeac029](https://github.com/special-place-administrator/symforge/commit/eeac0298ef08253fdf70042ba5d2f78f142faea2))
* pin CI/release workflows to Rust 1.94.0 matching rust-toolchain.toml ([41d23ab](https://github.com/special-place-administrator/symforge/commit/41d23ab3fd83205773f9289cf95cd142fd2cb1b9))
* pin Rust toolchain to 1.94.0 via rust-toolchain.toml ([fed0e20](https://github.com/special-place-administrator/symforge/commit/fed0e20560de0356cb86bf5dc9319af2867e770c))
* prevent async runtime starvation under concurrent subagent load ([74f1d54](https://github.com/special-place-administrator/symforge/commit/74f1d54f0f26dba97a619fb5b69e645c1d702034))
* prevent async runtime starvation under concurrent subagent load ([2ed134a](https://github.com/special-place-administrator/symforge/commit/2ed134aa34a82f258eb37be4121c341272cc85d6))
* prevent non-ASCII panic in find_qualified_usages (batch_rename crash) ([8555d0c](https://github.com/special-place-administrator/symforge/commit/8555d0ce0b3ed39acf7d170c0878d4e94267a2ef))
* recurse into mixin/function bodies, guard empty at-rule names ([8a8e717](https://github.com/special-place-administrator/symforge/commit/8a8e7178c079078581ac8c6e339128814e16478a))
* reindex from disk after writes, not from in-memory buffer ([d605498](https://github.com/special-place-administrator/symforge/commit/d6054988db18ad6cf82e3a82cca2c054a1c5f52b))
* **release:** add noncommercial licensing and kill-all npm updates ([17354c6](https://github.com/special-place-administrator/symforge/commit/17354c6adba9e75a09bc3929b753881552ec929a))
* rem_euclid for timestamps, generic pub(...) visibility in diff_symbols ([f597c78](https://github.com/special-place-administrator/symforge/commit/f597c78fabcec1ce18b4e20665516cd8fd772537))
* remediate reviewer feedback from external codebase testing ([80303a9](https://github.com/special-place-administrator/symforge/commit/80303a9a9558d05ad281740552fdc95b349270f3))
* resolve 16 bugs across mtime propagation, line indexing, correctness, and concurrency ([8cfda64](https://github.com/special-place-administrator/symforge/commit/8cfda649bf2bd0a017fa72643bce088f817cd1bc))
* resolve 4 bugs from code review ([31b9a0c](https://github.com/special-place-administrator/symforge/commit/31b9a0c78b5576262c74946adaf00aad8262ebcb))
* resolve 5 tool bugs from hands-on review ([6d11014](https://github.com/special-place-administrator/symforge/commit/6d1101448f993946699028e26ecf8852f81073be))
* resolve all actionable issues from external review ([3e11288](https://github.com/special-place-administrator/symforge/commit/3e112880a6802182bf59c5159373fc3ab636a240))
* restore missing [[package]] header in Cargo.lock after rebase conflict resolution ([67d9327](https://github.com/special-place-administrator/symforge/commit/67d932778c02a9899ffec904560868927604d968))
* revert worker_threads override — spawn_blocking handles concurrency ([a5d5d4e](https://github.com/special-place-administrator/symforge/commit/a5d5d4e77dfd2d438a42ef2161fd1c7111584abd))
* review feedback — Q3 robust name extraction, Q6 UTF-8 safe truncation ([41e17d2](https://github.com/special-place-administrator/symforge/commit/41e17d23a4b4ce9e89d9fdfbceb5ba089a9880a0))
* rewrite open_project_session with double-checked locking (C6) ([b04b0d0](https://github.com/special-place-administrator/symforge/commit/b04b0d099fb035ca1bac9c76c49d542cae1d8102))
* search_symbols file count + find_references missing cross-file type refs ([8d40874](https://github.com/special-place-administrator/symforge/commit/8d4087446f8f7c980f5e5abe6b16366e6cc5f697))
* security patches, parser improvements, parallelism fixes, and review follow-ups ([2b1d5cb](https://github.com/special-place-administrator/symforge/commit/2b1d5cbafed5100ea833d0f4b41da41b1d87cb27))
* show_line_numbers works with around_symbol and around_match (B3) ([4befe8a](https://github.com/special-place-administrator/symforge/commit/4befe8a8f8e734e722088632c23ac81489bf42ce))
* surface tool panics as immediate error responses instead of stalls ([31ae935](https://github.com/special-place-administrator/symforge/commit/31ae935642876711383897ba3b779ea4c2dc7b52))
* Swift enum/extension/protocol detection and Angular template robustness ([af34df2](https://github.com/special-place-administrator/symforge/commit/af34df266b7cb34ba4dbd24853b585554bba7308))
* symbol kind filter accepts semantic aliases (variable, function, etc.) ([2e80fb5](https://github.com/special-place-administrator/symforge/commit/2e80fb5cd96b441e256e4a7c7afb5fad20fbbfbe))
* **test:** update assertion for changed zero-symbol message ([90a5722](https://github.com/special-place-administrator/symforge/commit/90a57229f697bfc541adc4d58ea35f1f2dc53295))
* thread LineEnding through all edit helpers for CRLF preservation (C1) ([dda40b4](https://github.com/special-place-administrator/symforge/commit/dda40b4c0c8a99259a93af4c9ff65bb696e9e337))
* type-aware reference filtering reduces false positive warnings in replace_symbol_body ([b24dd0c](https://github.com/special-place-administrator/symforge/commit/b24dd0cdcb5dbed44edb077959c48972563b8845))
* update installer test assertion for execFileSyncFn version check ([f6ed05d](https://github.com/special-place-administrator/symforge/commit/f6ed05dd601105a4a3249cf2844b4da91210c560))
* update rollback tests for tempfile-based atomic writes ([548c2bb](https://github.com/special-place-administrator/symforge/commit/548c2bbede27be2a233fe35a2d7f6b8aa0aee45b))
* use unique temp files in atomic_write_file (C3) ([dddcb16](https://github.com/special-place-administrator/symforge/commit/dddcb16eb85dc294354691e9fc470adbca5ce9bd))
* UX improvements from third review ([648218f](https://github.com/special-place-administrator/symforge/commit/648218fe4b70378133ec115dd93cd5a089b44bbc))
* validate splice overlap in batch_rename (C4) ([0c80b74](https://github.com/special-place-administrator/symforge/commit/0c80b74903261a09837a7038998bf3d61898d274))
* watcher recv_timeout blocks tokio worker — use try_recv + async sleep ([a4b7d34](https://github.com/special-place-administrator/symforge/commit/a4b7d34db100eac9528325f6f3bdbdd58827d54d))
* wave 1 audit remediation — 12 safety and correctness fixes ([b02bd12](https://github.com/special-place-administrator/symforge/commit/b02bd1203ba78ee404e204dda80ae54328ba3642))
* wave 2 audit remediation — 10 reliability and consistency fixes ([a293819](https://github.com/special-place-administrator/symforge/commit/a2938196992b09c8ddb2a0fc40a732ff499627e0))
* wave 3 audit remediation — polish, docs, and remaining fixes ([c7c2ba8](https://github.com/special-place-administrator/symforge/commit/c7c2ba8f6129565f16a3346026ae35606f8f60f5))
* wrap env var manipulation in unsafe blocks for Rust 2024 edition compliance ([c363499](https://github.com/special-place-administrator/symforge/commit/c3634999e2c91fcbc57a2fb92decc5f6a217a77f))


### Performance Improvements

* incremental reverse index updates on file mutation ([e85c445](https://github.com/special-place-administrator/symforge/commit/e85c445b7d7e017a961e4de5da851a6ca0e0cd01))

## [2.0.11](https://github.com/special-place-administrator/symforge/compare/v2.0.10...v2.0.11) (2026-03-20)


### Bug Fixes

* watcher recv_timeout blocks tokio worker — use try_recv + async sleep ([a4b7d34](https://github.com/special-place-administrator/symforge/commit/a4b7d34db100eac9528325f6f3bdbdd58827d54d))

## [2.0.10](https://github.com/special-place-administrator/symforge/compare/v2.0.9...v2.0.10) (2026-03-20)


### Bug Fixes

* 26 bug fixes across parsers, protocol, indexing, sidecar, and npm ([b2abebc](https://github.com/special-place-administrator/symforge/commit/b2abebc4710580cdb62fe984809c4ddc949cd8a6))

## [2.0.9](https://github.com/special-place-administrator/symforge/compare/v2.0.8...v2.0.9) (2026-03-20)


### Bug Fixes

* CSS @layer/[@container](https://github.com/container) extraction — use generic at_rule node kind ([97fc47f](https://github.com/special-place-administrator/symforge/commit/97fc47fd201c89888231e21e4f665d919c73b3fc))

## [2.0.8](https://github.com/special-place-administrator/symforge/compare/v2.0.7...v2.0.8) (2026-03-20)


### Bug Fixes

* comprehensive codebase audit — 18 bug fixes across parsers, core engine, and protocol ([3b0cd44](https://github.com/special-place-administrator/symforge/commit/3b0cd442841748ebb30e05d2b23d13b57246ee5e))

## [2.0.7](https://github.com/special-place-administrator/symforge/compare/v2.0.6...v2.0.7) (2026-03-20)


### Bug Fixes

* symbol kind filter accepts semantic aliases (variable, function, etc.) ([2e80fb5](https://github.com/special-place-administrator/symforge/commit/2e80fb5cd96b441e256e4a7c7afb5fad20fbbfbe))

## [2.0.6](https://github.com/special-place-administrator/symforge/compare/v2.0.5...v2.0.6) (2026-03-20)


### Bug Fixes

* Swift enum/extension/protocol detection and Angular template robustness ([af34df2](https://github.com/special-place-administrator/symforge/commit/af34df266b7cb34ba4dbd24853b585554bba7308))

## [2.0.5](https://github.com/special-place-administrator/symforge/compare/v2.0.4...v2.0.5) (2026-03-20)


### Bug Fixes

* complete audit remediation — language tests, deferred fixes, dedup ([c04e849](https://github.com/special-place-administrator/symforge/commit/c04e84968e406e1662b5f36fa7df2ae923ab15fe))
* Go method names, SCSS $variable extraction, language filter completeness ([4156d41](https://github.com/special-place-administrator/symforge/commit/4156d41d24af8739494482ea4ba868a69fec747d))

## [2.0.4](https://github.com/special-place-administrator/symforge/compare/v2.0.3...v2.0.4) (2026-03-20)


### Bug Fixes

* wave 3 audit remediation — polish, docs, and remaining fixes ([c7c2ba8](https://github.com/special-place-administrator/symforge/commit/c7c2ba8f6129565f16a3346026ae35606f8f60f5))

## [2.0.3](https://github.com/special-place-administrator/symforge/compare/v2.0.2...v2.0.3) (2026-03-20)


### Bug Fixes

* wave 2 audit remediation — 10 reliability and consistency fixes ([a293819](https://github.com/special-place-administrator/symforge/commit/a2938196992b09c8ddb2a0fc40a732ff499627e0))

## [2.0.2](https://github.com/special-place-administrator/symforge/compare/v2.0.1...v2.0.2) (2026-03-20)


### Bug Fixes

* resolve 4 bugs from code review ([31b9a0c](https://github.com/special-place-administrator/symforge/commit/31b9a0c78b5576262c74946adaf00aad8262ebcb))
* wave 1 audit remediation — 12 safety and correctness fixes ([b02bd12](https://github.com/special-place-administrator/symforge/commit/b02bd1203ba78ee404e204dda80ae54328ba3642))

## [2.0.1](https://github.com/special-place-administrator/symforge/compare/v2.0.0...v2.0.1) (2026-03-20)


### Bug Fixes

* resolve 5 tool bugs from hands-on review ([6d11014](https://github.com/special-place-administrator/symforge/commit/6d1101448f993946699028e26ecf8852f81073be))

## [2.0.0](https://github.com/special-place-administrator/symforge/compare/v1.9.0...v2.0.0) (2026-03-20)


### ⚠ BREAKING CHANGES

* Line numbers in search_symbols, get_symbol_context, trace_symbol, inspect_match, and sidecar endpoints shift from 0-indexed to 1-indexed. Clients parsing these outputs numerically must account for the +1 change.

### Bug Fixes

* resolve 16 bugs across mtime propagation, line indexing, correctness, and concurrency ([8cfda64](https://github.com/special-place-administrator/symforge/commit/8cfda649bf2bd0a017fa72643bce088f817cd1bc))

## [1.9.0](https://github.com/special-place-administrator/symforge/compare/v1.8.1...v1.9.0) (2026-03-20)


### Features

* aggregate token savings across tool handlers ([25343e9](https://github.com/special-place-administrator/symforge/commit/25343e9b20774d3489ca9610955ca81aeda38e5b))
* **edit:** add dry_run to replace_symbol_body, insert_symbol, delete_symbol, edit_within_symbol ([1f401d8](https://github.com/special-place-administrator/symforge/commit/1f401d82444bf19bd86746b2346b8aa3082f9880))
* **find_dependents:** show symbol names in mermaid and dot edge labels ([e358b77](https://github.com/special-place-administrator/symforge/commit/e358b77697162cd859fd41f72a301ee23f64d5f3))
* **get_repo_map:** paginate detail=full output with max_files parameter ([8c15c5d](https://github.com/special-place-administrator/symforge/commit/8c15c5d2bc55768123a754fa6a74c23bb9b6c131))
* **health:** list failed files with error messages in health report ([7306089](https://github.com/special-place-administrator/symforge/commit/73060890c96058223dd04dffd91b06087fb4dd1a))
* **json:** add JSONC comment stripping for tsconfig.json support ([c3c208f](https://github.com/special-place-administrator/symforge/commit/c3c208fb496449efe2cd14a7ee82562bd4088df9))
* **search_text:** annotate which term matched in OR-term searches ([e53a7f7](https://github.com/special-place-administrator/symforge/commit/e53a7f748e55afe0983d4710b6375edc01058397))


### Bug Fixes

* **dependents:** filter false positives from non-pub symbol name collisions ([0bf3c77](https://github.com/special-place-administrator/symforge/commit/0bf3c77b1d41ea7ba383d18b83029ba15f0855a6))
* **diff_symbols:** show omission note in compact mode when files have no symbol changes ([c6eade8](https://github.com/special-place-administrator/symforge/commit/c6eade8fc0770c042c26b9a0b258a7b619537e21))
* **diff_symbols:** skip type keywords in C# const declarations ([00049d2](https://github.com/special-place-administrator/symforge/commit/00049d264058dafbbbb2ab72816cdfc8dd608164))
* **find_references:** explain why classes/structs have no implementations ([7566e2a](https://github.com/special-place-administrator/symforge/commit/7566e2a3bc9a928d55b6266307738029d63487e9))
* **get_file_content:** explain why zero-symbol files have no matches ([d4420f8](https://github.com/special-place-administrator/symforge/commit/d4420f8df45c949f6bc3be1731eca17fe620c7db))
* **get_symbol_context:** auto-resolve path and show empty-references message ([8b4caf5](https://github.com/special-place-administrator/symforge/commit/8b4caf5b49e6ac402744b23eddd1926762421b62))
* remediate reviewer feedback from external codebase testing ([80303a9](https://github.com/special-place-administrator/symforge/commit/80303a9a9558d05ad281740552fdc95b349270f3))
* **test:** update assertion for changed zero-symbol message ([90a5722](https://github.com/special-place-administrator/symforge/commit/90a57229f697bfc541adc4d58ea35f1f2dc53295))

## [1.8.1](https://github.com/special-place-administrator/symforge/compare/v1.8.0...v1.8.1) (2026-03-20)


### Bug Fixes

* index safety hardening and tool output correctness ([c952759](https://github.com/special-place-administrator/symforge/commit/c952759567b0a1e7a2de4cd56ccb0576eaa792a8))
* index safety hardening and tool output correctness ([59720c5](https://github.com/special-place-administrator/symforge/commit/59720c5fc9e48eccb2fc41d291a804b0a69cbd55))

## [1.8.0](https://github.com/special-place-administrator/symforge/compare/v1.7.0...v1.8.0) (2026-03-20)


### Features

* **01-01:** implement kind-tier disambiguation in resolve_symbol_selector ([2e11ac4](https://github.com/special-place-administrator/symforge/commit/2e11ac4985e690e034da2982fcf3b900d734d30b))
* **02-01:** hook diagnostics — verbose mode, port-missing vs stale, one-time hint ([4547428](https://github.com/special-place-administrator/symforge/commit/4547428aeb984e727947ea94a3f0e40451060216))
* RTK adoption milestone — symbol disambiguation tests, hook diagnostics, docs links ([9bc3ead](https://github.com/special-place-administrator/symforge/commit/9bc3ead5c49813998a9987b3e2066398313d48db))


### Bug Fixes

* wrap env var manipulation in unsafe blocks for Rust 2024 edition compliance ([c363499](https://github.com/special-place-administrator/symforge/commit/c3634999e2c91fcbc57a2fb92decc5f6a217a77f))

## [1.7.0](https://github.com/special-place-administrator/symforge/compare/v1.6.0...v1.7.0) (2026-03-20)


### Features

* daemon fallback, callee dedup, token budget, search defaults ([d13e76b](https://github.com/special-place-administrator/symforge/commit/d13e76b77308b16d42bf721400f10ef6215cc896))

## [1.6.0](https://github.com/special-place-administrator/symforge/compare/v1.5.0...v1.6.0) (2026-03-19)


### Features

* **adoption:** add hook outcome metrics ([cce4473](https://github.com/special-place-administrator/symforge/commit/cce4473e5024ade6de5f5eea2b6daef87ff38c2e))


### Bug Fixes

* **npm:** keep global auto-init out of workspaces ([1626dfa](https://github.com/special-place-administrator/symforge/commit/1626dfa89a6da5a9e14b0107df3eec7a0b325c61))

## [1.5.0](https://github.com/special-place-administrator/symforge/compare/v1.4.0...v1.5.0) (2026-03-19)


### Features

* **adoption:** add workflow sidecar adapters ([143ac0b](https://github.com/special-place-administrator/symforge/commit/143ac0bfac5f09a978e4f85bc70c75f2028a0477))
* **adoption:** define owned workflows for hooks ([0185310](https://github.com/special-place-administrator/symforge/commit/0185310fdbae3fded168d5a4249792372f666234))
* **adoption:** steer protocol read workflows ([106cdda](https://github.com/special-place-administrator/symforge/commit/106cddaec9ecb7f0f1a82dae22cb54d95e942ff8))
* **adoption:** tighten hook routing for source workflows ([5b9426a](https://github.com/special-place-administrator/symforge/commit/5b9426a9aa3f6f02f3f27575602bb35f1b74a8f9))
* **init:** harden client guidance rollout ([f30667c](https://github.com/special-place-administrator/symforge/commit/f30667ce885ba5040a4a40751b7401080fad8977))

## [1.4.0](https://github.com/special-place-administrator/symforge/compare/v1.3.1...v1.4.0) (2026-03-19)


### Features

* **config:** add structured syntax diagnostics ([7360beb](https://github.com/special-place-administrator/symforge/commit/7360bebb290e50bc65fee0a63ef5118cdc72117c))
* **edit:** track item byte ranges on symbols ([da3294c](https://github.com/special-place-administrator/symforge/commit/da3294c623589382bfa8dd2311944d868a6804e7))

## [1.3.1](https://github.com/special-place-administrator/symforge/compare/v1.3.0...v1.3.1) (2026-03-19)


### Bug Fixes

* **init:** canonicalize SymForge Codex guidance and allowlists ([7680757](https://github.com/special-place-administrator/symforge/commit/76807570e24995dfc05ad6df022cbd1fbab25bfa))

## [1.3.0](https://github.com/special-place-administrator/symforge/compare/v1.2.4...v1.3.0) (2026-03-19)


### Features

* add match-occurrence retrieval and watcher reconciliation health reporting ([5043a5a](https://github.com/special-place-administrator/symforge/commit/5043a5a64e74d7edc43a6f087572837ae2b7d501))


### Bug Fixes

* normalize exact get_file_content paths and backfill mtime_secs in integration fixtures ([fb398b1](https://github.com/special-place-administrator/symforge/commit/fb398b1dcbfdc59055fea328e995bdb1d9ba114c))

## [1.2.4](https://github.com/special-place-administrator/symforge/compare/v1.2.3...v1.2.4) (2026-03-18)


### Bug Fixes

* **release:** add noncommercial licensing and kill-all npm updates ([17354c6](https://github.com/special-place-administrator/symforge/commit/17354c6adba9e75a09bc3929b753881552ec929a))

## [1.2.3](https://github.com/special-place-administrator/symforge/compare/v1.2.2...v1.2.3) (2026-03-18)


### Bug Fixes

* **npm:** persist wrapper install metadata ([eeac029](https://github.com/special-place-administrator/symforge/commit/eeac0298ef08253fdf70042ba5d2f78f142faea2))

## [1.2.2](https://github.com/special-place-administrator/symforge/compare/v1.2.1...v1.2.2) (2026-03-18)


### Bug Fixes

* **bundle:** resolve impl suggestions and dependency-aware limits ([d5bfa6a](https://github.com/special-place-administrator/symforge/commit/d5bfa6aa85e3dfd719340301e1eff01d4bb1c069))

## [1.2.1](https://github.com/special-place-administrator/symforge/compare/v1.2.0...v1.2.1) (2026-03-18)


### Bug Fixes

* **kilo:** trigger release for strict-provider compatibility ([a852955](https://github.com/special-place-administrator/symforge/commit/a852955707cc9da1133f9a872d8d7b3b955988e7))

## [1.2.0](https://github.com/special-place-administrator/symforge/compare/v1.1.0...v1.2.0) (2026-03-18)


### Features

* **init:** add alwaysAllow to Claude MCP entry and expand CLAUDE.md guidance ([4ee5f53](https://github.com/special-place-administrator/symforge/commit/4ee5f535546e829850c6136b5785bd56b23c7732))

## [1.1.0](https://github.com/special-place-administrator/symforge/compare/v1.0.0...v1.1.0) (2026-03-17)


### Features

* **index:** Sprint 0 — index freshness guarantee via mtime tracking ([29d60d6](https://github.com/special-place-administrator/symforge/commit/29d60d6fe0e83f3c79856c38796bc02c62f62bea))

## [1.0.0](https://github.com/special-place-administrator/symforge/compare/v0.33.0...v1.0.0) (2026-03-17)


### ⚠ BREAKING CHANGES

* rename Tokenizor → SymForge

### Features

* rename Tokenizor → SymForge ([6366cd0](https://github.com/special-place-administrator/symforge/commit/6366cd0c7f51bc496cceb6ae255e22d95f109183))


### Bug Fixes

* restore missing [[package]] header in Cargo.lock after rebase conflict resolution ([67d9327](https://github.com/special-place-administrator/symforge/commit/67d932778c02a9899ffec904560868927604d968))

## [Unreleased]

### ⚠ BREAKING CHANGES

* **rename:** Tokenizor has been renamed to SymForge. All binaries, env vars, config paths, and npm package names have changed.
  - Binary: `tokenizor-mcp` → `symforge`
  - npm: `tokenizor-mcp` → `symforge`
  - Crate: `tokenizor_agentic_mcp` → `symforge`
  - Home dir: `~/.tokenizor/` → `~/.symforge/`
  - Project dir: `.tokenizor/` → `.symforge/`
  - Env vars: `TOKENIZOR_*` → `SYMFORGE_*`
  - MCP server name: `tokenizor` → `symforge`

## [0.33.0](https://github.com/special-place-administrator/symforge/compare/v0.32.3...v0.33.0) (2026-03-17)


### Features

* git churn in ranking, expanded guidance blocks, improved tool descriptions ([4cf1e6e](https://github.com/special-place-administrator/symforge/commit/4cf1e6e782d79e52554c23aae98590fb5a60feb5))
* lenient vec deserializer, semantic search ranking, Kilo Code init, SymForge rename plan ([c048274](https://github.com/special-place-administrator/symforge/commit/c04827422bb02a04ff4222864b0c09ff014ca70d))

## [0.32.3](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.32.2...v0.32.3) (2026-03-17)


### Bug Fixes

* complete parking_lot::RwLock migration across live_index and protocol ([c48d865](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/c48d865c2e9c717b89da9d446a51f326af5d3052))

## [0.32.2](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.32.1...v0.32.2) (2026-03-16)


### Bug Fixes

* address all actionable feedback from 3 external code reviews ([61d2757](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/61d2757a8b9bbc425b73eec512dc75c470be630d))

## [0.32.1](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.32.0...v0.32.1) (2026-03-16)


### Bug Fixes

* update rollback tests for tempfile-based atomic writes ([548c2bb](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/548c2bbede27be2a233fe35a2d7f6b8aa0aee45b))

## [0.32.0](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.31.5...v0.32.0) (2026-03-16)


### Features

* `tokenizor-mcp init` now registers MCP server + bumps to v0.2.1 ([b2126ed](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/b2126eda812237e2bc3dc03b7ef6d2f961c94735))
* **06-03:** wire token savings from sidecar into MCP health tool ([b8827f8](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/b8827f852646346f6a659bd4c8c242d3c5cb3181))
* **07-01:** add C/C++ xref queries and grammar integration tests ([cbe36ca](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/cbe36caf706bc76a35effaf764abb78eadaaa809))
* **07-02:** create TrigramIndex module and integrate into LiveIndex ([7ee7e94](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/7ee7e944a5b77c4f361d5d52ff4cfff5b1f265e1))
* **07-02:** wire trigram search, scored symbol ranking, and file tree tool ([3abdb3b](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/3abdb3b55c5ab0c35902c6cae208a2d2e71a48bb))
* **07-03:** add persistence module with snapshot types and serialize/deserialize ([2fe7168](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/2fe716875dda0aea9579c0e9c77686a3695afd40))
* **07-03:** wire persistence into main.rs with shutdown hook and startup load path ([4c07981](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/4c079817877fd3f4bd43d83389bb809f1e82964c))
* **07:** add symbol extraction for C#, Ruby, PHP, Swift, Kotlin, Dart, Perl, Elixir ([e33decb](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/e33decb122f3d48838849e7da32e4ea5da336401))
* **07:** add xref queries for C#, Ruby, PHP, Swift, Kotlin, Dart, Perl, Elixir ([2a7f2c4](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/2a7f2c4c67652ae4664919099b93a37f322015f0))
* **07:** upgrade tree-sitter to 0.26 and enable PHP, Swift, Perl parsing ([a83e536](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/a83e5365c1b9bf39ad2b60eafcaf76a774255a81))
* add .env file extractor ([44386b1](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/44386b17adfb95f45372f2cd850588e1cf475304))
* add AdmissionTier enum and size threshold constants ([48cc242](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/48cc242852a06b463119757408b911b41efcf493))
* add around-line file content reads ([413abe7](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/413abe7c867edfd26752daa4bf6e7f8b0795f886))
* add around-match file content reads and refresh README ([9406955](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/94069558f45b8b2a0ea57e45410a58a8e96940a8))
* add binary content sniff with NUL, UTF-8, and control-byte heuristics ([e7bd071](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/e7bd0713957a611e0fabd42f3f6c0e68b042782f))
* add ConfigExtractor trait, EditCapability enum, key escaping ([a46f029](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/a46f0299a62540e5d83c6665bae1b3125f92e955))
* add depth parameter to explore for enriched symbol analysis ([a81fdad](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/a81fdad79b2ff06b96e9e841041e617675182652))
* add deterministic file content chunking ([731bebd](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/731bebd00c8042476eb180529e984e78e57b7423))
* add doc_byte_range field to SymbolRecord ([5699030](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/569903096ad933cb1099afa0688de821aae9c6d2))
* add DocCommentSpec and scan_doc_range algorithm ([61ab5bb](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/61ab5bb1ddda789f0e69a5f27181ab54a76d4e02))
* add exact-selector context navigation ([36243df](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/36243dffe29b34b91bb5183c4bd0f237d9c145e2))
* add exact-selector symbol context lookup ([fc28210](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/fc2821033c082fc8c002785501652289b112d01b))
* add explore tool for concept-based codebase exploration ([e7a2364](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/e7a23642730253f6e4df005eecf135460db7e6cf))
* add extension denylist for admission control ([6159487](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/6159487c7468fcb037ae2ed6a603eeb9c56c02b9))
* add first-class config file indexing and gated edit support for JSON/TOML/YAML/Markdown/.env ([4bbac75](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/4bbac7599509e62fbd4bc94551eddc277fc8d68f))
* add frontend asset parsing (HTML, CSS, SCSS) ([a91b625](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/a91b625739c997da8b0a1e5f8cf41b46979aeb65))
* add Gemini CLI support (init, MCP registration, auto-allow) ([b2429b6](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/b2429b62b4e2032521ffbb2f2d1cb8eea0615883))
* add get_co_changes, diff_symbols tools + UX improvements ([c00c2f8](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/c00c2f84395a6a7f680cbc0d32838356ce106dfc))
* add git2 library wrapper for in-process git operations ([dc5e146](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/dc5e146cccc1a8f78af7916104cf9ae87c2ab375))
* add Html, Css, Scss to LanguageId with extension mapping ([283c592](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/283c59214990c6f316247830c271d868be86a701))
* add import/export summaries to get_file_context ([62f38a9](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/62f38a949bbf4009e0d94b68a7566a20c0855b37))
* add JSON key-path extractor ([a3485d3](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/a3485d3ef4af680770036df9b1f09d3f243509c3))
* add Json/Toml/Yaml/Markdown/Env to LanguageId, Key/Section to SymbolKind, is_config to FileClassification ([7ccd265](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/7ccd2650cc9ae88018f15fe7968914e3bdb8aada))
* add LineEnding detection and normalization helpers (C1 prep) ([a82a727](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/a82a72763a9060650553c68da33a0e2d5bd8dc95))
* add Markdown section extractor ([cc1a128](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/cc1a128ff48908ee6828476ef951058f09c15ace))
* add Mermaid and DOT graph output for find_dependents ([127fed2](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/127fed25b4ff07ce48f82fabc03750c53d98f58b))
* add module-path boosting to explore (Phase 0) ([2f7dac0](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/2f7dac03d228beb673c16c418d78815a5e145619))
* add per-language DocCommentSpec and wire into push_symbol ([5a0fff2](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/5a0fff26d9020c5aefe02d4a319727ffc99121ff))
* add recursive type resolution to get_context_bundle ([d2caaca](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/d2caaca004c764d7593f69a2dce25ddf542e9324))
* add routing hint, code_only flag, and update stale tool descriptions ([b941eff](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/b941effdef0b608b01bb6394330f65459107f403))
* add scoped search_symbols filters ([3ec4dc7](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/3ec4dc77d3de2f5ee764bb0438916f265824e78e))
* add SkippedFile struct and store integration for admission tiers ([b94aeeb](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/b94aeeb8758ccce92733fefc74a97858b6ccf978))
* add symbol-addressed edit tools (Tier 1) ([3dec094](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/3dec094cb89417e7b7208caea808b151f109dbf1))
* add token savings — verbosity param, sections filter, compact modes ([0184917](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/018491738218681c5d6c85c6fee267ca321a8aaa))
* add TOML key-path extractor ([932b977](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/932b977e402b8f5503988efeba135bf8dea06873))
* add tooling preference guide and challenge line to README ([8cd028c](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/8cd028cd320d62b75af84da1614955f630d0a07d))
* add trait/interface implementation mapping with find_implementations tool ([4be3610](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/4be36105fa605fca6b3e33e67bdba6fa79258ede))
* add tree-sitter-html, tree-sitter-css, tree-sitter-scss dependencies ([3be5ee3](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/3be5ee3dd9544cd9ff03e8d5a3dfe579764547bb))
* add unified edit_capability_for_language, rename check_edit_capability ([1742a17](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/1742a1744842f376c611a7ab8b5cd24e7d214803))
* add YAML key-path extractor with serde_yml ([c5919e2](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/c5919e20ddc5707889e32b764bf5afdac58ed1fb))
* analyze_file_impact shows clear status taxonomy (U4) ([263834f](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/263834f3d8dd2a4c22911eed69a506edb7c13bd6))
* auto-allow all Tokenizor tools during init (no more permission prompts) ([948f360](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/948f3605da9279ae67d76f330b737009a526abf2))
* batch_edit dry_run mode (U5) ([4166196](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/41661963168aced0d37c7931628c3dcf49f6b550))
* batch_rename supplemental qualified path scan with confidence classification ([e75f2d4](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/e75f2d40d657ea668660d3160c884feaf396ec96))
* bump index snapshot version to 3 for doc_byte_range ([c002fcc](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/c002fccfe02f569a28b62615433d99ea7a3be1e0))
* clean npm cache after install to reclaim disk space ([b1c4a35](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/b1c4a353fc1d1985c31e363d1be22f7f4e17a440))
* complete Phase B - implement trace_symbol tool ([3869941](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/3869941d08a243f65b9ffc18673caac63b22f410))
* complete Phase C - implement inspect_match and locality ranking ([8d0dff9](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/8d0dff9b781fddc03bd7fbaa9c04058042b142b1))
* complete scoped search_text upgrades ([4025717](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/402571778aced351d1cb9106204a917dfd6667dc))
* concept+remainder merging in explore ([c6e93bd](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/c6e93bd04ea9035a9c3a9ab279539f9ebb8ba1d1))
* config file parsing — all extractors, pipeline integration, edit gating, test fixes ([bde2f3d](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/bde2f3d1a80bdd72cc22ed10d227963e4a651d44))
* daemon resilience and zero-touch install ([0d3bd80](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/0d3bd80614c720233ffb188ef1827500e83dbbc6))
* edit tools use doc_byte_range for splice boundaries ([cee3ff2](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/cee3ff29d43078448555b4479a4de399d9731b9e))
* **edit:** add Tier 2 batch tools — batch_edit, batch_rename, batch_insert ([7090b15](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/7090b15f23de9dd2813c87d6d2ce3619aaef8c77))
* **edit:** Tier 2 batch tools — batch_edit, batch_rename, batch_insert ([859271d](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/859271d7a1b7f2954335002e2aa3c8588cae2109))
* expand CONCEPT_MAP and add word-boundary matching ([f94e07d](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/f94e07dc29cb51f2055cf05ebea91946f02f1f1a))
* expand file content read ergonomics ([16b3a09](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/16b3a0965d9f05f248cbee4b2fdeff3d9117b57d))
* expand prompt context exact hint routing ([b7b0c42](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/b7b0c427b562c0e07ea0b661679334d279ebe955))
* expand prompt context line hint parsing ([ad0c162](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/ad0c162c74ce4c4fb6b7c2934df027df86455352))
* expand tokenizor shared MCP capabilities ([459bbb5](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/459bbb59d3de7702b66649e67e3ad325ab79b021))
* explore filters noise by default (U1) ([f14b702](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/f14b702b0a68ba6c88b5c96327cbdf5d701e5d72))
* extend prompt context exact alias routing ([10294c5](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/10294c57e4f97f9c5f8cabc85ac5b2b61fbc620e))
* extend prompt context module alias routing ([1084256](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/10842566f40f7463345aabdff10e93cd5037aeb4))
* extend prompt context slash hint routing ([242ef24](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/242ef240dc6a9aecc15a064087023cdbce45b7e7))
* gate edit tools by config file EditCapability ([7613d11](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/7613d112cfa8c688c85d498808c4f7c740fcb9ce))
* get_file_content falls back to raw disk read for non-source files ([9bf8ba5](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/9bf8ba5cdc7811b1d24c340d78880a01510b8130))
* get_file_content mode enum for clearer API (U10) ([244be75](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/244be753b08275b80f3bd1d8a11214a74f642f03))
* git temporal intelligence with churn, ownership, and co-change analysis ([d4cd579](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/d4cd579e6f842db7cc2aadd14700d42dd997d411))
* health shows partial parse file paths (U8) ([8560114](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/856011485f82605d41e93651748bf64db1486c91))
* implement admission gate with tiered file classification ([9e69e23](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/9e69e238f50b3364545fa3844cbb5b03ae7ad925))
* implement CSS symbol extractor with tests ([39719f4](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/39719f4962657e824f9a82b9c8040be48af71cfd))
* implement HTML/Angular symbol extractor with tests ([4627b52](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/4627b520009e2c8395f39593644499cae428fe75))
* implement SCSS symbol extractor with tests ([2112b1a](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/2112b1a7776db40d5d63ccd12da753fba085aaa9))
* improve explore relevance ranking (Q1) ([5b829ca](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/5b829cab9138885daf8479b3fb3a594bc35838d5))
* improve prompt context symbol disambiguation ([144377d](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/144377daef8adeb5a7e80c87b441964ba96cd495))
* include doc comments in symbol body extraction ([679682b](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/679682b03d9a9548b8b67639c3257b6a5a63ff9c))
* integrate config extractors into parsing pipeline ([961c25b](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/961c25b36a75ab4ea033ce5921f4368ab41a4495))
* module-path-aware find_dependents for lib.rs, mod.rs, __init__.py, index.js ([ea2655c](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/ea2655c4c68f17bf42e914da5aa57e86c456f468))
* per-tool call counters in health output (U9) ([d41bfb5](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/d41bfb5730d07b2b0271ee1947eec0306f07375c))
* PreToolUse hook intercepts Grep/Read/Glob/Edit with Tokenizor suggestions ([1c78000](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/1c780008662d9fb1c5cf1d7e573df64e04a23807))
* PreToolUse hook now intercepts config files for Tokenizor suggestions ([ee88bff](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/ee88bff2f5341e026cbed90b6da7a1dcaaef33eb))
* quality improvements from 3-project eval (Q1-Q6) ([8d23ff4](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/8d23ff4749250d4ad85f12324280543fd8c5e403))
* quality improvements from eval feedback (Q3-Q6) ([79ac714](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/79ac714eb67a2d504be76a4beec7479cfe154385))
* replace git CLI with git2 library in tools and diff_symbols ([db3824a](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/db3824aff0197cdc7408a82d71add37e6ae2b2e2))
* replace git log CLI with git2 library in temporal analysis ([f6877eb](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/f6877ebc81e3d8f6a6ebc6001cdbecc29979292c))
* rewrite tool descriptions with NOT-for redirects, fix verbosity polish ([466f207](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/466f207b1959df08f30d04d7e6eb3338938340d0))
* richer verbosity=signature includes visibility and return type (U6) ([eef2926](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/eef2926f057e3020200bb13cc1dd47b9ee9bf76e))
* search_files changed_with parameter — find co-changing files via git temporal coupling ([95b5901](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/95b5901524cce5073d318c151d8c02c88201e621))
* search_symbols browse mode without query (U2) ([3326342](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/33263428425acd01a9cfba460d96d0b5534257b5))
* search_text follow_refs — inline callers of enclosing symbol ([ae64a9a](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/ae64a9a12284953e7ece3e8e0da39389e533e398))
* search_text group_by parameter — deduplicate by symbol or filter imports ([8fcf8a7](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/8fcf8a7fc36685ee8688b02be08461f08971be97))
* show Tier 2 tags and Tier 3 footer in repo_map ([05d23eb](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/05d23eb7b23c06c607e6adacac00ae7edbb2c7dc))
* Sprint 14 — trust fixes + tiered admission control ([b7a9296](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/b7a92963b3f9c55be08e73e04eba6bd70901b1bf))
* start Phase B - implement trace_symbol tool and add handoff summary ([dd3af33](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/dd3af336acb024ada2b76d51d5ea35428e751671))
* suppress noisy search_symbols results by default ([3255928](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/32559289e0242d755af06896f0aa4d902a002a55))
* symbol-addressed edit tools + description redirects + verbosity fixes ([ba9e587](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/ba9e587d2c38e08b9e0881ebfc02bbf1c18db283))
* symbol-aware context in search_text — show enclosing symbol for each match ([73ee432](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/73ee43249263c5338236c24d00b7c645da9e4d4a))
* tokenizor v2 rewrite — in-memory LiveIndex with parasitic hook integration ([3cbc63c](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/3cbc63c350f2cafd8b77601db3235bdbba779271))
* update README for 24 tools, add CLAUDE.md, rename prompts to tokenizor-* prefix ([949738f](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/949738f88ce47fa3ede4a5e919127787678017bb))
* wire admission gate into discovery walk ([51c73f7](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/51c73f7b125d13a88179d9e1e2cf535e28839888))
* wire HTML, CSS, SCSS extractors into parsing pipeline ([e740f94](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/e740f947007acee5db43a321bb38152e1fed63cf))


### Bug Fixes

* **06-02:** make hook helper fns pub and fix run_hook signature in integration tests ([36d45de](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/36d45defe68af2996502c94b5fa7008a5a2222ef))
* **07:** use box-drawing chars in tier headers per CONTEXT.md ([bb22570](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/bb225701a514c477c376e7e2bc0763c667381ed6))
* add 'burst' to file watching concept symbol_queries ([930d8e8](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/930d8e87b053af0c1035e6518ca8b0c3ea46b1ee))
* add actions:write permission for workflow re-trigger ([83aeef5](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/83aeef5cc953782045dd6620c75d0c48bde461d4))
* add exe/dll/so/dylib/class to denylist (C2-lite) ([14d0459](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/14d04593df00b7cbc92643aeb5c7109026a045cb))
* add missing gitignore/noise_class field initializers across codebase ([c8088f9](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/c8088f9f0953b004e015c2a707db89dae3597ced))
* add missing sibling_limit/overflow fields to initializers ([b25f4a5](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/b25f4a5a34a007ad9a56757cd1a62ce7c9f92157))
* add total hit limit to find_references ([d592e13](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/d592e136df4d78c04be59c6a3e73edc7d1fad2c2))
* address review findings — diff_symbols filter, search prefix matching, impact messaging, chunk line numbers ([44298df](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/44298df66c3b742f2736fcd33151884b2118cbe6))
* address review findings — OR search terms, range validation, depth 3, schema docs, insert spacing, token counter ([249f987](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/249f9876196de831e1dc5d6a34b8dd5cf284e1f1))
* around_line error, diff note, language-scoped warnings, dry-run ([a6a5f70](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/a6a5f701fc1bfb56f7e13cb01f732383e101950a))
* around_symbol returns full indexed symbol span (B2) ([3b06c2a](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/3b06c2a735ad3edd0ac691851a944d66797b06f9))
* auto-correct double-escaped regex patterns in search_text ([e98cd4d](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/e98cd4d6671e129b1bc775ec4dde28129931b22e))
* auto-indent replace_symbol_body + update edit tool descriptions ([a113c7b](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/a113c7b5444656cb3935a22defdede73ba538c2f))
* auto-indent replace_symbol_body + update edit tool descriptions ([d1d22ca](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/d1d22ca3b26b59fcd107ad62e294abe10a0de678))
* auto-indent replace_symbol_body + update edit tool descriptions ([39f8fec](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/39f8fec7b95ccdb2d383c9089f6d267f4a86b69c))
* auto-indent replace_symbol_body + update edit tool descriptions ([a021b5b](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/a021b5bd22ea75be5cb3e0599c8abbb2c0c1011a))
* auto-merge release-please PRs for continuous deployment ([e58ce57](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/e58ce57ce77d56e66219a6e7663459f72bfb8dc2))
* batch_edit dry_run byte count + auto-detect regex in search_text ([29474c2](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/29474c21bd33b1da6858bdbb4179eaa3ac9611a1))
* batch_edit shows ROLLED BACK message on failure (B4) ([3ab8358](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/3ab83587c7bbee77bd1f1cfe1b1980066630da8f))
* batch_insert no extra blank line before function (B1) ([3409548](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/34095482b8275811cb5373003e367c0b07dcfec0))
* batch_rename atomic rollback on failure, batch_edit/batch_insert best-effort with correct index state ([6b332f3](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/6b332f3f18484a8e14ed35731961eac98311b18f))
* batch_rename catches path-qualified usages ([c2243ff](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/c2243ff058e0ca29848272641eed8c27eec47131))
* batch_rename catches path-qualified usages via literal scan ([2824745](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/282474529928f46e3dec525470244baa3fb68873))
* batch_rename review fixes — atomic rollback, dead code, dedup ([0a7844e](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/0a7844ee1b8ce77b462f1f6a3b51b53c1ce17a22))
* code review feedback — tests and safety fixes ([c2454ea](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/c2454ea2bbd1ec0c2f2acb357bd9f158fd101584))
* compute real line numbers for TOML symbols ([d939caa](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/d939caa7d3a587efa7482dc9f4790e7b102e15ac))
* compute real line numbers for TOML symbols ([7dd4697](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/7dd46973f52228193cc98ccb8d01361b75eef808))
* daemon lifecycle hardening — stale lock detection, fast-fail proxy, cleanup (DL1-DL4) ([8350d7e](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/8350d7e3b5de2bb16d85d69a817ca459fb43e829))
* daemon proxy deadlock under concurrent tool calls + request governor ([541dd68](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/541dd688e9956d75818733740764320513e9c8ab))
* delete_symbol orphaned docs, diff_symbols code_only, glob auto-prefix ([3b1cc4e](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/3b1cc4ed6ae8591ca8afc720158f2241cbec80de))
* delete_symbol orphaned docs, diff_symbols code_only, glob auto-prefix ([b793579](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/b793579b2f1bdfdd7fb266bfa9bf7dd76590ea9e))
* disable git2 SSH/HTTPS features to remove OpenSSL dependency ([0167936](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/0167936069c2481cdbb07fb4e4bb5acdbd483131))
* edit_within splice range + multi-line block comment detection ([4dd4ea8](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/4dd4ea84de658b5170d09d42c0200d3bd171ae2b))
* explore multi-term scoring with enclosing symbol injection ([5f36dab](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/5f36dab73ac26247945d34f769e182e48e6bfbe6))
* explore text search max_per_file too low for symbol injection ([4a5b67e](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/4a5b67edf156e27cfe21e1f8e4c0b86fea03ff9e))
* filter explore noise from CONCEPT_MAP self-matching and generic terms ([8addfaa](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/8addfaaa4646144458ea1c71b1a9fa1de7728826))
* find_dependents follows pub use re-export chains for Rust modules ([a48aee2](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/a48aee2b7180dc0b669f72b8b94f4e36b0284e0a))
* find_dependents resolves workspace crate paths ([418652a](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/418652a42bd3e1443602cb87cd1eed2d7e4c0574))
* find_dependents resolves workspace crate paths (B4) ([f02819d](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/f02819db942530bcbb974fe946d05224bb953ab6)), closes [#89](https://github.com/special-place-administrator/tokenizor_agentic_mcp/issues/89)
* find_references file count + get_repo_map full path filter ([89cc588](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/89cc5880c4c7ffb8ed2e09dd9c8bd9d7e573fa52))
* follow_refs shows same-file callers and empty-result signal ([b3acea1](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/b3acea139692468421ed85ef655ff958baad008d))
* gate Windows-specific path tests with #[cfg(windows)] ([6d9f0b9](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/6d9f0b9a727a215bf499bd0329c0d107823f6a5c))
* gate Windows-specific path tests with #[cfg(windows)] ([dcc963b](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/dcc963b4d36c2048b7ad82b9dce320bbfb22b50e))
* gate Windows-specific path tests with #[cfg(windows)] ([df57ac0](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/df57ac0a8c98564c80896b91ac04c10bd18a9d7a))
* gate Windows-specific path tests with #[cfg(windows)] ([1710de0](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/1710de0ca89d0bffe124994d91b2b714ea389312))
* gate Windows-specific path tests with #[cfg(windows)] ([32f2964](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/32f2964da4f41897ac4988393968fde7505662f5))
* gate Windows-specific path tests with #[cfg(windows)] ([a1cae52](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/a1cae520cbf8809e2d4c97d6f21307012c554509))
* Gemini CLI init writes correct timeout (120000ms) and trust setting ([b8616eb](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/b8616eb1f5621872e050940b6756c9a04e707668))
* get_file_context sections filter masked by 800-byte hook budget ([5ff4c9e](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/5ff4c9e3031e099d7321c5b906ba3109f031e3f7))
* handle locked binary on Windows during npm update ([b57aa8c](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/b57aa8cf25fbcaf8e3e6e8d6625f7f989418c43c))
* handle SIGTERM for daemon graceful shutdown (C5) ([3faef1f](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/3faef1f772ef679f137229cc7fc9d47891c132f6))
* hook detection for tokenizor-mcp binary name and npx cache warning ([d0ad70a](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/d0ad70a52297826c2187499d62e030ca55b4ee6d))
* improve context_bundle output quality and symbol_context guidance ([45eb6e4](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/45eb6e412bd1abf76d3430f761def6f319a3384d))
* improve file watcher burst handling and evict idle trackers ([442d240](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/442d24031d71607e4d84d47e32d70a65f2ec5a4c))
* improve search ranking, symbol diff accuracy, test filtering, and error messages ([13ebb36](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/13ebb3637075c2e1bf6f187b5f07722c2cd9ecec))
* include tool description rewrites in release ([afbad0c](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/afbad0cfeb117ff29a9b77d2673531ceff0941cb))
* index purge on file delete, richer default symbol context, path-scoped implementations ([ec634b5](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/ec634b5aae1d7dcec5137b70757282efb9c578d2))
* index purge on file delete, richer default symbol context, path-scoped implementations ([1cb084b](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/1cb084b0444f89d825cae0d2d60e631e0cbd54c5))
* insert_before uses blank line separator when no doc comments ([2253f7d](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/2253f7da0c14cb4c6d858442af375e5d8552bebe))
* install binary to ~/.tokenizor/bin/ to avoid Windows file-lock ([da9c40a](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/da9c40a2ccd4987d061e574dbcc5f18f13a2679c))
* keep each Where-Object filter as a single-line expression. ([e29bace](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/e29bace4e0dfa80f2a7daa6cabf3ef0936436c26))
* lenient parameter deserialization for MCP clients that stringify values ([5d613d4](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/5d613d4b9e06e296b3f3ce9bbd4d133a0a94b726))
* make installer tests host-agnostic ([6eb0bfa](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/6eb0bfada2f70bc86a4974a1f812bc7f315a63d0))
* make npm updates replace locked windows binaries ([da3f24d](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/da3f24d808aee39512545e29db989b7d4bb2f428))
* non-ASCII panic in doc scanning and deterministic circuit-breaker (CR1, CR2) ([1e52aaf](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/1e52aaf7468d425fac21371398a631a93d6c5bfe))
* non-blocking cold-start indexing for faster MCP discovery ([acb8743](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/acb874307fc01eaf162cf76de4cba2dc1e942ba8))
* npm wrapper and release pipeline for v2 ([ab794da](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/ab794dae0105cd8bc49466bcab04d27c6fc38457))
* pin CI/release workflows to Rust 1.94.0 matching rust-toolchain.toml ([41d23ab](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/41d23ab3fd83205773f9289cf95cd142fd2cb1b9))
* pin Rust toolchain to 1.94.0 via rust-toolchain.toml ([fed0e20](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/fed0e20560de0356cb86bf5dc9319af2867e770c))
* PowerShell -and operator parsing in install scripts ([e29bace](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/e29bace4e0dfa80f2a7daa6cabf3ef0936436c26))
* prevent analyze_file_impact from destroying index, fix close_ses… ([5af91cf](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/5af91cf906781b8c902b7ac96637a066a572d915))
* prevent analyze_file_impact from destroying index, fix close_session deadlock ([9e29787](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/9e29787709f064538ff379c234172c11e43d69cd))
* prevent analyze_file_impact index corruption and close_session deadlock ([a7e6ff3](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/a7e6ff393713c9f3be680f62338ebecab71a6731))
* prevent async runtime starvation under concurrent subagent load ([74f1d54](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/74f1d54f0f26dba97a619fb5b69e645c1d702034))
* prevent async runtime starvation under concurrent subagent load ([2ed134a](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/2ed134aa34a82f258eb37be4121c341272cc85d6))
* prevent non-ASCII panic in find_qualified_usages (batch_rename crash) ([8555d0c](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/8555d0ce0b3ed39acf7d170c0878d4e94267a2ef))
* re-trigger workflow after auto-merge for full automation ([2e73e1d](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/2e73e1dbcf110625c08cbd258a9b852590956b2f))
* recurse into mixin/function bodies, guard empty at-rule names ([8a8e717](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/8a8e7178c079078581ac8c6e339128814e16478a))
* refuse to auto-index home dirs, drive roots, and system paths ([d459bbf](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/d459bbf7bac24f9747bb23f7370f62efd328d664))
* reindex from disk after writes, not from in-memory buffer ([d605498](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/d6054988db18ad6cf82e3a82cca2c054a1c5f52b))
* **release:** document conventional commit requirement ([1867bce](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/1867bce6a312079e6edd5b8ccf16fc0b43f4089d))
* rem_euclid for timestamps, generic pub(...) visibility in diff_symbols ([f597c78](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/f597c78fabcec1ce18b4e20665516cd8fd772537))
* replace deprecated macos-13 runner with macos-latest ([4ab6e72](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/4ab6e72f1bfab0f2bdefdf915e6ff3c5d0e472ef))
* resolve 6 confirmed bugs across watcher, daemon, trigram, discovery ([a50b723](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/a50b7232519cd640aa9140f1e0e6c032fac43eeb))
* resolve all actionable issues from external review ([3e11288](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/3e112880a6802182bf59c5159373fc3ab636a240))
* retry PR label lookup with 60s timeout for auto-merge ([1ee07e6](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/1ee07e61c5bae54a6bdeac8949bcd4d7b9d07b0c))
* revert worker_threads override — spawn_blocking handles concurrency ([a5d5d4e](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/a5d5d4e77dfd2d438a42ef2161fd1c7111584abd))
* review feedback — Q3 robust name extraction, Q6 UTF-8 safe truncation ([41e17d2](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/41e17d23a4b4ce9e89d9fdfbceb5ba089a9880a0))
* rewrite open_project_session with double-checked locking (C6) ([b04b0d0](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/b04b0d099fb035ca1bac9c76c49d542cae1d8102))
* robust auto-merge for release-please PRs ([940b9b6](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/940b9b6bab4bfa22bf4455cc6474dea300f213a5))
* search_symbols file count + find_references missing cross-file type refs ([8d40874](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/8d4087446f8f7c980f5e5abe6b16366e6cc5f697))
* security patches, parser improvements, parallelism fixes, and review follow-ups ([2b1d5cb](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/2b1d5cbafed5100ea833d0f4b41da41b1d87cb27))
* show_line_numbers works with around_symbol and around_match (B3) ([4befe8a](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/4befe8a8f8e734e722088632c23ac81489bf42ce))
* simplify release pipeline — let PAT-triggered run handle release ([508fbc2](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/508fbc247d7b54f79cce14526b8e755fca7acdba))
* single-run release pipeline — no second trigger needed ([973428e](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/973428e730d1ea4d42e525597f0fa7048ca57500))
* split-brain after index_folder, empty search_symbols guard, inspect_match bounds check ([00cf4be](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/00cf4be964f1314fa7930d68e31dac2327dced27))
* surface tool panics as immediate error responses instead of stalls ([31ae935](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/31ae935642876711383897ba3b779ea4c2dc7b52))
* thread LineEnding through all edit helpers for CRLF preservation (C1) ([dda40b4](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/dda40b4c0c8a99259a93af4c9ff65bb696e9e337))
* type-aware reference filtering reduces false positive warnings in replace_symbol_body ([b24dd0c](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/b24dd0cdcb5dbed44edb077959c48972563b8845))
* update installer test assertion for execFileSyncFn version check ([f6ed05d](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/f6ed05dd601105a4a3249cf2844b4da91210c560))
* use unique temp files in atomic_write_file (C3) ([dddcb16](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/dddcb16eb85dc294354691e9fc470adbca5ce9bd))
* UX improvements from third review ([648218f](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/648218fe4b70378133ec115dd93cd5a089b44bbc))
* validate splice overlap in batch_rename (C4) ([0c80b74](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/0c80b74903261a09837a7038998bf3d61898d274))
* version-aware npm update + --version flag ([b935bb0](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/b935bb0ea7cc52916abace2435873f19dfe4c01d))


### Performance Improvements

* incremental reverse index updates on file mutation ([e85c445](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/e85c445b7d7e017a961e4de5da851a6ca0e0cd01))

## [0.31.5](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.31.4...v0.31.5) (2026-03-16)


### Bug Fixes

* surface tool panics as immediate error responses instead of stalls ([31ae935](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/31ae935642876711383897ba3b779ea4c2dc7b52))

## [0.31.4](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.31.3...v0.31.4) (2026-03-16)


### Bug Fixes

* prevent non-ASCII panic in find_qualified_usages (batch_rename crash) ([8555d0c](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/8555d0ce0b3ed39acf7d170c0878d4e94267a2ef))

## [0.31.3](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.31.2...v0.31.3) (2026-03-16)


### Bug Fixes

* pin CI/release workflows to Rust 1.94.0 matching rust-toolchain.toml ([41d23ab](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/41d23ab3fd83205773f9289cf95cd142fd2cb1b9))

## [0.31.2](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.31.1...v0.31.2) (2026-03-16)


### Bug Fixes

* pin Rust toolchain to 1.94.0 via rust-toolchain.toml ([fed0e20](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/fed0e20560de0356cb86bf5dc9319af2867e770c))

## [0.31.1](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.31.0...v0.31.1) (2026-03-16)


### Bug Fixes

* daemon lifecycle hardening — stale lock detection, fast-fail proxy, cleanup (DL1-DL4) ([8350d7e](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/8350d7e3b5de2bb16d85d69a817ca459fb43e829))

## [0.31.0](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.30.8...v0.31.0) (2026-03-15)


### Features

* add LineEnding detection and normalization helpers (C1 prep) ([a82a727](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/a82a72763a9060650553c68da33a0e2d5bd8dc95))


### Bug Fixes

* add exe/dll/so/dylib/class to denylist (C2-lite) ([14d0459](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/14d04593df00b7cbc92643aeb5c7109026a045cb))
* handle SIGTERM for daemon graceful shutdown (C5) ([3faef1f](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/3faef1f772ef679f137229cc7fc9d47891c132f6))
* non-ASCII panic in doc scanning and deterministic circuit-breaker (CR1, CR2) ([1e52aaf](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/1e52aaf7468d425fac21371398a631a93d6c5bfe))
* rewrite open_project_session with double-checked locking (C6) ([b04b0d0](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/b04b0d099fb035ca1bac9c76c49d542cae1d8102))
* thread LineEnding through all edit helpers for CRLF preservation (C1) ([dda40b4](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/dda40b4c0c8a99259a93af4c9ff65bb696e9e337))
* use unique temp files in atomic_write_file (C3) ([dddcb16](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/dddcb16eb85dc294354691e9fc470adbca5ce9bd))
* validate splice overlap in batch_rename (C4) ([0c80b74](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/0c80b74903261a09837a7038998bf3d61898d274))

## [0.30.8](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.30.7...v0.30.8) (2026-03-15)


### Bug Fixes

* update installer test assertion for execFileSyncFn version check ([f6ed05d](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/f6ed05dd601105a4a3249cf2844b4da91210c560))

## [0.30.7](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.30.6...v0.30.7) (2026-03-15)


### Bug Fixes

* security patches, parser improvements, parallelism fixes, and review follow-ups ([2b1d5cb](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/2b1d5cbafed5100ea833d0f4b41da41b1d87cb27))

## [0.30.6](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.30.5...v0.30.6) (2026-03-15)


### Bug Fixes

* batch_edit dry_run byte count + auto-detect regex in search_text ([29474c2](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/29474c21bd33b1da6858bdbb4179eaa3ac9611a1))

## [0.30.5](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.30.4...v0.30.5) (2026-03-15)


### Bug Fixes

* get_file_context sections filter masked by 800-byte hook budget ([5ff4c9e](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/5ff4c9e3031e099d7321c5b906ba3109f031e3f7))

## [0.30.4](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.30.3...v0.30.4) (2026-03-15)


### Bug Fixes

* batch_rename review fixes — atomic rollback, dead code, dedup ([0a7844e](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/0a7844ee1b8ce77b462f1f6a3b51b53c1ce17a22))

## [0.30.3](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.30.2...v0.30.3) (2026-03-15)


### Bug Fixes

* revert worker_threads override — spawn_blocking handles concurrency ([a5d5d4e](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/a5d5d4e77dfd2d438a42ef2161fd1c7111584abd))

## [0.30.2](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.30.1...v0.30.2) (2026-03-15)


### Bug Fixes

* prevent async runtime starvation under concurrent subagent load ([74f1d54](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/74f1d54f0f26dba97a619fb5b69e645c1d702034))

## [0.30.1](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.30.0...v0.30.1) (2026-03-15)


### Bug Fixes

* prevent async runtime starvation under concurrent subagent load ([2ed134a](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/2ed134aa34a82f258eb37be4121c341272cc85d6))

## [0.30.0](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.29.1...v0.30.0) (2026-03-15)


### Features

* add AdmissionTier enum and size threshold constants ([48cc242](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/48cc242852a06b463119757408b911b41efcf493))
* add binary content sniff with NUL, UTF-8, and control-byte heuristics ([e7bd071](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/e7bd0713957a611e0fabd42f3f6c0e68b042782f))
* add extension denylist for admission control ([6159487](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/6159487c7468fcb037ae2ed6a603eeb9c56c02b9))
* add SkippedFile struct and store integration for admission tiers ([b94aeeb](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/b94aeeb8758ccce92733fefc74a97858b6ccf978))
* batch_rename supplemental qualified path scan with confidence classification ([e75f2d4](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/e75f2d40d657ea668660d3160c884feaf396ec96))
* clean npm cache after install to reclaim disk space ([b1c4a35](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/b1c4a353fc1d1985c31e363d1be22f7f4e17a440))
* implement admission gate with tiered file classification ([9e69e23](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/9e69e238f50b3364545fa3844cbb5b03ae7ad925))
* show Tier 2 tags and Tier 3 footer in repo_map ([05d23eb](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/05d23eb7b23c06c607e6adacac00ae7edbb2c7dc))
* Sprint 14 — trust fixes + tiered admission control ([b7a9296](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/b7a92963b3f9c55be08e73e04eba6bd70901b1bf))
* wire admission gate into discovery walk ([51c73f7](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/51c73f7b125d13a88179d9e1e2cf535e28839888))


### Bug Fixes

* batch_rename atomic rollback on failure, batch_edit/batch_insert best-effort with correct index state ([6b332f3](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/6b332f3f18484a8e14ed35731961eac98311b18f))
* reindex from disk after writes, not from in-memory buffer ([d605498](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/d6054988db18ad6cf82e3a82cca2c054a1c5f52b))

## [0.29.1](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.29.0...v0.29.1) (2026-03-15)


### Bug Fixes

* daemon proxy deadlock under concurrent tool calls + request governor ([541dd68](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/541dd688e9956d75818733740764320513e9c8ab))

## [0.29.0](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.28.2...v0.29.0) (2026-03-15)


### Features

* analyze_file_impact shows clear status taxonomy (U4) ([263834f](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/263834f3d8dd2a4c22911eed69a506edb7c13bd6))
* batch_edit dry_run mode (U5) ([4166196](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/41661963168aced0d37c7931628c3dcf49f6b550))
* explore filters noise by default (U1) ([f14b702](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/f14b702b0a68ba6c88b5c96327cbdf5d701e5d72))
* get_file_content mode enum for clearer API (U10) ([244be75](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/244be753b08275b80f3bd1d8a11214a74f642f03))
* health shows partial parse file paths (U8) ([8560114](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/856011485f82605d41e93651748bf64db1486c91))
* per-tool call counters in health output (U9) ([d41bfb5](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/d41bfb5730d07b2b0271ee1947eec0306f07375c))
* richer verbosity=signature includes visibility and return type (U6) ([eef2926](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/eef2926f057e3020200bb13cc1dd47b9ee9bf76e))
* search_symbols browse mode without query (U2) ([3326342](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/33263428425acd01a9cfba460d96d0b5534257b5))


### Bug Fixes

* add missing gitignore/noise_class field initializers across codebase ([c8088f9](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/c8088f9f0953b004e015c2a707db89dae3597ced))
* add missing sibling_limit/overflow fields to initializers ([b25f4a5](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/b25f4a5a34a007ad9a56757cd1a62ce7c9f92157))
* around_symbol returns full indexed symbol span (B2) ([3b06c2a](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/3b06c2a735ad3edd0ac691851a944d66797b06f9))
* batch_edit shows ROLLED BACK message on failure (B4) ([3ab8358](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/3ab83587c7bbee77bd1f1cfe1b1980066630da8f))
* batch_insert no extra blank line before function (B1) ([3409548](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/34095482b8275811cb5373003e367c0b07dcfec0))
* show_line_numbers works with around_symbol and around_match (B3) ([4befe8a](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/4befe8a8f8e734e722088632c23ac81489bf42ce))

## [0.28.2](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.28.1...v0.28.2) (2026-03-15)


### Bug Fixes

* code review feedback — tests and safety fixes ([c2454ea](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/c2454ea2bbd1ec0c2f2acb357bd9f158fd101584))
* review feedback — Q3 robust name extraction, Q6 UTF-8 safe truncation ([41e17d2](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/41e17d23a4b4ce9e89d9fdfbceb5ba089a9880a0))

## [0.28.1](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.28.0...v0.28.1) (2026-03-15)


### Bug Fixes

* find_dependents resolves workspace crate paths ([418652a](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/418652a42bd3e1443602cb87cd1eed2d7e4c0574))
* find_dependents resolves workspace crate paths (B4) ([f02819d](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/f02819db942530bcbb974fe946d05224bb953ab6)), closes [#89](https://github.com/special-place-administrator/tokenizor_agentic_mcp/issues/89)

## [0.28.0](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.27.3...v0.28.0) (2026-03-15)


### Features

* improve explore relevance ranking (Q1) ([5b829ca](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/5b829cab9138885daf8479b3fb3a594bc35838d5))
* quality improvements from 3-project eval (Q1-Q6) ([8d23ff4](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/8d23ff4749250d4ad85f12324280543fd8c5e403))
* quality improvements from eval feedback (Q3-Q6) ([79ac714](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/79ac714eb67a2d504be76a4beec7479cfe154385))

## [0.27.3](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.27.2...v0.27.3) (2026-03-15)


### Bug Fixes

* delete_symbol orphaned docs, diff_symbols code_only, glob auto-prefix ([3b1cc4e](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/3b1cc4ed6ae8591ca8afc720158f2241cbec80de))
* delete_symbol orphaned docs, diff_symbols code_only, glob auto-prefix ([b793579](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/b793579b2f1bdfdd7fb266bfa9bf7dd76590ea9e))

## [0.27.2](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.27.1...v0.27.2) (2026-03-15)


### Bug Fixes

* batch_rename catches path-qualified usages ([c2243ff](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/c2243ff058e0ca29848272641eed8c27eec47131))
* batch_rename catches path-qualified usages via literal scan ([2824745](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/282474529928f46e3dec525470244baa3fb68873))

## [0.27.1](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.27.0...v0.27.1) (2026-03-15)


### Bug Fixes

* compute real line numbers for TOML symbols ([d939caa](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/d939caa7d3a587efa7482dc9f4790e7b102e15ac))
* compute real line numbers for TOML symbols ([7dd4697](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/7dd46973f52228193cc98ccb8d01361b75eef808))

## [0.27.0](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.26.0...v0.27.0) (2026-03-15)


### Features

* add frontend asset parsing (HTML, CSS, SCSS) ([a91b625](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/a91b625739c997da8b0a1e5f8cf41b46979aeb65))
* add Html, Css, Scss to LanguageId with extension mapping ([283c592](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/283c59214990c6f316247830c271d868be86a701))
* add tree-sitter-html, tree-sitter-css, tree-sitter-scss dependencies ([3be5ee3](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/3be5ee3dd9544cd9ff03e8d5a3dfe579764547bb))
* add unified edit_capability_for_language, rename check_edit_capability ([1742a17](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/1742a1744842f376c611a7ab8b5cd24e7d214803))
* implement CSS symbol extractor with tests ([39719f4](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/39719f4962657e824f9a82b9c8040be48af71cfd))
* implement HTML/Angular symbol extractor with tests ([4627b52](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/4627b520009e2c8395f39593644499cae428fe75))
* implement SCSS symbol extractor with tests ([2112b1a](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/2112b1a7776db40d5d63ccd12da753fba085aaa9))
* wire HTML, CSS, SCSS extractors into parsing pipeline ([e740f94](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/e740f947007acee5db43a321bb38152e1fed63cf))


### Bug Fixes

* recurse into mixin/function bodies, guard empty at-rule names ([8a8e717](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/8a8e7178c079078581ac8c6e339128814e16478a))

## [0.26.0](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.25.0...v0.26.0) (2026-03-14)


### Features

* add .env file extractor ([44386b1](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/44386b17adfb95f45372f2cd850588e1cf475304))
* add ConfigExtractor trait, EditCapability enum, key escaping ([a46f029](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/a46f0299a62540e5d83c6665bae1b3125f92e955))
* add first-class config file indexing and gated edit support for JSON/TOML/YAML/Markdown/.env ([4bbac75](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/4bbac7599509e62fbd4bc94551eddc277fc8d68f))
* add JSON key-path extractor ([a3485d3](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/a3485d3ef4af680770036df9b1f09d3f243509c3))
* add Json/Toml/Yaml/Markdown/Env to LanguageId, Key/Section to SymbolKind, is_config to FileClassification ([7ccd265](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/7ccd2650cc9ae88018f15fe7968914e3bdb8aada))
* add Markdown section extractor ([cc1a128](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/cc1a128ff48908ee6828476ef951058f09c15ace))
* add TOML key-path extractor ([932b977](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/932b977e402b8f5503988efeba135bf8dea06873))
* add YAML key-path extractor with serde_yml ([c5919e2](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/c5919e20ddc5707889e32b764bf5afdac58ed1fb))
* config file parsing — all extractors, pipeline integration, edit gating, test fixes ([bde2f3d](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/bde2f3d1a80bdd72cc22ed10d227963e4a651d44))
* gate edit tools by config file EditCapability ([7613d11](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/7613d112cfa8c688c85d498808c4f7c740fcb9ce))
* integrate config extractors into parsing pipeline ([961c25b](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/961c25b36a75ab4ea033ce5921f4368ab41a4495))
* PreToolUse hook now intercepts config files for Tokenizor suggestions ([ee88bff](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/ee88bff2f5341e026cbed90b6da7a1dcaaef33eb))

## [0.25.0](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.24.0...v0.25.0) (2026-03-14)


### Features

* PreToolUse hook intercepts Grep/Read/Glob/Edit with Tokenizor suggestions ([1c78000](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/1c780008662d9fb1c5cf1d7e573df64e04a23807))

## [0.24.0](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.23.2...v0.24.0) (2026-03-14)


### Features

* add tooling preference guide and challenge line to README ([8cd028c](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/8cd028cd320d62b75af84da1614955f630d0a07d))

## [0.23.2](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.23.1...v0.23.2) (2026-03-14)


### Bug Fixes

* Gemini CLI init writes correct timeout (120000ms) and trust setting ([b8616eb](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/b8616eb1f5621872e050940b6756c9a04e707668))

## [0.23.1](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.23.0...v0.23.1) (2026-03-14)


### Bug Fixes

* search_symbols file count + find_references missing cross-file type refs ([8d40874](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/8d4087446f8f7c980f5e5abe6b16366e6cc5f697))

## [0.23.0](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.22.4...v0.23.0) (2026-03-14)


### Features

* get_file_content falls back to raw disk read for non-source files ([9bf8ba5](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/9bf8ba5cdc7811b1d24c340d78880a01510b8130))


### Bug Fixes

* find_references file count + get_repo_map full path filter ([89cc588](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/89cc5880c4c7ffb8ed2e09dd9c8bd9d7e573fa52))
* UX improvements from third review ([648218f](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/648218fe4b70378133ec115dd93cd5a089b44bbc))

## [0.22.4](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.22.3...v0.22.4) (2026-03-14)


### Bug Fixes

* add total hit limit to find_references ([d592e13](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/d592e136df4d78c04be59c6a3e73edc7d1fad2c2))


### Performance Improvements

* incremental reverse index updates on file mutation ([e85c445](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/e85c445b7d7e017a961e4de5da851a6ca0e0cd01))

## [0.22.3](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.22.2...v0.22.3) (2026-03-14)


### Bug Fixes

* filter explore noise from CONCEPT_MAP self-matching and generic terms ([8addfaa](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/8addfaaa4646144458ea1c71b1a9fa1de7728826))

## [0.22.2](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.22.1...v0.22.2) (2026-03-14)


### Bug Fixes

* non-blocking cold-start indexing for faster MCP discovery ([acb8743](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/acb874307fc01eaf162cf76de4cba2dc1e942ba8))

## [0.22.1](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.22.0...v0.22.1) (2026-03-14)


### Bug Fixes

* add 'burst' to file watching concept symbol_queries ([930d8e8](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/930d8e87b053af0c1035e6518ca8b0c3ea46b1ee))

## [0.22.0](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.21.3...v0.22.0) (2026-03-14)


### Features

* add module-path boosting to explore (Phase 0) ([2f7dac0](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/2f7dac03d228beb673c16c418d78815a5e145619))
* concept+remainder merging in explore ([c6e93bd](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/c6e93bd04ea9035a9c3a9ab279539f9ebb8ba1d1))
* expand CONCEPT_MAP and add word-boundary matching ([f94e07d](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/f94e07dc29cb51f2055cf05ebea91946f02f1f1a))

## [0.21.3](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.21.2...v0.21.3) (2026-03-14)


### Bug Fixes

* around_line error, diff note, language-scoped warnings, dry-run ([a6a5f70](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/a6a5f701fc1bfb56f7e13cb01f732383e101950a))

## [0.21.2](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.21.1...v0.21.2) (2026-03-14)


### Bug Fixes

* explore text search max_per_file too low for symbol injection ([4a5b67e](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/4a5b67edf156e27cfe21e1f8e4c0b86fea03ff9e))

## [0.21.1](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.21.0...v0.21.1) (2026-03-14)


### Bug Fixes

* auto-correct double-escaped regex patterns in search_text ([e98cd4d](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/e98cd4d6671e129b1bc775ec4dde28129931b22e))
* explore multi-term scoring with enclosing symbol injection ([5f36dab](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/5f36dab73ac26247945d34f769e182e48e6bfbe6))
* follow_refs shows same-file callers and empty-result signal ([b3acea1](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/b3acea139692468421ed85ef655ff958baad008d))
* insert_before uses blank line separator when no doc comments ([2253f7d](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/2253f7da0c14cb4c6d858442af375e5d8552bebe))

## [0.21.0](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.20.6...v0.21.0) (2026-03-14)


### Features

* add doc_byte_range field to SymbolRecord ([5699030](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/569903096ad933cb1099afa0688de821aae9c6d2))
* add DocCommentSpec and scan_doc_range algorithm ([61ab5bb](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/61ab5bb1ddda789f0e69a5f27181ab54a76d4e02))
* add per-language DocCommentSpec and wire into push_symbol ([5a0fff2](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/5a0fff26d9020c5aefe02d4a319727ffc99121ff))
* bump index snapshot version to 3 for doc_byte_range ([c002fcc](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/c002fccfe02f569a28b62615433d99ea7a3be1e0))
* edit tools use doc_byte_range for splice boundaries ([cee3ff2](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/cee3ff29d43078448555b4479a4de399d9731b9e))
* include doc comments in symbol body extraction ([679682b](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/679682b03d9a9548b8b67639c3257b6a5a63ff9c))


### Bug Fixes

* edit_within splice range + multi-line block comment detection ([4dd4ea8](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/4dd4ea84de658b5170d09d42c0200d3bd171ae2b))

## [0.20.6](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.20.5...v0.20.6) (2026-03-13)


### Bug Fixes

* index purge on file delete, richer default symbol context, path-scoped implementations ([ec634b5](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/ec634b5aae1d7dcec5137b70757282efb9c578d2))

## [0.20.5](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.20.4...v0.20.5) (2026-03-13)


### Bug Fixes

* index purge on file delete, richer default symbol context, path-scoped implementations ([1cb084b](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/1cb084b0444f89d825cae0d2d60e631e0cbd54c5))

## [0.20.4](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.20.3...v0.20.4) (2026-03-13)


### Bug Fixes

* rem_euclid for timestamps, generic pub(...) visibility in diff_symbols ([f597c78](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/f597c78fabcec1ce18b4e20665516cd8fd772537))

## [0.20.3](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.20.2...v0.20.3) (2026-03-13)


### Bug Fixes

* address review findings — OR search terms, range validation, depth 3, schema docs, insert spacing, token counter ([249f987](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/249f9876196de831e1dc5d6a34b8dd5cf284e1f1))

## [0.20.2](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.20.1...v0.20.2) (2026-03-13)


### Bug Fixes

* address review findings — diff_symbols filter, search prefix matching, impact messaging, chunk line numbers ([44298df](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/44298df66c3b742f2736fcd33151884b2118cbe6))
* find_dependents follows pub use re-export chains for Rust modules ([a48aee2](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/a48aee2b7180dc0b669f72b8b94f4e36b0284e0a))
* type-aware reference filtering reduces false positive warnings in replace_symbol_body ([b24dd0c](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/b24dd0cdcb5dbed44edb077959c48972563b8845))

## [0.20.1](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.20.0...v0.20.1) (2026-03-13)


### Bug Fixes

* disable git2 SSH/HTTPS features to remove OpenSSL dependency ([0167936](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/0167936069c2481cdbb07fb4e4bb5acdbd483131))

## [0.20.0](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.19.0...v0.20.0) (2026-03-13)


### Features

* add git2 library wrapper for in-process git operations ([dc5e146](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/dc5e146cccc1a8f78af7916104cf9ae87c2ab375))
* replace git CLI with git2 library in tools and diff_symbols ([db3824a](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/db3824aff0197cdc7408a82d71add37e6ae2b2e2))
* replace git log CLI with git2 library in temporal analysis ([f6877eb](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/f6877ebc81e3d8f6a6ebc6001cdbecc29979292c))

## [0.19.0](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.18.0...v0.19.0) (2026-03-13)


### Features

* update README for 24 tools, add CLAUDE.md, rename prompts to tokenizor-* prefix ([949738f](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/949738f88ce47fa3ede4a5e919127787678017bb))

## [0.18.0](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.17.1...v0.18.0) (2026-03-13)


### Features

* add depth parameter to explore for enriched symbol analysis ([a81fdad](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/a81fdad79b2ff06b96e9e841041e617675182652))
* add routing hint, code_only flag, and update stale tool descriptions ([b941eff](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/b941effdef0b608b01bb6394330f65459107f403))

## [0.17.1](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.17.0...v0.17.1) (2026-03-13)


### Bug Fixes

* resolve all actionable issues from external review ([3e11288](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/3e112880a6802182bf59c5159373fc3ab636a240))

## [0.17.0](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.16.2...v0.17.0) (2026-03-13)


### Features

* **edit:** Tier 2 batch tools — batch_edit, batch_rename, batch_insert ([859271d](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/859271d7a1b7f2954335002e2aa3c8588cae2109))

## [0.16.2](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.16.1...v0.16.2) (2026-03-13)


### Bug Fixes

* auto-indent replace_symbol_body + update edit tool descriptions ([a113c7b](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/a113c7b5444656cb3935a22defdede73ba538c2f))

## [0.16.1](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.16.0...v0.16.1) (2026-03-13)


### Bug Fixes

* auto-indent replace_symbol_body + update edit tool descriptions ([d1d22ca](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/d1d22ca3b26b59fcd107ad62e294abe10a0de678))
* auto-indent replace_symbol_body + update edit tool descriptions ([39f8fec](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/39f8fec7b95ccdb2d383c9089f6d267f4a86b69c))

## [0.16.0](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.15.0...v0.16.0) (2026-03-13)


### Features

* add symbol-addressed edit tools (Tier 1) ([3dec094](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/3dec094cb89417e7b7208caea808b151f109dbf1))
* rewrite tool descriptions with NOT-for redirects, fix verbosity polish ([466f207](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/466f207b1959df08f30d04d7e6eb3338938340d0))
* symbol-addressed edit tools + description redirects + verbosity fixes ([ba9e587](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/ba9e587d2c38e08b9e0881ebfc02bbf1c18db283))

## [0.15.0](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.14.2...v0.15.0) (2026-03-13)


### Features

* add token savings — verbosity param, sections filter, compact modes ([0184917](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/018491738218681c5d6c85c6fee267ca321a8aaa))

## [0.14.2](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.14.1...v0.14.2) (2026-03-13)


### Bug Fixes

* simplify release pipeline — let PAT-triggered run handle release ([508fbc2](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/508fbc247d7b54f79cce14526b8e755fca7acdba))

## [0.14.1](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.14.0...v0.14.1) (2026-03-13)


### Bug Fixes

* retry PR label lookup with 60s timeout for auto-merge ([1ee07e6](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/1ee07e61c5bae54a6bdeac8949bcd4d7b9d07b0c))

## [0.14.0](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.13.4...v0.14.0) (2026-03-13)


### Features

* `tokenizor-mcp init` now registers MCP server + bumps to v0.2.1 ([b2126ed](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/b2126eda812237e2bc3dc03b7ef6d2f961c94735))
* **01-01:** rewrite domain types, error.rs, lib.rs — establish v2 module skeleton ([3aa5d92](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/3aa5d92570bd065f2775a08e713e513dffd284d4))
* **01-02:** implement LiveIndex store, discovery, and query modules ([0410419](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/04104198f7e9945b396952c631b5684767fc60f1))
* **01-03:** integration tests + fix retrieval_conformance.rs for v2 ([4a3b93e](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/4a3b93ea1105c90e9c8aee151336ab9632940d07))
* **01-03:** minimal v2 main.rs entry point ([67dc213](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/67dc213e73f86c41a29c57b5b77018fb74713bc1))
* **02-01:** add src/protocol/format.rs with all formatter functions ([368e2c0](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/368e2c08dc3e02fcf7271f304280cd51ac9a6ea7))
* **02-01:** LiveIndex empty/reload/SystemTime, IndexState::Empty, SymbolKind Display ([035277b](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/035277b054cd89c40cf978f7269979796274ba1c))
* **02-02:** all 10 MCP tool handlers + input param structs ([aded9b1](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/aded9b1049e2637983d72c235b7e8ae67a2e6d24))
* **02-02:** TokenizorServer struct + ServerHandler impl + pub mod protocol ([8325190](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/832519015233bd5fa824a18967debc4f8b1602be))
* **02-03:** rewrite main.rs as persistent v2 MCP server ([8f38388](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/8f38388fedceb5aa4c4ca03d6e85b93a0f0a1bb9))
* **03-01:** extended HealthStats with watcher fields + dynamic health_report ([50e25a1](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/50e25a19a6e5b040973fd83abed4cf4b79d55cd9))
* **03-01:** LiveIndex mutation methods + watcher type stubs ([52f7cf2](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/52f7cf23f8bd14550d55390cb59ea5ab2cda1c65))
* **03-02:** implement watcher core — event processing, path normalization, lifecycle ([7028a3b](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/7028a3b467511b99ae345878e656d30c886e360f))
* **03-03:** integration tests + fix blocking recv in run_watcher ([88229cd](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/88229cd5324c0c991653bf43234af156e10dee0b))
* **03-03:** wire file watcher into main.rs, TokenizorServer, and health/index_folder tools ([ddce97d](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/ddce97d5f2550d0840d0a360cbb34ac4e53921b3))
* **04-01:** implement tree-sitter xref extraction for all 6 languages ([12f1904](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/12f1904248ec92603fee24efc9b926eb7b3e1864))
* **04-02:** cross-reference query methods with filtering and alias resolution ([5bea7f9](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/5bea7f9e167024bd243f7f7ab30dd375520b7571))
* **04-02:** verify watcher xref pipeline and add XREF-08 incremental update test ([21ae69a](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/21ae69a11b35e047783a15b9eb91ca608e7686be))
* **04-03:** add find_references, find_dependents, get_context_bundle tool handlers ([fe78101](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/fe781012ef74ddcfe5d4f143776118df67b58a14))
* **05-01:** add sidecar module structure, port/PID file management, and new deps ([47f1606](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/47f160632efd51d85e532e20b4c6d80af89bf65f))
* **05-01:** implement sidecar router, 5 endpoint handlers, and spawn_sidecar ([dd6a61e](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/dd6a61ef700b506e238a0ceeaa160144a976a605))
* **05-02:** add CLI types and hook subcommand with fail-open JSON output ([e4d6715](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/e4d6715e3c195a716735b20a27860091b3ce720f))
* **05-02:** add tokenizor init command — idempotent settings.json merge ([5f6733e](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/5f6733e800157ece7d22f27f2354e0caf9a6b5cf))
* **05-03:** integration tests for sidecar, hooks, and init ([32c6d00](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/32c6d00da8b105b920e837108a3d39b55ea04410))
* **05-03:** wire CLI dispatch and sidecar spawn into main.rs ([d9e4d83](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/d9e4d83e2794d2c8912955ac650d740933f2c879))
* **06-01:** add TokenStats, SidecarState, build_with_budget; update router and server ([72bc6c3](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/72bc6c3dcc994b53ec032f33924b99ac784ca7e9))
* **06-01:** enrich all sidecar handlers with formatted text, budget enforcement, token tracking ([32d67dc](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/32d67dc273eda3651c9783571606c378dbdcd1f9))
* **06-02:** single stdin-routed PostToolUse entry with auto-migration ([c7502b2](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/c7502b2247ffb4ea3aab7f12c8a81b458c1c81af))
* **06-02:** stdin JSON routing, Write subcommand, abs-to-rel path conversion ([bb2d083](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/bb2d0830341f968d33d63e0d0ae6580fbfdc1d36))
* **06-03:** wire token savings from sidecar into MCP health tool ([b8827f8](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/b8827f852646346f6a659bd4c8c242d3c5cb3181))
* **07-01:** add C/C++ xref queries and grammar integration tests ([cbe36ca](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/cbe36caf706bc76a35effaf764abb78eadaaa809))
* **07-02:** create TrigramIndex module and integrate into LiveIndex ([7ee7e94](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/7ee7e944a5b77c4f361d5d52ff4cfff5b1f265e1))
* **07-02:** wire trigram search, scored symbol ranking, and file tree tool ([3abdb3b](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/3abdb3b55c5ab0c35902c6cae208a2d2e71a48bb))
* **07-03:** add persistence module with snapshot types and serialize/deserialize ([2fe7168](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/2fe716875dda0aea9579c0e9c77686a3695afd40))
* **07-03:** wire persistence into main.rs with shutdown hook and startup load path ([4c07981](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/4c079817877fd3f4bd43d83389bb809f1e82964c))
* **07:** add symbol extraction for C#, Ruby, PHP, Swift, Kotlin, Dart, Perl, Elixir ([e33decb](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/e33decb122f3d48838849e7da32e4ea5da336401))
* **07:** add xref queries for C#, Ruby, PHP, Swift, Kotlin, Dart, Perl, Elixir ([2a7f2c4](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/2a7f2c4c67652ae4664919099b93a37f322015f0))
* **07:** upgrade tree-sitter to 0.26 and enable PHP, Swift, Perl parsing ([a83e536](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/a83e5365c1b9bf39ad2b60eafcaf76a774255a81))
* add around-line file content reads ([413abe7](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/413abe7c867edfd26752daa4bf6e7f8b0795f886))
* add around-match file content reads and refresh README ([9406955](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/94069558f45b8b2a0ea57e45410a58a8e96940a8))
* add deterministic file content chunking ([731bebd](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/731bebd00c8042476eb180529e984e78e57b7423))
* add exact-selector context navigation ([36243df](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/36243dffe29b34b91bb5183c4bd0f237d9c145e2))
* add exact-selector symbol context lookup ([fc28210](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/fc2821033c082fc8c002785501652289b112d01b))
* add explore tool for concept-based codebase exploration ([e7a2364](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/e7a23642730253f6e4df005eecf135460db7e6cf))
* add fully automated deployment scripts and quick start ([b2417a2](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/b2417a2194803774d506d826778001b1f56570d4))
* add Gemini CLI support (init, MCP registration, auto-allow) ([b2429b6](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/b2429b62b4e2032521ffbb2f2d1cb8eea0615883))
* add get_co_changes, diff_symbols tools + UX improvements ([c00c2f8](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/c00c2f84395a6a7f680cbc0d32838356ce106dfc))
* add import/export summaries to get_file_context ([62f38a9](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/62f38a949bbf4009e0d94b68a7566a20c0855b37))
* add Mermaid and DOT graph output for find_dependents ([127fed2](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/127fed25b4ff07ce48f82fabc03750c53d98f58b))
* add prebuilt binary distribution via npm and GitHub Releases ([ddbc5db](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/ddbc5db8ace06f955dda1ef9626218314fbabae0))
* add recursive type resolution to get_context_bundle ([d2caaca](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/d2caaca004c764d7593f69a2dce25ddf542e9324))
* add scoped search_symbols filters ([3ec4dc7](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/3ec4dc77d3de2f5ee764bb0438916f265824e78e))
* add trait/interface implementation mapping with find_implementations tool ([4be3610](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/4be36105fa605fca6b3e33e67bdba6fa79258ede))
* auto-allow all Tokenizor tools during init (no more permission prompts) ([948f360](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/948f3605da9279ae67d76f330b737009a526abf2))
* complete Epic 1 — Reliable Local Setup and Workspace Identity ([b539b76](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/b539b7692aa367e50dfbd6760ecc63af1c2148a3))
* complete Phase B - implement trace_symbol tool ([3869941](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/3869941d08a243f65b9ffc18673caac63b22f410))
* complete Phase C - implement inspect_match and locality ranking ([8d0dff9](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/8d0dff9b781fddc03bd7fbaa9c04058042b142b1))
* complete scoped search_text upgrades ([4025717](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/402571778aced351d1cb9106204a917dfd6667dc))
* **control-plane:** land story 4.3 with review fixes ([b84ce37](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/b84ce37c5ea156731a46c45befbc5ec208bcbfa7))
* daemon resilience and zero-touch install ([0d3bd80](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/0d3bd80614c720233ffb188ef1827500e83dbbc6))
* expand file content read ergonomics ([16b3a09](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/16b3a0965d9f05f248cbee4b2fdeff3d9117b57d))
* expand prompt context exact hint routing ([b7b0c42](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/b7b0c427b562c0e07ea0b661679334d279ebe955))
* expand prompt context line hint parsing ([ad0c162](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/ad0c162c74ce4c4fb6b7c2934df027df86455352))
* expand tokenizor shared MCP capabilities ([459bbb5](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/459bbb59d3de7702b66649e67e3ad325ab79b021))
* extend prompt context exact alias routing ([10294c5](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/10294c57e4f97f9c5f8cabc85ac5b2b61fbc620e))
* extend prompt context module alias routing ([1084256](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/10842566f40f7463345aabdff10e93cd5037aeb4))
* extend prompt context slash hint routing ([242ef24](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/242ef240dc6a9aecc15a064087023cdbce45b7e7))
* git temporal intelligence with churn, ownership, and co-change analysis ([d4cd579](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/d4cd579e6f842db7cc2aadd14700d42dd997d411))
* implement Epic 3 — trusted code discovery and verified retrieval ([a06e67a](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/a06e67a094a1060435853eae6b33f07ce09b9375))
* implement Story 2.1 — durable run identity ([0c54f13](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/0c54f13b7d0caf1fba907a18e581bbfd1839a6d0))
* implement Story 2.10 — invalidate indexed state for untrusted use ([d2555cf](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/d2555cf794b2cd037fdce257cd7a50e03f800e52))
* implement Story 2.11 — reject conflicting idempotent replays ([68537e4](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/68537e44264775e57bbfe03bc67b286b4f0f6610))
* implement Story 2.2 — quality-focus language indexing ([b6f6f6f](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/b6f6f6f7a11ce63fd749e7e8d4e2f5d1821bb006))
* implement Story 2.3 — persist file/symbol metadata ([a1c7342](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/a1c7342af18b21ae75de0b9c1bf7266d9ddbbb15))
* implement Story 2.4 — broader language onboarding pattern ([70cc654](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/70cc654c7975ef035875c6708ab09b1bd941ac57))
* implement Story 2.5 — run status and health inspection ([9e07b71](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/9e07b71d2e8f1fff0644eca472fcb0d41d1a3232))
* implement Story 2.7 — cancel an active indexing run safely ([9ba4a5d](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/9ba4a5d2f2856a7236428e26cd2dfa924a257f0f))
* implement Story 2.8 — checkpoint long-running indexing work ([1055568](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/105556817d2cd10078dd0eab0d9c794dac674cdd))
* implement Story 2.9 — re-index managed repository deterministically ([7696d7c](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/7696d7cd0b32bc8eac953a37af55db2b768f9d4c))
* improve prompt context symbol disambiguation ([144377d](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/144377daef8adeb5a7e80c87b441964ba96cd495))
* module-path-aware find_dependents for lib.rs, mod.rs, __init__.py, index.js ([ea2655c](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/ea2655c4c68f17bf42e914da5aa57e86c456f468))
* search_files changed_with parameter — find co-changing files via git temporal coupling ([95b5901](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/95b5901524cce5073d318c151d8c02c88201e621))
* search_text follow_refs — inline callers of enclosing symbol ([ae64a9a](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/ae64a9a12284953e7ece3e8e0da39389e533e398))
* search_text group_by parameter — deduplicate by symbol or filter imports ([8fcf8a7](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/8fcf8a7fc36685ee8688b02be08461f08971be97))
* start Phase B - implement trace_symbol tool and add handoff summary ([dd3af33](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/dd3af336acb024ada2b76d51d5ea35428e751671))
* **story-4.6:** complete IntegrityEvent instrumentation and land story ([7e8057b](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/7e8057bfbe9f541467afba8435b9e74ccddc8573))
* **story-4.7:** unified action classification with review fixes ([78dad2a](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/78dad2a0398f028265233235556dbe00f52c919e))
* suppress noisy search_symbols results by default ([3255928](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/32559289e0242d755af06896f0aa4d902a002a55))
* symbol-aware context in search_text — show enclosing symbol for each match ([73ee432](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/73ee43249263c5338236c24d00b7c645da9e4d4a))
* tokenizor v2 rewrite — in-memory LiveIndex with parasitic hook integration ([3cbc63c](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/3cbc63c350f2cafd8b77601db3235bdbba779271))


### Bug Fixes

* **02-01:** mark doctest as text to fix compilation ([92e5998](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/92e5998d6f15419c5cdde7da370abb3ea147153f))
* **05-02:** re-add pub mod cli to lib.rs after plan 01 metadata commit overwrote it ([79cb27e](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/79cb27e01e3c26e84fa88c7c7a34e588608071fd))
* **06-02:** make hook helper fns pub and fix run_hook signature in integration tests ([36d45de](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/36d45defe68af2996502c94b5fa7008a5a2222ef))
* **07:** use box-drawing chars in tier headers per CONTEXT.md ([bb22570](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/bb225701a514c477c376e7e2bc0763c667381ed6))
* add actions:write permission for workflow re-trigger ([83aeef5](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/83aeef5cc953782045dd6620c75d0c48bde461d4))
* address code review findings for Story 2.2 ([27fd538](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/27fd538bb9604e7f3c8f8b1553743ae0b581b58b))
* address code review findings for Story 2.3 ([a6c70c0](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/a6c70c01b5dfe8416d998ffcfafa3f8199e1e1c6))
* address code review findings for Story 2.4 ([2383dd7](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/2383dd74ad9bb8659dc38a169116c5a8a4df5af4))
* address code review findings for Story 2.6 ([8609d1c](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/8609d1caacce4c4e026c52ec5fc3ec7cebbec9c7))
* address code review findings for Story 2.8 ([d105124](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/d105124c74aa8a05ef2bedfe266cd76785c29cc5))
* auto-merge release-please PRs for continuous deployment ([e58ce57](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/e58ce57ce77d56e66219a6e7663459f72bfb8dc2))
* auto-register repo on index_folder and clear invalidation on reindex ([49ad871](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/49ad871bb43fde64ceddb9e5f77a8e2ab4ddc78b))
* **ci:** drop macOS builds, keep Windows and Linux only ([d265d65](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/d265d65f1cfe89d9e7e29ce12f45fe7257e3cddb))
* **ci:** use macos-latest for x64 cross-compile (macos-13 deprecated) ([bb9d65c](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/bb9d65c8b9ebbdb8f65920830dc97fd70771f29f))
* expose typed parameter schemas for all 18 MCP tools ([c8369d8](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/c8369d8c138bb18e5c7b546cb4d5d296087178a6))
* gate Windows-specific path tests with #[cfg(windows)] ([6d9f0b9](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/6d9f0b9a727a215bf499bd0329c0d107823f6a5c))
* gate Windows-specific path tests with #[cfg(windows)] ([dcc963b](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/dcc963b4d36c2048b7ad82b9dce320bbfb22b50e))
* gate Windows-specific path tests with #[cfg(windows)] ([df57ac0](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/df57ac0a8c98564c80896b91ac04c10bd18a9d7a))
* gate Windows-specific path tests with #[cfg(windows)] ([1710de0](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/1710de0ca89d0bffe124994d91b2b714ea389312))
* gate Windows-specific path tests with #[cfg(windows)] ([32f2964](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/32f2964da4f41897ac4988393968fde7505662f5))
* gate Windows-specific path tests with #[cfg(windows)] ([a1cae52](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/a1cae520cbf8809e2d4c97d6f21307012c554509))
* handle locked binary on Windows during npm update ([b57aa8c](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/b57aa8cf25fbcaf8e3e6e8d6625f7f989418c43c))
* hook detection for tokenizor-mcp binary name and npx cache warning ([d0ad70a](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/d0ad70a52297826c2187499d62e030ca55b4ee6d))
* improve context_bundle output quality and symbol_context guidance ([45eb6e4](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/45eb6e412bd1abf76d3430f761def6f319a3384d))
* improve file watcher burst handling and evict idle trackers ([442d240](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/442d24031d71607e4d84d47e32d70a65f2ec5a4c))
* improve search ranking, symbol diff accuracy, test filtering, and error messages ([13ebb36](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/13ebb3637075c2e1bf6f187b5f07722c2cd9ecec))
* include tool description rewrites in release ([afbad0c](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/afbad0cfeb117ff29a9b77d2673531ceff0941cb))
* install binary to ~/.tokenizor/bin/ to avoid Windows file-lock ([da9c40a](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/da9c40a2ccd4987d061e574dbcc5f18f13a2679c))
* keep each Where-Object filter as a single-line expression. ([e29bace](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/e29bace4e0dfa80f2a7daa6cabf3ef0936436c26))
* lenient parameter deserialization for MCP clients that stringify values ([5d613d4](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/5d613d4b9e06e296b3f3ce9bbd4d133a0a94b726))
* make installer tests host-agnostic ([6eb0bfa](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/6eb0bfada2f70bc86a4974a1f812bc7f315a63d0))
* make npm updates replace locked windows binaries ([da3f24d](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/da3f24d808aee39512545e29db989b7d4bb2f428))
* npm wrapper and release pipeline for v2 ([ab794da](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/ab794dae0105cd8bc49466bcab04d27c6fc38457))
* PowerShell -and operator parsing in install scripts ([e29bace](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/e29bace4e0dfa80f2a7daa6cabf3ef0936436c26))
* prevent analyze_file_impact from destroying index, fix close_ses… ([5af91cf](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/5af91cf906781b8c902b7ac96637a066a572d915))
* prevent analyze_file_impact from destroying index, fix close_session deadlock ([9e29787](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/9e29787709f064538ff379c234172c11e43d69cd))
* prevent analyze_file_impact index corruption and close_session deadlock ([a7e6ff3](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/a7e6ff393713c9f3be680f62338ebecab71a6731))
* re-trigger workflow after auto-merge for full automation ([2e73e1d](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/2e73e1dbcf110625c08cbd258a9b852590956b2f))
* refuse to auto-index home dirs, drive roots, and system paths ([d459bbf](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/d459bbf7bac24f9747bb23f7370f62efd328d664))
* **release:** document conventional commit requirement ([1867bce](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/1867bce6a312079e6edd5b8ccf16fc0b43f4089d))
* replace deprecated macos-13 runner with macos-latest ([4ab6e72](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/4ab6e72f1bfab0f2bdefdf915e6ff3c5d0e472ef))
* resolve 6 confirmed bugs across watcher, daemon, trigram, discovery ([a50b723](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/a50b7232519cd640aa9140f1e0e6c032fac43eeb))
* robust auto-merge for release-please PRs ([940b9b6](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/940b9b6bab4bfa22bf4455cc6474dea300f213a5))
* simplify deployment to standard MCP lifecycle ([aebf7f8](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/aebf7f85703a9010793ac4030d16dde98b7167c2))
* single-run release pipeline — no second trigger needed ([973428e](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/973428e730d1ea4d42e525597f0fa7048ca57500))
* split-brain after index_folder, empty search_symbols guard, inspect_match bounds check ([00cf4be](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/00cf4be964f1314fa7930d68e31dac2327dced27))
* **story-4.6:** code review fixes for operational history ([b8c9ab6](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/b8c9ab6bda749e1e0428c4ba5706db807ea31a9d))
* version-aware npm update + --version flag ([b935bb0](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/b935bb0ea7cc52916abace2435873f19dfe4c01d))

## [0.13.4](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.13.3...v0.13.4) (2026-03-13)


### Bug Fixes

* re-trigger workflow after auto-merge for full automation ([2e73e1d](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/2e73e1dbcf110625c08cbd258a9b852590956b2f))

## [0.13.3](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.13.2...v0.13.3) (2026-03-13)


### Bug Fixes

* robust auto-merge for release-please PRs ([940b9b6](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/940b9b6bab4bfa22bf4455cc6474dea300f213a5))

## [0.13.2](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.13.1...v0.13.2) (2026-03-13)


### Bug Fixes

* auto-merge release-please PRs for continuous deployment ([e58ce57](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/e58ce57ce77d56e66219a6e7663459f72bfb8dc2))

## [0.13.1](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.13.0...v0.13.1) (2026-03-13)


### Bug Fixes

* include tool description rewrites in release ([afbad0c](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/afbad0cfeb117ff29a9b77d2673531ceff0941cb))

## [0.13.0](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.12.0...v0.13.0) (2026-03-13)


### Features

* add get_co_changes, diff_symbols tools + UX improvements ([c00c2f8](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/c00c2f84395a6a7f680cbc0d32838356ce106dfc))


### Bug Fixes

* lenient parameter deserialization for MCP clients that stringify values ([5d613d4](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/5d613d4b9e06e296b3f3ce9bbd4d133a0a94b726))

## [0.12.0](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.11.4...v0.12.0) (2026-03-13)


### Features

* add explore tool for concept-based codebase exploration ([e7a2364](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/e7a23642730253f6e4df005eecf135460db7e6cf))
* add Gemini CLI support (init, MCP registration, auto-allow) ([b2429b6](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/b2429b62b4e2032521ffbb2f2d1cb8eea0615883))
* auto-allow all Tokenizor tools during init (no more permission prompts) ([948f360](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/948f3605da9279ae67d76f330b737009a526abf2))
* search_files changed_with parameter — find co-changing files via git temporal coupling ([95b5901](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/95b5901524cce5073d318c151d8c02c88201e621))
* search_text follow_refs — inline callers of enclosing symbol ([ae64a9a](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/ae64a9a12284953e7ece3e8e0da39389e533e398))
* search_text group_by parameter — deduplicate by symbol or filter imports ([8fcf8a7](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/8fcf8a7fc36685ee8688b02be08461f08971be97))
* symbol-aware context in search_text — show enclosing symbol for each match ([73ee432](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/73ee43249263c5338236c24d00b7c645da9e4d4a))


### Bug Fixes

* gate Windows-specific path tests with #[cfg(windows)] ([6d9f0b9](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/6d9f0b9a727a215bf499bd0329c0d107823f6a5c))
* split-brain after index_folder, empty search_symbols guard, inspect_match bounds check ([00cf4be](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/00cf4be964f1314fa7930d68e31dac2327dced27))

## [0.11.4](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.11.3...v0.11.4) (2026-03-13)


### Bug Fixes

* gate Windows-specific path tests with #[cfg(windows)] ([dcc963b](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/dcc963b4d36c2048b7ad82b9dce320bbfb22b50e))
* gate Windows-specific path tests with #[cfg(windows)] ([df57ac0](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/df57ac0a8c98564c80896b91ac04c10bd18a9d7a))

## [0.11.3](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.11.2...v0.11.3) (2026-03-13)


### Bug Fixes

* gate Windows-specific path tests with #[cfg(windows)] ([1710de0](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/1710de0ca89d0bffe124994d91b2b714ea389312))
* gate Windows-specific path tests with #[cfg(windows)] ([32f2964](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/32f2964da4f41897ac4988393968fde7505662f5))

## [0.11.2](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.11.1...v0.11.2) (2026-03-13)


### Bug Fixes

* prevent analyze_file_impact index corruption and close_session deadlock ([a7e6ff3](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/a7e6ff393713c9f3be680f62338ebecab71a6731))

## [0.11.1](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.11.0...v0.11.1) (2026-03-13)


### Bug Fixes

* prevent analyze_file_impact from destroying index, fix close_ses… ([5af91cf](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/5af91cf906781b8c902b7ac96637a066a572d915))
* prevent analyze_file_impact from destroying index, fix close_session deadlock ([9e29787](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/9e29787709f064538ff379c234172c11e43d69cd))

## [0.11.0](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.10.0...v0.11.0) (2026-03-13)


### Features

* complete Phase B - implement trace_symbol tool ([3869941](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/3869941d08a243f65b9ffc18673caac63b22f410))
* complete Phase C - implement inspect_match and locality ranking ([8d0dff9](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/8d0dff9b781fddc03bd7fbaa9c04058042b142b1))
* start Phase B - implement trace_symbol tool and add handoff summary ([dd3af33](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/dd3af336acb024ada2b76d51d5ea35428e751671))


### Bug Fixes

* improve context_bundle output quality and symbol_context guidance ([45eb6e4](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/45eb6e412bd1abf76d3430f761def6f319a3384d))
* improve file watcher burst handling and evict idle trackers ([442d240](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/442d24031d71607e4d84d47e32d70a65f2ec5a4c))
* resolve 6 confirmed bugs across watcher, daemon, trigram, discovery ([a50b723](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/a50b7232519cd640aa9140f1e0e6c032fac43eeb))

## [0.10.0](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.9.1...v0.10.0) (2026-03-12)


### Features

* git temporal intelligence with churn, ownership, and co-change analysis ([d4cd579](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/d4cd579e6f842db7cc2aadd14700d42dd997d411))

## [0.9.1](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.9.0...v0.9.1) (2026-03-12)


### Bug Fixes

* keep each Where-Object filter as a single-line expression. ([e29bace](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/e29bace4e0dfa80f2a7daa6cabf3ef0936436c26))
* PowerShell -and operator parsing in install scripts ([e29bace](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/e29bace4e0dfa80f2a7daa6cabf3ef0936436c26))

## [0.9.0](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.8.0...v0.9.0) (2026-03-12)


### Features

* daemon resilience and zero-touch install ([0d3bd80](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/0d3bd80614c720233ffb188ef1827500e83dbbc6))

## [0.8.0](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.7.0...v0.8.0) (2026-03-12)


### Features

* add trait/interface implementation mapping with find_implementations tool ([4be3610](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/4be36105fa605fca6b3e33e67bdba6fa79258ede))

## [0.7.0](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.6.0...v0.7.0) (2026-03-12)


### Features

* add import/export summaries to get_file_context ([62f38a9](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/62f38a949bbf4009e0d94b68a7566a20c0855b37))

## [0.6.0](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.5.0...v0.6.0) (2026-03-12)


### Features

* add recursive type resolution to get_context_bundle ([d2caaca](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/d2caaca004c764d7593f69a2dce25ddf542e9324))

## [0.5.0](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.4.2...v0.5.0) (2026-03-12)


### Features

* add Mermaid and DOT graph output for find_dependents ([127fed2](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/127fed25b4ff07ce48f82fabc03750c53d98f58b))

## [0.4.2](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.4.1...v0.4.2) (2026-03-12)


### Bug Fixes

* improve search ranking, symbol diff accuracy, test filtering, and error messages ([13ebb36](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/13ebb3637075c2e1bf6f187b5f07722c2cd9ecec))

## [0.4.1](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/v0.4.0...v0.4.1) (2026-03-12)


### Bug Fixes

* **release:** document conventional commit requirement ([1867bce](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/1867bce6a312079e6edd5b8ccf16fc0b43f4089d))

## [0.4.0](https://github.com/special-place-administrator/tokenizor_agentic_mcp/compare/tokenizor_agentic_mcp-v0.3.12...tokenizor_agentic_mcp-v0.4.0) (2026-03-12)


### Features

* `tokenizor-mcp init` now registers MCP server + bumps to v0.2.1 ([b2126ed](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/b2126eda812237e2bc3dc03b7ef6d2f961c94735))
* **01-01:** rewrite domain types, error.rs, lib.rs — establish v2 module skeleton ([3aa5d92](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/3aa5d92570bd065f2775a08e713e513dffd284d4))
* **01-02:** implement LiveIndex store, discovery, and query modules ([0410419](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/04104198f7e9945b396952c631b5684767fc60f1))
* **01-03:** integration tests + fix retrieval_conformance.rs for v2 ([4a3b93e](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/4a3b93ea1105c90e9c8aee151336ab9632940d07))
* **01-03:** minimal v2 main.rs entry point ([67dc213](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/67dc213e73f86c41a29c57b5b77018fb74713bc1))
* **02-01:** add src/protocol/format.rs with all formatter functions ([368e2c0](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/368e2c08dc3e02fcf7271f304280cd51ac9a6ea7))
* **02-01:** LiveIndex empty/reload/SystemTime, IndexState::Empty, SymbolKind Display ([035277b](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/035277b054cd89c40cf978f7269979796274ba1c))
* **02-02:** all 10 MCP tool handlers + input param structs ([aded9b1](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/aded9b1049e2637983d72c235b7e8ae67a2e6d24))
* **02-02:** TokenizorServer struct + ServerHandler impl + pub mod protocol ([8325190](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/832519015233bd5fa824a18967debc4f8b1602be))
* **02-03:** rewrite main.rs as persistent v2 MCP server ([8f38388](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/8f38388fedceb5aa4c4ca03d6e85b93a0f0a1bb9))
* **03-01:** extended HealthStats with watcher fields + dynamic health_report ([50e25a1](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/50e25a19a6e5b040973fd83abed4cf4b79d55cd9))
* **03-01:** LiveIndex mutation methods + watcher type stubs ([52f7cf2](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/52f7cf23f8bd14550d55390cb59ea5ab2cda1c65))
* **03-02:** implement watcher core — event processing, path normalization, lifecycle ([7028a3b](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/7028a3b467511b99ae345878e656d30c886e360f))
* **03-03:** integration tests + fix blocking recv in run_watcher ([88229cd](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/88229cd5324c0c991653bf43234af156e10dee0b))
* **03-03:** wire file watcher into main.rs, TokenizorServer, and health/index_folder tools ([ddce97d](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/ddce97d5f2550d0840d0a360cbb34ac4e53921b3))
* **04-01:** implement tree-sitter xref extraction for all 6 languages ([12f1904](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/12f1904248ec92603fee24efc9b926eb7b3e1864))
* **04-02:** cross-reference query methods with filtering and alias resolution ([5bea7f9](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/5bea7f9e167024bd243f7f7ab30dd375520b7571))
* **04-02:** verify watcher xref pipeline and add XREF-08 incremental update test ([21ae69a](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/21ae69a11b35e047783a15b9eb91ca608e7686be))
* **04-03:** add find_references, find_dependents, get_context_bundle tool handlers ([fe78101](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/fe781012ef74ddcfe5d4f143776118df67b58a14))
* **05-01:** add sidecar module structure, port/PID file management, and new deps ([47f1606](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/47f160632efd51d85e532e20b4c6d80af89bf65f))
* **05-01:** implement sidecar router, 5 endpoint handlers, and spawn_sidecar ([dd6a61e](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/dd6a61ef700b506e238a0ceeaa160144a976a605))
* **05-02:** add CLI types and hook subcommand with fail-open JSON output ([e4d6715](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/e4d6715e3c195a716735b20a27860091b3ce720f))
* **05-02:** add tokenizor init command — idempotent settings.json merge ([5f6733e](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/5f6733e800157ece7d22f27f2354e0caf9a6b5cf))
* **05-03:** integration tests for sidecar, hooks, and init ([32c6d00](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/32c6d00da8b105b920e837108a3d39b55ea04410))
* **05-03:** wire CLI dispatch and sidecar spawn into main.rs ([d9e4d83](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/d9e4d83e2794d2c8912955ac650d740933f2c879))
* **06-01:** add TokenStats, SidecarState, build_with_budget; update router and server ([72bc6c3](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/72bc6c3dcc994b53ec032f33924b99ac784ca7e9))
* **06-01:** enrich all sidecar handlers with formatted text, budget enforcement, token tracking ([32d67dc](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/32d67dc273eda3651c9783571606c378dbdcd1f9))
* **06-02:** single stdin-routed PostToolUse entry with auto-migration ([c7502b2](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/c7502b2247ffb4ea3aab7f12c8a81b458c1c81af))
* **06-02:** stdin JSON routing, Write subcommand, abs-to-rel path conversion ([bb2d083](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/bb2d0830341f968d33d63e0d0ae6580fbfdc1d36))
* **06-03:** wire token savings from sidecar into MCP health tool ([b8827f8](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/b8827f852646346f6a659bd4c8c242d3c5cb3181))
* **07-01:** add C/C++ xref queries and grammar integration tests ([cbe36ca](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/cbe36caf706bc76a35effaf764abb78eadaaa809))
* **07-02:** create TrigramIndex module and integrate into LiveIndex ([7ee7e94](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/7ee7e944a5b77c4f361d5d52ff4cfff5b1f265e1))
* **07-02:** wire trigram search, scored symbol ranking, and file tree tool ([3abdb3b](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/3abdb3b55c5ab0c35902c6cae208a2d2e71a48bb))
* **07-03:** add persistence module with snapshot types and serialize/deserialize ([2fe7168](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/2fe716875dda0aea9579c0e9c77686a3695afd40))
* **07-03:** wire persistence into main.rs with shutdown hook and startup load path ([4c07981](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/4c079817877fd3f4bd43d83389bb809f1e82964c))
* **07:** add symbol extraction for C#, Ruby, PHP, Swift, Kotlin, Dart, Perl, Elixir ([e33decb](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/e33decb122f3d48838849e7da32e4ea5da336401))
* **07:** add xref queries for C#, Ruby, PHP, Swift, Kotlin, Dart, Perl, Elixir ([2a7f2c4](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/2a7f2c4c67652ae4664919099b93a37f322015f0))
* **07:** upgrade tree-sitter to 0.26 and enable PHP, Swift, Perl parsing ([a83e536](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/a83e5365c1b9bf39ad2b60eafcaf76a774255a81))
* add around-line file content reads ([413abe7](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/413abe7c867edfd26752daa4bf6e7f8b0795f886))
* add around-match file content reads and refresh README ([9406955](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/94069558f45b8b2a0ea57e45410a58a8e96940a8))
* add deterministic file content chunking ([731bebd](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/731bebd00c8042476eb180529e984e78e57b7423))
* add exact-selector context navigation ([36243df](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/36243dffe29b34b91bb5183c4bd0f237d9c145e2))
* add exact-selector symbol context lookup ([fc28210](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/fc2821033c082fc8c002785501652289b112d01b))
* add fully automated deployment scripts and quick start ([b2417a2](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/b2417a2194803774d506d826778001b1f56570d4))
* add prebuilt binary distribution via npm and GitHub Releases ([ddbc5db](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/ddbc5db8ace06f955dda1ef9626218314fbabae0))
* add scoped search_symbols filters ([3ec4dc7](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/3ec4dc77d3de2f5ee764bb0438916f265824e78e))
* complete Epic 1 — Reliable Local Setup and Workspace Identity ([b539b76](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/b539b7692aa367e50dfbd6760ecc63af1c2148a3))
* complete scoped search_text upgrades ([4025717](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/402571778aced351d1cb9106204a917dfd6667dc))
* **control-plane:** land story 4.3 with review fixes ([b84ce37](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/b84ce37c5ea156731a46c45befbc5ec208bcbfa7))
* expand file content read ergonomics ([16b3a09](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/16b3a0965d9f05f248cbee4b2fdeff3d9117b57d))
* expand prompt context exact hint routing ([b7b0c42](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/b7b0c427b562c0e07ea0b661679334d279ebe955))
* expand prompt context line hint parsing ([ad0c162](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/ad0c162c74ce4c4fb6b7c2934df027df86455352))
* expand tokenizor shared MCP capabilities ([459bbb5](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/459bbb59d3de7702b66649e67e3ad325ab79b021))
* extend prompt context exact alias routing ([10294c5](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/10294c57e4f97f9c5f8cabc85ac5b2b61fbc620e))
* extend prompt context module alias routing ([1084256](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/10842566f40f7463345aabdff10e93cd5037aeb4))
* extend prompt context slash hint routing ([242ef24](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/242ef240dc6a9aecc15a064087023cdbce45b7e7))
* implement Epic 3 — trusted code discovery and verified retrieval ([a06e67a](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/a06e67a094a1060435853eae6b33f07ce09b9375))
* implement Story 2.1 — durable run identity ([0c54f13](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/0c54f13b7d0caf1fba907a18e581bbfd1839a6d0))
* implement Story 2.10 — invalidate indexed state for untrusted use ([d2555cf](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/d2555cf794b2cd037fdce257cd7a50e03f800e52))
* implement Story 2.11 — reject conflicting idempotent replays ([68537e4](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/68537e44264775e57bbfe03bc67b286b4f0f6610))
* implement Story 2.2 — quality-focus language indexing ([b6f6f6f](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/b6f6f6f7a11ce63fd749e7e8d4e2f5d1821bb006))
* implement Story 2.3 — persist file/symbol metadata ([a1c7342](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/a1c7342af18b21ae75de0b9c1bf7266d9ddbbb15))
* implement Story 2.4 — broader language onboarding pattern ([70cc654](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/70cc654c7975ef035875c6708ab09b1bd941ac57))
* implement Story 2.5 — run status and health inspection ([9e07b71](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/9e07b71d2e8f1fff0644eca472fcb0d41d1a3232))
* implement Story 2.7 — cancel an active indexing run safely ([9ba4a5d](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/9ba4a5d2f2856a7236428e26cd2dfa924a257f0f))
* implement Story 2.8 — checkpoint long-running indexing work ([1055568](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/105556817d2cd10078dd0eab0d9c794dac674cdd))
* implement Story 2.9 — re-index managed repository deterministically ([7696d7c](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/7696d7cd0b32bc8eac953a37af55db2b768f9d4c))
* improve prompt context symbol disambiguation ([144377d](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/144377daef8adeb5a7e80c87b441964ba96cd495))
* module-path-aware find_dependents for lib.rs, mod.rs, __init__.py, index.js ([ea2655c](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/ea2655c4c68f17bf42e914da5aa57e86c456f468))
* **story-4.6:** complete IntegrityEvent instrumentation and land story ([7e8057b](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/7e8057bfbe9f541467afba8435b9e74ccddc8573))
* **story-4.7:** unified action classification with review fixes ([78dad2a](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/78dad2a0398f028265233235556dbe00f52c919e))
* suppress noisy search_symbols results by default ([3255928](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/32559289e0242d755af06896f0aa4d902a002a55))
* tokenizor v2 rewrite — in-memory LiveIndex with parasitic hook integration ([3cbc63c](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/3cbc63c350f2cafd8b77601db3235bdbba779271))


### Bug Fixes

* **02-01:** mark doctest as text to fix compilation ([92e5998](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/92e5998d6f15419c5cdde7da370abb3ea147153f))
* **05-02:** re-add pub mod cli to lib.rs after plan 01 metadata commit overwrote it ([79cb27e](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/79cb27e01e3c26e84fa88c7c7a34e588608071fd))
* **06-02:** make hook helper fns pub and fix run_hook signature in integration tests ([36d45de](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/36d45defe68af2996502c94b5fa7008a5a2222ef))
* **07:** use box-drawing chars in tier headers per CONTEXT.md ([bb22570](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/bb225701a514c477c376e7e2bc0763c667381ed6))
* address code review findings for Story 2.2 ([27fd538](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/27fd538bb9604e7f3c8f8b1553743ae0b581b58b))
* address code review findings for Story 2.3 ([a6c70c0](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/a6c70c01b5dfe8416d998ffcfafa3f8199e1e1c6))
* address code review findings for Story 2.4 ([2383dd7](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/2383dd74ad9bb8659dc38a169116c5a8a4df5af4))
* address code review findings for Story 2.6 ([8609d1c](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/8609d1caacce4c4e026c52ec5fc3ec7cebbec9c7))
* address code review findings for Story 2.8 ([d105124](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/d105124c74aa8a05ef2bedfe266cd76785c29cc5))
* auto-register repo on index_folder and clear invalidation on reindex ([49ad871](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/49ad871bb43fde64ceddb9e5f77a8e2ab4ddc78b))
* **ci:** drop macOS builds, keep Windows and Linux only ([d265d65](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/d265d65f1cfe89d9e7e29ce12f45fe7257e3cddb))
* **ci:** use macos-latest for x64 cross-compile (macos-13 deprecated) ([bb9d65c](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/bb9d65c8b9ebbdb8f65920830dc97fd70771f29f))
* expose typed parameter schemas for all 18 MCP tools ([c8369d8](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/c8369d8c138bb18e5c7b546cb4d5d296087178a6))
* handle locked binary on Windows during npm update ([b57aa8c](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/b57aa8cf25fbcaf8e3e6e8d6625f7f989418c43c))
* hook detection for tokenizor-mcp binary name and npx cache warning ([d0ad70a](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/d0ad70a52297826c2187499d62e030ca55b4ee6d))
* install binary to ~/.tokenizor/bin/ to avoid Windows file-lock ([da9c40a](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/da9c40a2ccd4987d061e574dbcc5f18f13a2679c))
* make installer tests host-agnostic ([6eb0bfa](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/6eb0bfada2f70bc86a4974a1f812bc7f315a63d0))
* make npm updates replace locked windows binaries ([da3f24d](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/da3f24d808aee39512545e29db989b7d4bb2f428))
* npm wrapper and release pipeline for v2 ([ab794da](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/ab794dae0105cd8bc49466bcab04d27c6fc38457))
* refuse to auto-index home dirs, drive roots, and system paths ([d459bbf](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/d459bbf7bac24f9747bb23f7370f62efd328d664))
* replace deprecated macos-13 runner with macos-latest ([4ab6e72](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/4ab6e72f1bfab0f2bdefdf915e6ff3c5d0e472ef))
* simplify deployment to standard MCP lifecycle ([aebf7f8](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/aebf7f85703a9010793ac4030d16dde98b7167c2))
* **story-4.6:** code review fixes for operational history ([b8c9ab6](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/b8c9ab6bda749e1e0428c4ba5706db807ea31a9d))
* version-aware npm update + --version flag ([b935bb0](https://github.com/special-place-administrator/tokenizor_agentic_mcp/commit/b935bb0ea7cc52916abace2435873f19dfe4c01d))

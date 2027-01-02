# Secret values masked in output, files never withheld

Owner ruling, 2026-12-01: "misbehaving tools are a reason for LLM to drop them and
not use them ... instead of blocking LLM from getting what it wants, we should
properly format output to be helpful to it." Before this change a file with one
flagged value was withheld whole: no symbols, no search hits, no reads. Now every
file is indexed with its real content and only the flagged values are hidden.

## How a value is hidden

- `src/knowledge/masking.rs` `compute_masks` turns the detector's findings into
  byte ranges that cover the whole value (`widen_to_value_bounds`), not just the
  part the rule matched. Files that are secret by name (`.env`, key files,
  `.netrc`, credential stores) mask every value after `=` or `:` except
  placeholders, references and empty values; a quoted value whose closing quote
  is on a later line is masked up to that quote, and the content detector runs on
  these files too, so a private key pasted into a `.env` value is masked line for
  line. A private key masks its body and keeps the armour lines. When the
  detector cannot run on a file, the whole file is masked and the rule id is
  `secret.detector.indeterminate`; a file secret by name keeps its by-name masks
  instead.
- `IndexedFile::from_admitted_bytes` (`src/live_index/store.rs`) keeps two
  copies when a file has masks: `content` holds the masked bytes and every answer
  reads it; `secrets.unmasked` holds the real bytes for search, the trigram index,
  the content hash and writes. A masked byte becomes `*`; line breaks stay, so
  lengths, offsets and line numbers are true.
- Search matches against the real bytes, so a search for part of a value still
  finds its file and line. A row whose line holds a masked value carries a
  `[masked secret KEY: shape]` note for every value on that line, including
  lines inside a multi-line value (`line_span_note`).
- Every other read of a masked value names it ahead of the rows:
  `get_file_content`, `get_symbol`, byte slices, `inspect_match` and
  `get_symbol_context` start with one `── masked secret values ... ──` line
  listing `path:line KEY (shape)` for each value in the lines shown
  (`masked_values_header`); in code mode `file_content`, `get_symbol`,
  `find_references`, `find_dependents` and `search_text` rows carry the same
  text in a `masked_secrets` field, judged per row over the lines that row shows
  (its line, or its context window). The line is printed only when a masked
  value lies in the shown range, and only on a successful read. Past five values
  it ends `; N more (secret_findings lists them all)`.
- Every MCP tool answer also passes `mask_strict`, which masks provider tokens
  and private keys found in free text (for example a query echoed back).
- The team artifact (`export_artifact`) is built from masked bytes only and its
  trigrams are rebuilt from them. A masked file is stored with modification
  time 0, so a restore reads it again from disk before answering with it.

## Edits over masked values

`src/edit_safety/atomic_write.rs` reads the file on disk before every write and
computes its masks with dismissals ignored and both the relative and absolute
path rule (`compute_restore_masks`), a superset of every mask any lane served.
Every edit lane passes the project-relative path it was asked to edit, and the
mask root is the target path with that relative path removed, so a write
rerouted into a sibling worktree restores from that worktree's file. When no
root can be found, or the file cannot be read as a regular file (it is not
followed through a link), a new text holding a run of 4 or more `*` is refused
and nothing is written; a missing file has nothing to restore.
`src/knowledge/mask_restore.rs` then ties each masked run to its own position:
it compares the served image line by line with the new text (a longest common
subsequence over lines, after the common head and tail):

- a masked run on an unchanged line gets its real bytes back at that line's new
  position, so two equal-looking runs (the same key in two sections) each keep
  their own value;
- a changed line paired with its old line keeps a run that sits at the same
  place relative to the line's unchanged start or end, or that keeps the same
  order and length of `*` runs, so renaming the key, adding `export` or editing
  text after the value keeps the value;
- that pair is refused when another changed or removed line holds a different
  value of the same length, unless the text before the run proves the source: the
  same key, the same start of line, or only added words, none of which the other
  line shares. A bare `=`, `:` or `(` proves nothing, so renaming a key and
  changing such another line need two edits. An unchanged line blocks the pair
  only when the new line names it instead of the old line. Lines with the same
  key in two sections may both change in place when each keeps its words;
- however its line was found, a run is refused when another line moved across it
  or past the lines that head it, and a line with the same words holds a
  different value of the same length, as when
  two sections with the same key are swapped. These refusals name both lines;
- a line moved whole keeps its values when exactly one deleted line matches it;
- when two lines show the same masked text but hold different values and the
  new text keeps one and deletes the other with no kept line between them, the
  result cannot show which value stays, so the write is refused with both line
  numbers; changing other text on the line to keep first makes them differ;
- when none of these ties a run, it is still restored if the whole edit changed
  exactly one line with masked runs into exactly one new line with such runs at
  the same place, every run is whole, the text between the runs is the same, the
  new line keeps all words before the first run before it and all words after
  the last run after it, in order, the key or name directly before several runs
  is unchanged, and no other line with a
  value of the same length fits the new line as well;
- a run replaced by other text is written as given.

The write is refused, with the path, the line, the column and an exact
instruction, and nothing is written, when a `*` run in a changed line covers the
place of a masked value that was not restored (a cut run, of any length), has
the length of a masked value (a copied or moved-off run), or is 4 or more `*`
long while a masked value is unrestored. Other new `*` runs, such as a comment
banner, are ordinary text. The last case also catches a literal `*` default
that replaces a masked value, such as a fallback of eight `*`; its refusal says
to write a literal run as fewer than four `*` or with another character.

A multi-file batch checks every file for such a run before it writes any of
them, on the MCP and the embedded lane alike, so its refusal really did write
nothing. When a batch fails after some files were written, the rollback writes
back the real bytes read from disk before the first write, not the masked text
the model saw, and counts a file as restored only when the disk then holds
exactly those bytes. A rerouted batch on a worktree copy that differs from the
indexed copy only at masked values is not a divergence.

A guarded write (`if_match`) accepts the served masked image as the base it was
computed from, also when an operator dismissal since then shows that value in
clear (`masked_image_eq` accepts `*` at any byte of the superset masks); a base
that matches neither is still rejected as a concurrent change.

## Telling the model and the user

- Every masked value has a tier (`mask_tier`), most likely real first:
  `provider` (a provider token that passes its checksum or structure check, or a
  private key, in a source or config path), `likely` (a credential value in a
  source or config path that passed the randomness check, a URL password on a
  real host, or a value of a file secret by name whose key names a password,
  token, key, secret or similar), and `low` (a value in a test, fixture,
  example, docs or i18n path, and the other values of files secret by name, such
  as a port). Where two findings cover the same value, the rule that ranks it
  higher names it: a URL password inside a quoted value of a `.env` file ranks
  `likely` like the same URL in a YAML file. How the tiers and path classes are decided is
  in `secret-detector-code-false-positives.md`, "Confidence tiers and path
  classes".
- `secret_findings(path_prefix=None, limit=None, min_tier=None)` in code mode,
  and the `secret_findings` MCP tool,
  list path, line, tier, rule id, key name and shape for every masked value,
  most likely real first, never the value. `min_tier` keeps rows at least that
  likely to be real. `id` is the `secret_remediate` finding id, or `None` when
  externalizing would not replace exactly the masked value: in a file secret by
  name, and for a literal found later in the expression the detector matched
  (`fetch().unwrap_or("...")`), whose finding the detector placed on the code
  before it. `total` and `files` count every finding in scope after the
  tier filter; `omitted_rows` counts the rows the limit cut. `path_prefix` is
  read like any requested path (backslashes, a leading `./`, a trailing `/`);
  when no indexed file lies under it, `next_step` says so instead of reporting
  the scope clean. `next_step` advises per kind of row: values in code are moved
  out (`secret_remediate` previews it), while rows in files secret by name
  (`sensitive_path_rule`: `.env`, key and credential files, infrastructure
  state) are told to keep the file out of git (`git rm --cached`), since the
  file already is where such values live. Files a completed snapshot verify
  still withholds are left out of the listing and the headline, as every other
  read leaves them out, and `next_step` counts them. The MCP text marks a cut
  `unscanned_files` list `(first K)`, and an unreadable dismissal store is
  reported as unread now, with the listing reflecting the store as read when
  each file was indexed.
- `status`, `health`, `health_compact` and the session-start repo map start with
  a `WARNING:` line when the current publication holds `provider` or `likely`
  values: the count per kind and the first three as `path:line KEY (shape)`, so
  the reader can act without another call; the full list is named as the code
  mode call. A second `WARNING:` names files the detector failed on. Under
  either warning, `low` values get one plain `Also shown as '*'` count line that
  says why they rank low. When the publication holds only `low` values there is
  no headline at all: a test key or a docs example token does not add a line to
  every status call.
- MCP clients that show the model only `structuredContent` would lose that
  headline, so `status` and `health` also put it on the project evidence as
  `secrets_warning` (`record_rendered_evidence`), which `structuredContent`
  copies and the daemon receipt header carries to the proxy. The field is
  absent when there is no headline.

What the headline observes: the masks attached to the files of the publication
that answered the call. It is computed on every call, never cached. When no index
is loaded, or the files hold no masks, there is no headline; it never claims that
a repository is free of secrets.

## Known limits

- The local snapshot `.symforge/index.bin` stores the real bytes beside their
  masks, so a restore can search real values without re-reading every file.
  Before writing it, SymForge creates `.symforge/.gitignore` when it is missing,
  which ignores everything there except itself, the team artifact and the
  dismissal store. Every write into the state folder (`ensure_project_state_dir`,
  which the tee copies of edited files also use) creates it. An existing
  `.symforge/.gitignore` is kept as it is; when git would not ignore
  `.symforge/index.bin`, `.symforge/tee/` or `.symforge/quarantine/`, health and
  status add a `state_dir_gitignore:` line naming what to add to
  `.symforge/.gitignore`. Ignore rules do not apply to files git already
  tracks, so a tracked one of those paths gets its own line with the
  `git rm --cached -r` command that stops tracking it. When git cannot answer,
  the line says `unverifiable` instead of staying silent.
- Search runs over real bytes, so a series of regex searches could confirm a
  value one character at a time. The value never appears in an answer.
- Line pairing inside a changed block is by order. When one line is deleted and
  an unrelated one inserted in its place with a `*` run at the same place and
  length, the old value is written into the new line. Above 4 million line
  pairs in one changed block the comparison falls back to treating the block as
  replaced, so only paired and moved lines keep their values there.
- The listing is a `secret_findings` tool on the full MCP surface as well as a
  code mode call; the compact and code surfaces reach it through
  `code_execute`.
- The embedded edit lane records the replay post-image digest of the masked view
  of the file it wrote, and a replay compares the masked view of the file on
  disk with it, never the real bytes.

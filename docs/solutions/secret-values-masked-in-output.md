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
  placeholders, references and empty values. A private key masks its body and
  keeps the armour lines. When the detector cannot run on a file, the whole file
  is masked and the rule id is `secret.detector.indeterminate`.
- `IndexedFile::from_admitted_bytes` (`src/live_index/store.rs`) keeps two
  copies when a file has masks: `content` holds the masked bytes and every answer
  reads it; `secrets.unmasked` holds the real bytes for search, the trigram index,
  the content hash and writes. A masked byte becomes `*`; line breaks stay, so
  lengths, offsets and line numbers are true.
- Search matches against the real bytes, so a search for part of a value still
  finds its file and line. The row shows the masked line and, when the query
  only matched inside the value, a `[masked secret KEY: shape]` note
  (`line_span_note`).
- Every MCP tool answer also passes `mask_strict`, which masks provider tokens
  and private keys found in free text (for example a query echoed back).
- The team artifact (`export_artifact`) is built from masked bytes only and its
  trigrams are rebuilt from them.

## Edits over masked values

`src/edit_safety/atomic_write.rs` reads the file on disk before every write and
recomputes its masks. For each masked run it looks for the run together with the
16 bytes before it, as they were served, in the new text:

- found once where it was, or on a line moved whole with its key: the real value
  is written back in place of the `*` run;
- replaced by other text: the new text is written as given;
- found more often than in the file (a copied value), or a run of 4 or more `*`
  left over that the file did not already have (a cut or shifted run): the write
  is refused with the path, the line and an exact instruction, and nothing is
  written.

A guarded write (`if_match`) accepts the served masked image as the base it was
computed from; a base that matches neither the disk bytes nor their masked image
is still rejected as a concurrent change.

## Telling the model and the user

- `secret_findings(path_prefix=None, limit=None)` in code mode lists path, line,
  rule id, key name and shape for every masked value, never the value. `total`
  and `files` count every finding in scope; `omitted_rows` counts the rows the
  limit cut.
- `status`, `health`, `health_compact` and the session-start repo map start with
  a `WARNING:` line when the current index publication holds masked values, and a
  second one when the detector failed on some files.

What the headline observes: the masks attached to the files of the publication
that answered the call. It is computed on every call, never cached. When no index
is loaded, or the files hold no masks, there is no headline; it never claims that
a repository is free of secrets.

## Known limits

- The local snapshot `.symforge/index.bin` stores the real bytes beside their
  masks, so a restore can search real values without re-reading every file. It
  lives in `/.symforge/`, which `symforge init` adds to `.gitignore`; only the
  team artifact is meant to be committed, and it is masked. Upgrade path: store
  masked bytes and re-read flagged files from disk on restore.
- Search runs over real bytes, so a series of regex searches could confirm a
  value one character at a time. The value never appears in an answer.
- The left-over-run rule counts runs of 4 or more `*`. A new run of that length
  added to a file that holds masked values is refused; files without masked
  values are never checked.
- The embedded edit lane records the replay post-image digest of the masked text
  it wrote, so a replay compares that digest, not the real bytes.

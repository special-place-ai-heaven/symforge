# Secret detector: code that names credentials without holding them

Owner ruling, 2026-11-19: an ordinary source file that only names or handles
credentials must not be withheld. This was measured on three large TypeScript
service and spec files in a downstream repository. The `secret.context-assignment`
rule withheld all three, but most of its findings were code shape, not credentials.

The behaviour lives in `src/knowledge/mod.rs`. The pins are:

- `code_handling_rows`, through `code_handling_credentials_matrix_pins`;
- `long_code_line_of_placeholders_scans_in_bounded_time`;
- `long_line_of_angle_values_scans_in_bounded_time`;
- G10b, in both the D1 matrix and `src/protocol/tools.rs`.

The secret policy version moved to 8.

## Path classes

`classify_scan_path` runs once per scan and yields four flags:

- `code`: the path is a code language.
- `rust`: the path is Rust.
- `relaxed`: the path is code and not config-like.
- `test`: the path is a test path.

A path is **config-like** (`is_config_like_path`) when any of these holds:

- it sits under a `config`, `settings` or `conf` directory;
- its basename contains `settings` (this covers `local_settings.py`) or contains
  `.config.` (`webpack.config.js`);
- its basename starts with `ormconfig` or `config.` (`app/config.py`), or
  contains `-config.` or `_config.` (`wp-config.php`);
- it is `mix.exs`;
- it is a `*.gradle` or `*.gradle.kts` build script.

These are pinned by rows C5a to C5g, D4, D5 and RV18 to RV20.

A path is a **test path** (`is_test_path`) when its basename contains `.spec.` or
`.test.`, or when it sits under a `test`, `tests`, `__tests__` or `fixtures`
directory.

All new relaxations need `relaxed`. Config, data and env files, and config-like
code, keep the version 7 verdicts. Config-like code still gets the older version 7
code-expression exemption, because making it fully strict would flag
`System.get_env(...)` in every Phoenix `config/runtime.exs`.

## The shapes and why each is safe

### Fixture literals (`literal_reads_as_fixture`)

A quoted value counts as a fixture only when all of these hold:

- every byte is ASCII: a letter, a digit, or one of `- _ space . ! %`;
- it has at most 3 segments;
- every segment is either letters only or a group of at most 3 digits;
- a digit group appears only when at least two words do (RV38);
- every word that is neither a marker nor a credential name is one case and at
  most 12 letters (RV36, RV37).

It then needs ONE of these:

- **A true marker word:** synthetic, fixture, fake, dummy, mock, stub,
  placeholder, example or sample.
- **A credential name with one short companion (test paths only):** one of
  password, passwd, secret, token, key or credential, plus at most one letters-only
  word of up to 8 characters. The companion must be one case. Only `-`, `_` or a
  space may separate the two, and there are no digits and no leading or trailing
  punctuation. For example, `stored-password` passes on a spec file but not in
  `src/` (RV31 to RV34).

A fixture literal is judged like a placeholder, so the rest of the right-hand side
is still walked. The walk may only start from a resume point that
`proven_literal_end` actually proves: the closing delimiter of the literal the
capture sits in, found on the same line, with no quote-fenced payload before it.
The search for that closer skips backslash-escaped bytes, so `\"` does not end the
literal early (D1, D2; the same search serves `enclosing_literal_end`).
When the literal is ambiguous or has no closer, the value is not exempt. Step 2
never uses the version 7 fallback (RV29).

### Comparisons (`fenced_literal_is_benign`, `comparand_reads_as_word`)

Inside the right-hand-side walk, a quoted literal right after `==`, `===`, `!=` or
`!==` is not a payload when its content is a word. A word is a listed credential
name, or at most 12 letters that are all lowercase or one leading capital followed
by lowercase. A longer run, a mixed-case run, or a letters-and-digits comparand
still matches (C2l, C2t, RV30, CH1c).

### Next-line object entries (`line_opens_object_entry`)

After a trailing comma, the walk ends at a next line that opens `key:` or
`"key":`. Three cases are not treated as entries:

- `::`, which is a path (RV27);
- a key whose rest of line holds a bare `=` at depth 0, which is a typed declarator
  (RV21);
- comment and attribute lines, which keep the older carve-out.

That entry is its own key and is judged by the rule on its own. This retires the
G10b struct-literal regression.

### Interpolation inside a template literal (`right_hand_side_continuation`, `enclosing_literal_end`)

On a relaxed code path, a placeholder capture that sits inside a literal opened
earlier on the line resumes the walk past that literal's closing delimiter. Quote
state is read at the capture end, using the real Rust lifetime rule. The skipped
tail must not hold a quote-fenced payload of 8 or more bytes (RV16).

For a placeholder, an ambiguous state falls back to the version 7 walk (RV22,
RV39). The state counts as ambiguous when:

- more than one delimiter kind is open;
- the literal has no closer on the line;
- the line runs past `QUOTE_PARITY_LINE_BOUND` (4096 bytes) before the capture.

The fallback keeps apostrophes in prose and comments from becoming new findings
(RV13 to RV15). Off relaxed paths, the version 7 continuation applies unchanged
(RV11, RV12).

### Angle placeholders (`is_angle_placeholder`)

On a relaxed code path, an unquoted `<placeholder>` ends at the capture's end and
may be followed by closing punctuation. On other paths it still runs to the end of
the line.

The line end is searched within `ANGLE_PLACEHOLDER_LINE_BOUND` (4096 bytes). A
value with no line end inside that bound is not a placeholder.

## Performance bounds

Both line searches are bounded. On a debug build:

- A 1 MB single code line of placeholders took 140 s before the parity bound.
- A 1 MB line of angle values in an env file took 41 s before the angle bound; that
  quadratic behaviour predates this change.

Both now scan linearly.

## Accepted costs

- On a test path, a credential name plus one short one-case word is admitted, even
  if it was meant as a weak real password.
- A word-shaped comparand of `==` is admitted, even if it is a weak real password
  check.
- A marker word plus long one-case random letters still passes in code. Up to two
  one-case words of up to 12 letters are allowed beside a marker. Follow-up: L3.
- Any `test`, `tests`, `__tests__` or `fixtures` folder anywhere in the path counts
  as a test path, for example `infra/test/`. Follow-up: L5.
- `settings` anywhere in a basename makes UI files such as `SettingsPage.tsx`
  config-like, so they are judged strictly.
- `is_test_path` does not recognise `*_test.go`, `test_*.py` or `src/tests.rs`.
  Those files are judged more strictly, so nothing leaks.
- In `x: Map<A>= v`, the `>=` is still read as a comparison, so that line counts as
  an object entry.
- The quoted env-var name row S9 in `src/protocol/tools.rs` (`API_KEY_NAME`) stays
  flagged.
- A 16-character base32 TOTP seed in a spec file is still flagged, even when it is
  the widely published example vector.
- Long multi-word fixture strings over the 3-segment cap are still flagged.

## Placeholder forms (policy 13)

Owner ruling, 2026-12-01: "symforge should differentiate placeholders from real
secrets, else we are going to have way too many false positives." The trigger was a
source file of about 1,300 lines withheld whole because one constant held the
bracketed text a redaction tool writes in place of a suspected credential. A census
of six local repositories found 616 withheld files; 89% held only placeholder-like
findings.

The predicates live in `src/knowledge/placeholder_forms.rs`. They are called from
`is_placeholder`, `is_placeholder_only_expression`, `is_placeholder_capture` and
`uri_credentials_are_placeholder`, so `scan_secret_bytes` and `scan_secret_spans`
agree. The pins are the tests in `src/knowledge/placeholder_form_tests.rs`; every
admitted family there has a withheld control of the same shape.

The secret policy version moved to 13. Verdicts moved one way: files policy 12
withheld for the forms below are admitted under 13.

### Redaction markers (`is_redaction_marker`)

The whole value is one `[...]` pair or is wrapped in `*`. Inside there are only
letters, spaces and `_ - : , .`, with 1 to 12 words. Every word is one case
(lower, upper, or one capital then lower) and at most 16 letters. At least one word
is hidden, redacted, removed, masked, withheld, omitted, filtered, scrubbed, elided,
censored or sanitized. Examples: `[value hidden: looks like a token]`,
`[REDACTED_SECRET]`, `[Filtered]`, `***REDACTED***`.

Still withheld: any digit, a mixed-case word, no redaction word, no wrapper (a
four-word phrase stays a passphrase), and a marker followed by a quoted literal.

### Shell expansions

- `${NAME:?message}` or `${NAME?message}` cut at a space: the value is read on to
  its `}` within `ANGLE_PLACEHOLDER_LINE_BOUND`. After the `}` the line may hold
  only one closing quote, `;`, `,`, `)` and whitespace
  (`cut_expansion_is_placeholder`). The message is shown when the variable is
  unset and is never the value. A default (`:-`, `:=`, `:+`) cut at a space is not
  read on and stays withheld.
- A lone `${NAME:-literal}` without spaces stays admitted, as before. Row G9a in
  `src/protocol/tools.rs` pins that earlier ruling (H1); changing it is an owner
  decision.
- `$NAME` with an upper-case name of 2 or more characters, and `$(name)` with a
  one-case identifier, are references (`is_name_reference`). A lower-case `$name`,
  `$(echo ...)` and a mixed-case command name stay withheld.

### Vendor-prefixed fill-ins (`is_prefixed_fill_in`)

A `your` fill-in after a short vendor prefix, as API documentation writes it:
`sk_live_your_key_here`, `rr_your_api_key`. The prefix is 1 or 2 segments of 1 to
8 letters or digits; after `your` come 1 to 6 words of letters only, each one case
and at most 16 letters; segments are joined by `_` or `-`. Digits or a mixed-case
word after `your`, a longer prefix segment, or a third prefix segment stay withheld.

### URL passwords (`uri_password_is_reference`)

A password that is a `<word>` group (one-case letter words joined by `_` or `-`),
`${NAME}`, `$NAME` or `$(name)` carries no literal, so it is admitted on any host.
Word passwords such as `changeme` or `password` on a real host stay withheld (F7).

### Authorization headers

`secret.authorization-header` now uses the shared placeholder check, so
`Bearer YOUR_API_KEY` is admitted when nothing quoted follows it. `YourAccessToken`
stays withheld.

### Accepted costs (policy 13)

- `your_` followed by any letters and digits was already a placeholder for
  context-assignment; it now also covers Authorization headers.
- A real passphrase written in brackets that contains a redaction word is admitted.
- A real password that is `$` plus upper-case letters, digits and `_` is admitted.

### Not changed (policy 13)

Left withheld for an owner decision or for lack of census evidence: masks of one
repeated character, fill-in phrases such as `insert-key-here`, translated UI text
of 4 or more words, test-data words in config files, quoted env-var names (row S9),
bare env-var names as values, vendor documentation keys, PEM header text without a
key body, `{name}`, `%(name)s`, `%NAME%`, `#{NAME}#` and the brace-free
`${A}text` mixtures. Typed declarations (`API_SECRET: str = "..."`) and Go `:=`
still never match the key pattern; closing that gap adds findings and needs its own
census.

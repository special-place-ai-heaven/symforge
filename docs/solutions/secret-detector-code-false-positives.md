# Secret detector: code that names credentials without holding them

Owner ruling, 2026-11-19: an ordinary source file that only names or handles
credentials must not be withheld. This was measured on three large TypeScript
service and spec files in a downstream repository. The `secret.context-assignment`
rule withheld all three, but most of its findings were code shape, not credentials.

Since the masking change (see `secret-values-masked-in-output.md`), a flagged
value is shown as `*` in every answer and its file stays indexed. In this document
"withheld" and "admitted" are kept as the detector's verdicts: withheld now means
the value is masked and listed by `secret_findings()`.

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
(RV13 to RV15). Off relaxed paths, the version 7 continuation applies (RV11,
RV12), except for a capture followed directly by a quote that no quote of the
same kind opened: from policy 13, that case reads the line with
`literal_open_at` on every path class (see "Where the leftover-text walk
starts" below).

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
`is_placeholder`, `is_placeholder_capture`, `capture_is_placeholder` and
`uri_credentials_are_placeholder`, so `scan_secret_bytes` and `scan_secret_spans`
agree. `cut_expansion_is_placeholder` in turn calls `is_placeholder_only_expression`
on the expansion it reads on to; nothing in `is_placeholder_only_expression` calls
back into the new module. The pins are the tests in `src/knowledge/placeholder_form_tests.rs`; every
admitted family there has a withheld control of the same shape.

The secret policy version moved to 13. Verdicts moved both ways. Files policy 12
withheld for the forms below are admitted under 13; that direction was measured
by a census. The other direction was not: the shapes known to move from admitted
under 12 to withheld under 13 were found from the rows of
`comma_continuation_d1_matrix_pins` and the tests in
`src/knowledge/placeholder_form_tests.rs`, and are explained under "Where the
leftover-text walk starts". There may be others. Under masking each such flip
masks one value instead of hiding the whole file.

- a placeholder followed directly by a quoted literal of 8 or more payload bytes
  (the glued literal);
- an unquoted capture directly before such a literal (row X3);
- a quote after the capture of another kind than the one before it, followed
  by a quoted payload later in the expression (row X1);
- a capture that opens a template literal which does not close on the line;
- a placeholder that closes a literal opened on an earlier line, followed on the
  same line by another literal of the same quote kind (`$TOKEN", "other"`).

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
  one-case identifier, are references (`is_name_reference`) when the name reads as
  one: one of its `_`-separated parts is letters only and contains key, secret,
  token, pass, pwd, auth or credential, or it is `_`-joined segments of letters
  only. A credential word inside a run that also holds digits does not count, so
  `$K7Q2PWDZ9XW4M8` stays withheld. In JSON, TOML, plain YAML and Python, JS or
  Rust string literals `$` does not expand, so the literal is the value; a random
  name (`$` plus upper-case letters and digits, or one run of letters) stays
  withheld on every path class. A lower-case `$name`, `$(echo ...)` and a
  mixed-case command name stay withheld.

### Vendor-prefixed fill-ins (`is_prefixed_fill_in`)

A `your` fill-in after a short vendor prefix, as API documentation writes it:
`sk_live_your_key_here`, `rr_your_api_key`. The prefix is 1 or 2 segments of 1 to
8 letters or digits; after `your` come 1 to 6 words of letters only, each one case
and at most 16 letters; segments are joined by `_` or `-`. Digits or a mixed-case
word after `your`, a longer prefix segment, or a third prefix segment stay withheld.

### URL passwords (`uri_password_is_reference`)

A password that is a `<word>` group (one-case letter words joined by `_` or `-`),
`${NAME}`, `$NAME` or `$(name)` carries no literal, so it is admitted on any host,
provided the user half reads as a word (`uri_user_is_word_like`: no run of 16 or
more letters and digits that mixes both). A literal token in the user position
next to a variable password falls through to the check that both halves are
placeholders.
Word passwords such as `changeme` or `password` on a real host stay withheld (F7).

### Authorization headers

`secret.authorization-header` accepts only strict fill-ins (`is_fill_in`): `your`
followed by 1 to 6 one-case words of letters only, with an optional vendor prefix
of up to 2 short segments. So `Bearer YOUR_API_KEY` and `Bearer rr_your_api_key` are
admitted when nothing quoted follows them. The older `your_` plus any letters and
digits, and the fixed words (`changeme`, `placeholder`, `redacted`), are not
accepted for this rule: a placeholder word sent to a real host is a real, weak
credential (F7). `YourAccessToken` stays withheld.

### Where the leftover-text walk starts

`right_hand_side_continuation` steps over a quote at the end of the capture only
when it closes a literal. A quote of the same kind just before the capture is that
evidence. Otherwise, on every path class, `literal_open_at` reads the line from its
start, tracking the one literal that is open (a quote of another kind inside it is
content, not a delimiter). The line is read with the file's real language, so in
Rust a lifetime (`&'a str`) does not open a literal on config-like paths either.

With no literal open, the quote opens a glued literal (a name reference followed at
once by a quoted value, as in an env file) only when a quote of the same kind
closes a non-empty literal after it on the same line. Then the walk starts on it so
the fence test reads that literal. This moved row X3 in
`comma_continuation_d1_matrix_pins` from clean to withheld: it is exactly the
glued-literal leak. Otherwise the quote closes a literal opened on an earlier line
(a triple-quoted template ending in `TOKEN=${TOKEN}"""`, a backslash-continued
string, a multi-line shell or YAML double-quoted value), and the walk resumes one
byte past it, as policy 12 did (`placeholder_closing_an_earlier_line_literal_is_admitted`).
`literal_open_at` cannot see such a literal, because it reads only the current
line. The cost of that reading is the last shape in the list above: a closer
followed by a sibling literal of the same kind is read as a glued literal and
fence-tested, which can withhold. With a literal open, the walk
resumes past that literal's closing delimiter, and the span up to it is
fence-tested first.

When the open literal does not close on the line, or the line is longer than
`QUOTE_PARITY_LINE_BOUND` so the quote state is unknown, the rest of the line is
fence-tested and the walk resumes at the line end. An apostrophe in prose or a
comment (`Don't`) opens a literal that never closes; refusing there withheld
Markdown and shell comments that policy 12 admitted, which the fence test does not.

A mismatched pair (a `"` before the capture, a `'` after it) is not a closed
literal either, because the rule's quoted-value group accepts mixed quotes. It
takes the `literal_open_at` path too. That moved row X1 in
`comma_continuation_d1_matrix_pins` from clean to withheld: the D1 matrix
(`specs/023-raw-read-admission-gate/MATRIX-D1.md`) records X1 as a leak that even
the D4 mate check did not close, because the old step read the apostrophe as the
closing quote and misaligned the walk past the quoted sibling.

A capture that itself opens a literal which does not close on the line
(a JS or TS template literal holding a marker, with the value on later lines) is
not exempt either (`marker_opening_an_unclosed_template_literal_stays_withheld`).
Because `literal_open_at` reads only the current line, it avoids the never-quoted
fixture cost that the deferred D4 mate check carried
(`specs/023-raw-read-admission-gate/MATRIX-D1.md`).

### Accepted costs (policy 13)

- `your_` followed by any letters and digits was already a placeholder for
  context-assignment and stays one there.
- A real passphrase written in brackets that contains a redaction word is admitted.
- A real password that is `$` plus a name holding a credential word, or `_`-joined
  letter segments, is admitted.
- A quoted fallback after a placeholder (`"$API_SECRET" if x else "<value>"`) is
  fence-tested only when the fallback has no whitespace, `#` or quote inside;
  this was already true for `${X}` and `[redacted]` and is not changed here.

### Not changed (policy 13)

Left withheld for an owner decision or for lack of census evidence (two of these
moved with the masking tiers below: masks of one repeated character and quoted
env-var names are no longer masked): masks of one repeated character, fill-in
phrases such as `insert-key-here`, translated UI text
of 4 or more words, test-data words in config files, quoted env-var names (row S9),
bare env-var names as values, vendor documentation keys, PEM header text without a
key body, `{name}`, `%(name)s`, `%NAME%`, `#{NAME}#` and the brace-free
`${A}text` mixtures. Typed declarations (`API_SECRET: str = "..."`) and Go `:=`
still never match the key pattern; closing that gap adds findings and needs its own
census.

## Confidence tiers and path classes (masking, step 2)

Owner rulings, 2026-12-01: "a secret placeholders are not secrets" and
"symforge rules flag fixtures, docs and placeholders as secrets". The
context-assignment, authorization-header and URL verdicts above are unchanged:
every matrix and the true-positive corpus still pin them. What changed is which
of those findings become masked values, how every finding is ranked, and the
provider-token rule itself, which now checks checksums and covers more formats
(below), so `scan_secret_bytes` no longer reports a GitHub-shaped token whose
checksum fails. The secret policy version stays 13. The code is in
`src/knowledge/mask_gate.rs` (`classify_finding_path`, `kept_values`,
`value_looks_random`), `src/knowledge/mask_report.rs` (`mask_tier`) and
`src/knowledge/provider_tokens.rs`.

### Path classes

`classify_finding_path` puts every path in one class, checked in this order:

- **Fixture**: a `fixture`, `fixtures`, `testdata`, `__fixtures__` or
  `__mocks__` folder.
- **Test**: `is_test_path` (above), a `spec`, `bench`, `benches`, `benchmark`
  or `benchmarks` folder, or a file name that starts with `test_` or whose stem
  ends with `_test`, `_tests` or `_spec`.
- **Example**: an `example`, `examples`, `sample`, `samples`, `demo` or `demos`
  folder, `.example` or `.sample` in the file name, or a safe template name
  (`.env.example`, `config.template`).
- **I18n**: an `i18n`, `l10n`, `locale`, `locales` or `translations` folder,
  a `.json`, `.yaml`, `.yml`, `.po`, `.properties` or `.strings` file under a
  `lang` or `langs` folder, or a `.po` or `.pot` file. Other files under `lang`
  stay source, because `src/lang/` in a code repository usually holds language
  modules, not translations.
- **Docs**: a `doc`, `docs` or `documentation` folder, or a `.md`, `.markdown`,
  `.rst` or `.adoc` file that is not config-like.
- **Config**: a config-like path (above) or a `.toml`, `.yaml`, `.yml`, `.json`,
  `.ini`, `.cfg`, `.conf`, `.env`, `.properties` or `.xml` file.
- **Source**: everything else.

Source and Config hold real values. The other five hold test values, examples
and documentation.

### What is masked

- **Provider tokens and private keys** are masked on every path.
- **Generic findings** (`secret.context-assignment`,
  `secret.authorization-header`, `secret.uri-credentials`) are dropped on Test,
  Fixture, Example, Docs and I18n paths: not masked and not listed.
- On Source and Config paths a generic value is masked only when it **looks
  random** (`value_looks_random`): at least 8 characters, and one of these holds:
  all four character kinds (upper, lower, digit, other); or at least 12
  characters and three kinds; or at least 20 characters and Shannon entropy of
  at least 3.5 bits per character. A value whose words (split at separators and
  at camelCase humps) are all letters must take the entropy route, so
  `Company-Name-Here` or `auth.passwordRequired` is not random while a long
  passphrase can be. Interpolations (`${x}`, `{{ x }}`, `#{x}`) are removed
  before the check, so only the literal text around them is judged. It is never
  random when it is a placeholder
  (`is_placeholder` and the forms above), a template or reference (`${X}`,
  `{{ x }}`, `%(x)s`, `$X`), an `<angle fill-in>` without digits, one character
  repeated or two alternating (8 or more), contains a run of 6 or more
  ascending or descending characters (`abcdef`, `123456`), equals its key name,
  is code (`name(`, `>(`, `name<` or `::`) while not itself a quoted literal
  (a value directly between a matching pair of `"` or `'`, where the opening
  quote is not the closer of an earlier string on the line), names itself (only words and numbers, one of
  them token, secret, password, pass, pwd, key, credential or auth, as in
  `refresh-token-value`), or starts with an environment or config lookup
  (`os.environ`, `process.env`, `getenv(`, `settings.` and similar).
- When the detector's own capture is not random but the finding stands, the
  rest of the same expression is searched for a random quoted literal
  (`trailing_values`): up to 512 bytes, across line breaks only inside open
  brackets or after a continuation operator, and never past `;`, a closed outer
  bracket or the next `=` or `:` assignment. Each literal is read whole, from its
  opening quote to the matching unescaped closing quote on the same line, so a
  `=`, `;`, `,`, bracket or `::` inside the literal is part of the value and
  never a stop, and the literal is judged as a quoted literal (code punctuation
  in it does not make it code). This finds the literal in
  `fetch().unwrap_or("...")`, in `os.getenv("PW", "...")` whatever the fallback
  holds, and in a call whose argument sits on the next line.
- A shell default `${NAME:-value}` is judged, and masked, by its default.
- **URL passwords** are masked only when the password is a literal (not a
  placeholder, template, reference or the words pass, password, passwd, pw,
  pwd or secret) and the host is not loopback, `localhost`, `0.0.0.0`, `[::1]`,
  `example.com`, `example.org`, `example.net` or a subdomain of them, or a
  `.local`, `.localhost`, `.example`, `.test` or `.invalid` name. Kubernetes
  in-cluster names (`.cluster.local`) are real hosts.
- **Files secret by name** still mask every value. A value now stays visible
  when it is a placeholder, a template, an `<angle fill-in>`, one character
  repeated or two alternating, or equal to its key.

### Provider token checks

`src/knowledge/provider_tokens.rs` adds the formats and the check each one
must pass. A match that fails its check is not a provider token anywhere: not
masked, not listed, and not masked by the response backstop either.

- GitHub `ghp_`, `gho_`, `ghu_`, `ghs_`, `ghr_`: the last 6 characters must be
  the CRC32 of the rest, written in base62 (`0-9A-Za-z`, zero-padded). Every
  token GitHub has issued since 2021 carries it; a made-up example does not.
- npm `npm_`: the same check.
- GitHub `github_pat_` (22, `_`, 59 characters), Slack `xox[abprs]-`, Stripe
  `sk_live_` and `rk_live_`, Google `AIza` plus 35: structure from the pattern,
  and the body must not be a repeated or sequential run.
- AWS `AKIA`/`ASIA` key ids: only after `=` or `:`, and never one containing
  `EXAMPLE`.
- Private key envelopes add `ENCRYPTED PRIVATE KEY` and
  `PGP PRIVATE KEY BLOCK`.

The fine-grained `github_pat_` format has no published checksum rule, so it is
checked by structure only.

### Tiers

- `provider`: a provider token on any path, or a private key on a Source or
  Config path. A provider token passes a checksum or structure check that a
  made-up example fails, so one pasted into a README or a test still heads the
  status.
- `likely`: a generic finding on a Source or Config path, or a value of a file
  secret by name whose key names a credential. The key is split at `_`, `-`,
  `.` and camelCase humps, and one whole part must be a credential word (pass,
  password, passwd, passphrase, pwd, secret, secrets, token, tokens, key, keys,
  apikey, credential, credentials, private, salt, signature). `NEXTAUTH_URL`,
  `KEYCLOAK_REALM`, `AUTHOR` and `MONKEY_PATCH` name none. A value that is a
  number, a switch word (`yes`, `no`, `on`, `off`, `enabled`, `disabled`) or a
  URL with no `user@` part and no query string stays `low` whatever its key, so
  `TOKEN_TTL_SECONDS=3600` and `PASSWORD_MIN_LENGTH=12` add no headline.
- `low`: private keys and values of files secret by name on a test, fixture,
  example, docs or i18n path, and the other values of files secret by name.

The `WARNING:` headline counts `provider` and `likely` only. A repository whose
masked values are all `low` gets no headline.

When a name rule and a content rule cover the same value, the content rule
names it (rule id, tier) and the shape describes the whole merged run of `*`, the name-shaped key of the file secret by name
stays its key, and the finding id stays `None`, so a `.env` URL password on a
real host ranks `likely`. The listing offers a finding id only when the masked
value is the detector's own capture: a literal found later in the expression
has `None`, because `secret_remediate` replaces the capture.

A key walk stops at `=`, so on an unquoted `KEY=scheme://user:pw@host` line the
key stays visible and is the row's key name; the URL's user part is masked with
the password.

### Pins that moved

- `oracle_opaque()` in `src/protocol/tools.rs` is now a random-looking value:
  the oracles pin code shapes, and a word phrase is no longer a credential.
- Oracle row S9 (quoted env-var name) moved from masked to not masked; G4
  (Markdown under `docs/`) was removed, because docs paths drop generic
  findings; S11 and S11b stay detector-positive but mask nothing, because the
  expression holds no value.
- The true-positive corpus now also checks that the value is gone from the
  masked output on Source and Config paths; its GitHub token carries a valid
  checksum.
- `this_repo_has_no_likely_real_findings` walks this repository and expects no
  `provider` or `likely` finding.
- `generic_findings_ignored_in_test_fixture_example_docs_i18n_paths` now expects
  a checksum-valid token on a docs, fixture, example or bench path to rank
  `provider` and head the status; private keys there stay `low`.

### Accepted costs (step 2)

- A real password shorter than 12 characters with only three character kinds
  (`Welcome2024`), or one written as words joined by separators
  (`summer-2024-pass`), is not masked on a source path.
- A value made only of letter words is masked only when it is 20 or more
  characters with entropy of at least 3.5 bits, so a short passphrase or a
  letters-only password (`CorrectHorseBattery`) is not masked.
- Any generic finding in a test, fixture, example, docs or i18n path is not
  masked or listed, even when it is real. Private keys there are masked and
  listed as `low`; provider tokens there are masked and listed as `provider`.
- In a file secret by name, an all-digit password or one under a key whose only
  credential hint is `AUTH` (`BASIC_AUTH`) ranks `low`. It is still masked and
  listed; only the headline leaves it out.
- A fallback literal the detector itself does not flag (for example one holding
  a space or `#`) is not masked; masking follows the detector and never adds
  findings of its own.
- A value after a different key on the same line or in the next statement is
  not found by the trailing search; it needs its own finding.
- A `.txt` file is judged as a source path, not as docs, so a credential value
  in `notes.txt` is still masked and listed as `likely`; `.txt` files that are
  only prose pay for that with the rare masked value.

## Writes, the team artifact and the local snapshot (masking, step 3)

What a write, an export and a snapshot do with a masked value. The rules that
decide what is masked are unchanged from step 2; the secret policy version
stays 13 and the snapshot format stays 14.

### Writes

Every write path puts the real value back where the edit kept a masked run and
refuses one that cuts, copies or moves it (`src/knowledge/mask_restore.rs`,
described in `secret-values-masked-in-output.md`). Step 3 closes the embedded
lanes, which used to report a successful edit of a file with a masked value as
`WriteUncertain`:

- The embedded single-symbol edits (`apply_replace`, `apply_insert`,
  `apply_delete`, `apply_edit_within`) and the embedded batches check the new
  text before they start: a cut, copied or moved run returns
  `EditErrorKind::MaskedValueRefused { message }` with the same text MCP prints
  (path, line, column, key name and what to change), and nothing is written or
  marked uncertain. The host maps it to `InvalidRequest` with the message and
  `edit_kind` `MaskedValueRefused`.
- The replay record of an embedded edit keeps the digest of the masked view of
  the file after the write, not of its real bytes, and a replay compares the
  masked view of the file on disk with it. A replay of an edit on a file with a
  masked value therefore replays instead of reporting a conflict, and the
  record never holds a digest of a secret.
- `ReplayOutcome` refuses a post-image only when the masker would hide
  something in it (`post_image_holds_a_value`). The old check ran the detector
  without the step 2 rules, so it read a run of `*` as a credential value and
  refused every edit of a masked file after the bytes were already on disk.
- The disk-write leaf (`atomic_write_file` and both batch writers) keeps its own
  check, so a staged image that still holds a run of `*` where a masked value
  was never reaches disk on any lane
  (`disk_write_leaf_refuses_unspliced_marker_run`).

What the refusal observes: the file on disk at the moment of the check and the
masks computed from it. When the file changes between the check and the write,
the write's own check runs again; on the embedded lanes that late refusal still
reports `WriteUncertain` or `WriteConflict`, and nothing is written.

### The team artifact

`index.bin.zst` holds masked bytes, a trigram index rebuilt from them, and the
content hash of the masked bytes, so no window of a value and no trigram of one
is in the file (`team_artifact_holds_no_value_in_content_symbols_or_trigrams`).
A file that was masked is stored with modification time 0. A restore therefore
sees it as changed and reads it again from disk before the index answers with
it, so search, the masked-value listing and the headline cover it, and an edit
is never built on the artifact's copy. Before this change only the 10 % spot
check could catch such a file, so on a larger repository a restore on the
machine that exported the artifact kept serving the artifact's masked copy as
if it were the file (`artifact_restored_masked_file_is_reread_before_any_edit`).

### The local snapshot

`.symforge/index.bin` keeps the real bytes and their masks, as the working tree
itself does. Before it is written, SymForge creates `.symforge/.gitignore` when
the file is missing. It ignores everything in the folder except itself, the team
artifact (`index.bin.zst`, `artifact.json`) and the dismissal store
(`secret-dismissals.json`), so the snapshot, its temporary files and the
quarantine folder cannot be committed by accident even in a repository whose
root `.gitignore` does not ignore `.symforge/`. An existing
`.symforge/.gitignore` is left as it is. When the file cannot be created the
snapshot is not written and the error says why; the index is rebuilt from the
source on the next start, so nothing is lost
(`local_snapshot_keeps_real_content_and_masks_and_is_git_ignored`).

### Accepted costs (step 3)

- A masked file restored from the team artifact is read again from disk on
  every restore from that artifact, even when it has not changed.
- A file whose modification time reads as 0 on disk cannot be told apart from
  that marker; such a file keeps the artifact's masked copy until it changes.
  Writes are still safe, because they read the file on disk.
- An existing `.symforge/.gitignore` that does not ignore `index.bin` is not
  corrected; SymForge only creates the file when it is missing.

## The secret listing, the headline and warnings on results (masking, step 4)

Owner direction, 2026-12-01: hardcoded secrets must stand out to anyone
reviewing a repository, and every message must say what was found and what to
do next. Step 4 changes no detector rule and no tier; the secret policy version
stays 13 and the snapshot format stays 14.

### One listing on every surface

- The MCP surface now has a read-only `secret_findings` tool beside the code
  mode call `secret_findings()` and `symforge q secret_findings`. All three
  read the same report (`secret_findings_report` in
  `src/codemode/backend.rs`), built from the masks already attached to the
  indexed files, so a listing costs no rescan.
- Each row gives path, line, tier, path class (`source`, `config`, `test`,
  `fixture`, `example`, `docs`, `i18n`), rule id, key name and shape. A value
  with nothing name-shaped before it (a private key body, a value whose key
  side is itself masked) shows the key `(unnamed)`. The `secret_remediate`
  finding id is given where externalizing would replace exactly the masked
  value. The value itself is never part of a row.
- Rows are sorted most likely real first (tier, then path, then position).
  `min_tier` keeps rows at least that likely; `below_min_tier` counts the rows
  it left out, so a filtered listing never looks complete when it is not.
- A file the detector could not scan (rule `secret.detector.indeterminate`,
  masked whole) is not a row and is not counted in `total` or any tier. It is
  counted in `unscanned_count` and named in `unscanned_files` (up to `limit`
  paths); the MCP text names them on their own line. The headline counts the
  same files the same way ("the secret detector failed on N files").
- The report ends with `dismissed`, the number of records in
  `.symforge/secret-dismissals.json` for the whole repo, and `next_step`. The
  MCP text words it "Dismissal records on file (whole repo): N; findings they
  match are not listed." When the dismissal store cannot be read, `dismissed`
  is `None` and the MCP text says so; it never reports 0 in that case.
- `next_step` is chosen from what the report observed, in this order: rows
  listed, move each value to an environment variable or secret store, or
  preview that change with `secret_remediate` and a row's id; no rows but
  values left out by `min_tier`, call `secret_findings()` without `min_tier`
  to list them; no rows and no filtered values but unscanned files, those
  files were not checked; nothing at all, no masked values are in the indexed
  files in scope. The last one does not claim the repository holds no
  secrets, and a filtered or partly unscanned scope never gets it.
- The MCP text form puts one row per line, for example
  `provider src/app.py:1 tk - 40-char mixed alnum+symbol (secret.provider-token) [source path] id=wf_...`.
- The full surface now advertises 41 tools. Its tool list measured 64,037
  bytes with the new tool, so the byte budget pin in
  `src/protocol/surface_probe.rs` moved from 63,500 to 64,100 bytes.

### The headline names the tool

The `WARNING:` headline on `status`, `health`, `health_compact` and the
session-start repo map is unchanged in what it counts (`provider` and `likely`
only; nothing for a repository whose masked values are all `low`). Its last
sentence now names the MCP tool first: "Full list: the secret_findings tool,
secret_findings() through code_execute, or `symforge code run -c
"secret_findings()"` in a shell."

### Search results lead with the values they show

`search_text` on the MCP surface now starts with the same masked-values line
that `get_file_content`, `get_symbol` and `get_symbol_context` already carry:
each masked value on a line the result shows (hit or context line), as
`path:line KEY (shape)`, up to five, then a count of the rest. The rows keep
their line numbers and their per-line `[masked secret ...]` notes. Code mode
search rows keep the per-line note in the preview.

What the line observes: the masks of the indexed file at the lines the result
renders. A file the index cannot return at render time adds nothing to the
line; the rows themselves are still masked, because they come from the masked
content. With `group_by="symbol"` the lines are the enclosing symbol bodies
the result prints (`include_body=true`), not the hit lines, because that mode
prints no hit line. A value that spans several shown lines (a private key
body) is named once, at its first shown line.

`find_references` (full form, not `compact`) leads with the same line over
the lines it prints: the context lines of the hits within `limit` and
`max_per_file`, the caller declaration headers, and the target definition
headers. `find_dependents` (text form) does the same over the dependent lines
it prints. The compact forms print no source text and carry no line.

### Wording that no longer points at withholding

- The code mode `withheld_files_meaning` now says those files were not
  searched because the index holds no text for them (too large, not text, or
  not yet re-read since a restore), and that secret values never cause it.
- The code mode idioms replace "Direct read refusals" with a "Hardcoded
  secrets" line that names `secret_findings()`.
- The `secret_remediate` `finding_ids` description points at the `id` of
  `secret_findings` rows instead of the old `_meta["symforge/withheld"]` key.

### Not changed in step 4

- `_meta["symforge/withheld"]` keeps its name and contract version. It is
  still attached only when a read meets a file the detector could not scan (too
  large or not text); a masked read carries its
  warning in the text, not in `_meta`. A machine-readable per-value
  `symforge/masked` entry is not built.
- The code mode `withheld_files` count stays: it counts files a search could
  not scan, which is still true and still useful.

### Accepted costs (step 4)

- Every session on the full surface pays for one more tool in its tool list.
- The `dismissed` count is the number of records in the store for the whole
  repo, not the number of findings each record still hides in the requested
  `path_prefix`; a record for a line that has since changed is still counted
  although its value is masked and listed again. The MCP wording says "whole
  repo" and does not claim the records hide findings in scope.
- `mermaid`/`dot` output of `find_dependents` (file names only) and the diff
  outputs (`what_changed`, `diff_symbols`) carry no masked-values line.
  `diff_symbols` reads both sides through the admission gate and prints symbol
  names and signatures; whether a signature it prints can hold a masked value
  was not checked.

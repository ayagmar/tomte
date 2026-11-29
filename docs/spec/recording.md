# S1 Recording: Data Minimization, Replay Capsules and Storage Pressure

Implements [ADR-0001](../adr/0001-authority-and-recovery.md) §5 for S1-06.
Rules: `crates/tomte-core/src/record.rs` (pure). Storage:
`crates/tomted/src/store/recording.rs`, `crates/tomted/src/capsule.rs`,
`crates/tomted/src/recorder.rs`. Tests: `crates/tomte-core/tests/record.rs`,
`crates/tomted/tests/recording.rs`.

## Recording classes

| Class | What | Stored | Limit |
|---|---|---|---|
| 1 Structured | Intent journal, divergences, gap markers, replay capsules | Always | Every string is structured text (below) |
| 2 Excerpt | Diagnostic text from a Launch | After redaction | 64 KiB per Launch, 10 MiB per project, 14 days |
| 3 Raw | Prompts and PTY output | Only with `RawRecording::Enabled` (default `Disabled`) | 10 MiB per Launch |

**Structured text** (`check_structured_text`): at most 1024 bytes, no
control characters other than newline and tab (so no terminal escapes), no
diff header or hunk line, and nothing `redact` would change.

Types keep raw content out of class 1. Every identifier (`OpId`,
`LaunchId`, `AttemptId`, `RefName`, `BranchName`, `Remote`, `Repo`) is
checked when built (`check_identifier`): 1 to 255 bytes, no whitespace or
control characters, and structured text, so a remote URL carrying a token
or a multi-line branch name cannot be constructed. The one free-text
journal field, the owner's `Rationale`, must be structured text. Events and
capsules have no field for a prompt, diff or excerpt text. As a runtime
guard at the SQLite boundary, the store checks every journal column before
it is written (op id, serial key, `supersedes`, encoded target, encoded
event, derived state) and every divergence column. Capsules are checked
the same way when sealed and when read.

## Redaction

`record::redact` runs on every excerpt before it reaches the store and
replaces each match with `[REDACTED:<kind>]`:

- PEM private key blocks (to the `END` line, or to the end of the text);
- known token formats: GitHub (`ghp_`, `gho_`, `ghu_`, `ghs_`, `ghr_`,
  `github_pat_`), GitLab `glpat-`, Slack `xox?-`, Stripe `sk_live_`,
  `sk_test_`, `rk_live_`, `sk-` keys (OpenAI, Anthropic), AWS `AKIA`/`ASIA`
  key ids, Google `AIza`, npm, PyPI, Hugging Face, and JWTs;
- `Authorization:` values (after an optional scheme word) and `Bearer`
  tokens;
- values after a key that names a secret, in `key=value`, `key: value`,
  `key = value` and JSON `"key": "value"` forms (`password`, `secret`,
  `token`, `api_key`, `credential`, `auth`; not `max_tokens` or `author`);
- URL credentials (`https://user:pass@host`);
- the whole query of a URL that carries a signature or token parameter
  (S3, GCS and Azure SAS presigned URLs, `access_token=`, `sig=`).

A secret value in quotes is redacted to its closing quote (or the end of
the line), so `TOKEN="two words"` and `{"Authorization": "Bearer a b"}`
lose every word. Redacting twice changes nothing (a proptest checks this).
The rules match known shapes; an unlabelled high-entropy string is not
redacted.

`redact` sees one chunk. Streams go through `ExcerptSanitizer`, which keeps
the redaction state between chunks and holds back an unfinished line, so a
token, a `key: value` pair or a quoted value split across chunks is
redacted as if it had arrived whole, and every line of a private key block
that spans chunks is dropped. It never holds more than 8 KiB
(`SANITIZER_PENDING_MAX`): a longer unfinished line is redacted up to its
last separator with the state carried on (never cut inside a key block),
a single word longer than the bound becomes `[REDACTED:oversized]`, and the
body of an unterminated key block is dropped as it arrives. A proptest
checks that the output does not depend on how the stream is chunked,
including lines past the bound. The store takes excerpts only as `Redacted`, which only
`redact` and `ExcerptSanitizer` produce.

## Caps and gap markers

Each recording call is one `BEGIN IMMEDIATE` transaction: it reads what the
Launch and project store, plans the chunk (`plan_excerpt`, `plan_raw`), and
writes the kept prefix and the gap marker together. An excerpt is redacted
before it is capped, so truncation never cuts a secret in a way that hides
it from redaction, and the kept prefix ends on a character boundary. The
cap counts stored bytes: a Launch stores exactly 65 536 bytes of excerpts
when it is offered more. SQL triggers (`excerpts_cap`, `raw_records_cap`)
refuse an over-cap insert that skips the planner.

`recording_gaps` holds one row per Launch, class, reason and position.
Drops with the same reason and nothing stored in between share a row;
any other drop starts a row at its own position.

| Column | Meaning |
|---|---|
| `class` | `excerpt` or `raw` |
| `reason` | `launch_cap`, `project_cap`, `raw_disabled`, `disk_pressure`, `expired` or `backpressure` (schema version 5: PTY output the recorder's bounded queue could not take, or still queued at the Launch's drain deadline) |
| `after_seq` | The last record stored before the gap began (0 for none); a record with this seq that was truncated lost its tail |
| `through_seq` | `expired` only: excerpts `1..=through_seq` were pruned |
| `dropped_bytes`, `dropped_chunks` | Totals, added to on every drop |
| `first_at`, `last_at` | First and latest drop, ms since the epoch |

With raw recording disabled, every raw chunk adds to the `raw_disabled` gap,
so a replay can tell that output existed and was not recorded. The raw
policy is fixed when the store opens, and the store's write paths are
crate-private, so only the engine reaches them.

## Retention

Excerpts are kept 14 days (`EXCERPT_RETENTION_MS`). Every excerpt write,
and every engine open, first prunes, per Launch, the excerpt prefix up to
its last record older than the cutoff (so what is left stays contiguous;
after a clock step back, a few newer records in that prefix go too). The
pruned range is one `expired` marker per Launch. Pruning frees the 10 MiB
project budget; sequence numbers continue after the pruned ones.

## Replay capsule

A capsule is canonical JSON (`schema_version` 1), sealed into
`replay_capsules`:

```json
{"schema_version":1,
 "subject":{"kind":"intent","op_id":"op-…"},
 "intents":[{"op_id":"op-…","target":{…},"supersedes":null,
             "state":"ObservedApplied",
             "events":[{"seq":1,"recorded_at":…,"event":{…}}]}],
 "divergences":[],"excerpts":[],"gaps":[]}
```

- An **intent** subject holds the intent and every intent it retries
  (`supersedes`, oldest first), their journaled targets and events exactly
  as the codec stores them, and their divergence records.
- A **Launch** subject holds `excerpts` as references
  (`{"seq","bytes","redactions"}`, never the text) and `gaps` (`class`,
  `reason`, `after_seq`, `dropped_bytes`, `dropped_chunks`).

Encoding is deterministic: struct fields in declaration order, objects
inside targets and events with sorted keys, no whitespace. Sealing the same
facts again returns the same row (`UNIQUE (subject, body)`).

Reading a capsule (`Capsule::from_json`) refuses an unknown
`schema_version`, unknown fields, a document that is not in canonical
encoding, and anything `Capsule::validate` refuses:

- a string that is not structured text;
- a subject that does not match the content;
- intents that fail `check_journal_admission` in order, break the
  `supersedes` chain, or do not replay through `Intent::apply` to their
  recorded state;
- a divergence of an intent outside the capsule or not a ref intent, with
  another ref or expected values, or with an observed value at which that
  intent's replay never parked (or more divergences than parks);
- excerpt references out of order or inside the pruned prefix, unknown or
  misshapen gap markers, and excerpt gaps positioned after the last
  referenced excerpt.

The store also checks a capsule against what it holds, when sealing and
loading: each intent is journaled with the same target and `supersedes`
link, its stored events and divergences start with the capsule's, each
excerpt reference is stored at its size or was pruned, and each gap marker
is stored as recorded or has only grown since (more chunks, at least one
more byte per drop, a later `through_seq`).

`tomte capsule <task|#alias|op>` seals and prints the capsule of a task's
latest intent. Capsules, excerpts, raw records and gaps live in the state
database, so `tomte backup` and `tomte restore` carry them. `tomte restore`
loads every capsule in the staged database before installing it; an
invalid one fails the restore with nothing installed or fetched.

## Storage pressure

Before a task mutation, a capsule seal, a reindex or a recording, the engine measures
the WAL file and the free space on the state volume (`statvfs`, blocks
available to unprivileged users), classifies them with `record::assess`,
and asks the one admission table, `record::admit_write`:

| Pressure | Mutation | Capsule seal | Reindex | Recording | Recovery |
|---|---|---|---|---|---|
| Normal, WAL over target | write | write | write | write | write |
| Free space below 512 MiB | refuse (`DiskPressure`, nothing written) | refuse | refuse | gap marker only | write |

Recovery is the exception: reconciling an unresolved intent writes a few
rows and settles intents that would otherwise block their refs. Retention
pruning also runs on open whatever the pressure, since it frees space. A
disabled raw recording writes its `raw_disabled` gap marker in every case.

Over the WAL target (64 MiB, `wal_target_bytes`) a `PASSIVE` checkpoint runs
first; `journal_size_limit` is the same target, so the next write truncates
the WAL back to it. The checkpoint result reports frames in the WAL and
frames copied. A reader on an older snapshot leaves it incomplete; the WAL
then stays above the target until a later checkpoint completes, and the
free-space floor still applies.

## Schema

Migration 3 adds `excerpts`, `raw_records`, `recording_gaps`,
`replay_capsules` and the two cap triggers. A schema 2 database (S1-08)
migrates in place. An S1-08 build refuses a schema 3 database
(`NewerSchema`) rather than misreading it.

## Not in S1-06

- S1-10 wires the producer: a `try` Launch's PTY output is stripped of
  terminal escapes, streamed through `ExcerptSanitizer` into excerpts, and
  offered to `record_raw` (a `raw_disabled` gap marker unless raw recording
  is on). Intent capsules carry no Launch link until intents record their
  Launch ([runtime.md](runtime.md)).
- Retention runs on writes and opens; without a long-running daemon, an
  idle state home keeps expired excerpts until its next open.
- Identifiers may not contain whitespace, so a remote given as a local path
  with spaces is refused.
- The disk-pressure incident is the refusal and the gap marker; there is no
  durable incident record, and the stop path under a full disk is S1-08.
- Raw recording is opt-in with `tomte init --raw-recording`
  (`[recording] raw` in `tomte.toml`).

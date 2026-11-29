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
| 2 Excerpt | Diagnostic text from a Launch | After redaction | 64 KiB per Launch, 10 MiB per project |
| 3 Raw | Prompts and PTY output | Only with `RawRecording::Enabled` (default `Disabled`) | 10 MiB per Launch |

**Structured text** (`check_structured_text`): at most 1024 bytes, no
control characters other than newline and tab (so no terminal escapes), no
diff header or hunk line, and nothing `redact` would change. Types keep raw
content out of class 1: events and capsules have no field for a prompt,
diff or excerpt text, and the one free-text journal field, the owner's
`Rationale`, refuses non-structured text at construction. As a runtime
guard, the store checks every string of every encoded intent target and
event before it is journaled, so a remote URL carrying a token is refused
with nothing written. Capsules are checked the same way when sealed and
when read.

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

Redacting twice changes nothing (a proptest checks this). Detection runs per
call: a secret split across two calls is not recognised, so callers pass
whole lines. The rules match known shapes; an unlabelled high-entropy string
is not redacted.

## Caps and gap markers

Each recording call is one `BEGIN IMMEDIATE` transaction: it reads what the
Launch and project store, plans the chunk (`plan_excerpt`, `plan_raw`), and
writes the kept prefix and the gap marker together. An excerpt is redacted
before it is capped, so truncation never cuts a secret in a way that hides
it from redaction, and the kept prefix ends on a character boundary. The
cap counts stored bytes: a Launch stores exactly 65 536 bytes of excerpts
when it is offered more. SQL triggers (`excerpts_cap`, `raw_records_cap`)
refuse an over-cap insert that skips the planner.

`recording_gaps` holds one row per Launch, class and reason:

| Column | Meaning |
|---|---|
| `class` | `excerpt` or `raw` |
| `reason` | `launch_cap`, `project_cap`, `raw_disabled` or `disk_pressure` |
| `after_seq` | The last record stored before the gap began (0 for none); a record with this seq that was truncated lost its tail |
| `dropped_bytes`, `dropped_chunks` | Totals, added to on every drop |
| `first_at`, `last_at` | First and latest drop, ms since the epoch |

With raw recording disabled, every raw chunk adds to the `raw_disabled` gap,
so a replay can tell that output existed and was not recorded.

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
facts again returns the same row (`UNIQUE (subject, body)`). Reading a
capsule (`Capsule::from_json`) refuses an unknown `schema_version`, unknown
fields, a document that is not in canonical encoding, a string that is not
structured text, a broken `supersedes` chain, a divergence outside the
capsule, and an intent whose events do not replay through
`tomte_core::intent::Intent::apply` to its recorded state. `Engine::capsule`
also checks that every referenced excerpt is still stored at its recorded
size.

`tomte capsule <task|#alias|op>` seals and prints the capsule of a task's
latest intent. Capsules, excerpts, raw records and gaps live in the state
database, so `tomte backup` and `tomte restore` carry them.

## Storage pressure

Before a task mutation, a capsule seal or a recording, the engine measures
the WAL file and the free space on the state volume (`statvfs`, blocks
available to unprivileged users) and applies `record::assess`:

- free space below 512 MiB (`free_floor_bytes`): task mutations and capsule
  seals fail with `DiskPressure` before any Git object or row is written;
  a recording becomes a `disk_pressure` gap.
- WAL over 64 MiB (`wal_target_bytes`): a `PASSIVE` checkpoint runs first.
  `journal_size_limit` is set to the same target, so the next write
  truncates the WAL back to it.

Startup recovery is not gated: reconciling an unresolved intent writes a
few rows and settles state the owner needs.

## Schema

Migration 2 adds `excerpts`, `raw_records`, `recording_gaps`,
`replay_capsules` and the two cap triggers. A schema 1 database migrates in
place. An S1-05 build refuses a schema 2 database (`NewerSchema`) rather
than misreading it.

## Not in S1-06

- Nothing produces excerpts or raw records yet: the Claude adapter (S1-10)
  calls `record_excerpt` and `record_raw`, and the PTY bridge is not wired
  to raw recording. Intent capsules carry no Launch link until intents
  record their Launch.
- The 14-day excerpt retention of ADR-0001 §5 is not enforced; there is no
  long-running daemon to run it yet.
- The disk-pressure incident is the refusal and the gap marker; there is no
  durable incident record, and the stop path under a full disk is S1-08.
- Raw recording is a `Config` field; `tomte init` exposes the opt-in with
  S1-10.

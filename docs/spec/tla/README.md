# TLA+ models

`IntentJournal.tla` models the journal-before-ref-update protocol from
[ADR-0001](../../adr/0001-authority-and-recovery.md). It is the S1-02 obligation
named in [state-machines.md](../state-machines.md) §1.

## Running

```sh
docs/spec/tla/check-tlc.sh
```

The script downloads `tla2tools.jar` (TLA+ `v1.7.4`, SHA-256
`936a262061c914694dfd669a543be24573c45d5aa0ff20a8b96b23d01e050e88`) into
`${XDG_CACHE_HOME:-~/.cache}/tomte/tla/` and checks the checksum. Set
`TLA2TOOLS_JAR` to use a jar you already have; it must match the same checksum.
The script exits non-zero if the positive check finds a violation, or if any
mutation does not produce its expected violation.

It runs:

1. **Positive check:** `IntentJournal.tla` with `IntentJournal.cfg`. It must
   finish with no error, which includes TLC's default deadlock check.
2. **Mutation checks:** each `MUTATION-POINT: <name>` line in the spec is
   removed (or rewritten) in a scratch copy, and TLC must fail with the named
   invariant. The script also fails if a marker is missing, duplicated, or the
   edit leaves the spec unchanged, so the checks cannot pass by doing nothing.

| Mutation | Edit | Expected violation |
|---|---|---|
| `cas-guard` | drop `gitRef = Oid0` from `GitCasSucceed` | `NoOverwriteExternalRef` |
| `divergence-write` | `divergence' = TRUE` becomes `UNCHANGED divergence` | `NoSilentOverwriteOnDivergence` |
| `divergence-guard` | drop `divergence = FALSE` from `ObserveRefForReconcile` | `NoSilentOverwriteOnDivergence` |
| `quiescence-guard` | drop the `inFlightProc` quiescence guard from `ObserveRefForReconcile` | `NoSettleNotAppliedWhileRunning` |

## Recorded results (2026-11-26)

TLC2 Version 2.19 of 08 August 2024 (rev: 5a47802), from `tla2tools.jar` v1.7.4,
1 worker, Temurin JDK 27, Linux x86_64.

| Run | Result | States generated | Distinct states | Depth |
|---|---|---|---|---|
| positive | No error found | 345 | 90 | 8 |
| `cas-guard` | `Invariant NoOverwriteExternalRef is violated`, exit 12 | 35 | 21 | — |
| `divergence-write` | `Invariant NoSilentOverwriteOnDivergence is violated`, exit 12 | 344 | 95 | — |
| `divergence-guard` | `Invariant NoSilentOverwriteOnDivergence is violated`, exit 12 | 369 | 105 | — |
| `quiescence-guard` | `Invariant NoSettleNotAppliedWhileRunning is violated`, exit 12 | 28 | 21 | — |

Counts for the mutation runs are at the point TLC stopped on the first violation.

## Model changes made for S1-02

The Day-0 model passed TLC, but removing the CAS guard or the divergence flag
write also passed, so the negative test could not succeed:

- `overwroteExt` was declared and checked but never assigned. `GitCasSucceed`
  now sets it when the CAS fires while `gitRef = OidExt`.
- `NoSilentOverwriteOnDivergence` was stated over `divergence`, so dropping the
  flag write made it vacuously true. It is now stated over a new ghost,
  `everObservedExt`, set when a settlement observes `OidExt`. The property is
  unchanged in meaning: once Tomte has seen an external OID, only the owner may
  settle the intent.

Both changes leave the positive state space at 90 distinct states.

## Known gaps

- `AppliedHasBasis` is vacuous: every settlement resets `observedRef` to
  `"none"`, so the `observedRef = "none"` disjunct is always true in
  `ObservedApplied`. It needs a ghost recording what the settlement actually
  observed before it can catch a bad `ObservedApplied`.
- These model changes touch an authority boundary and have not yet had the
  `sol 6.2` + `astra 6.2` challenge round required by `AGENTS.md`.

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
`${XDG_CACHE_HOME:-~/.cache}/tomte/tla/v1.7.4/` and checks the checksum. Set
`TLA2TOOLS_JAR` to use a jar you already have (relative paths are fine); it must
match the same checksum.
The script exits non-zero if the positive check finds a violation, the registry
check fails, or any mutation does not produce its expected violation.

It runs the following checks for all three modules, with separate mutation registries. The LaunchFencing and ShiftSafety suites run concurrently in separate scratch directories.

1. **Positive check:** each `.tla` module with its matching `.cfg`. It must
   finish with no invariant violation and no deadlock. None of the models check
   liveness or fairness. `ExternalOwnerEdit` in `IntentJournal` is always
   enabled, so its deadlock check does not prove protocol progress.
2. **Registry check:** the `MUTATION-POINT` markers in the spec must match the
   `MUTATIONS` registry in `check-tlc.sh` exactly, so a new marker without a
   mutation test (or a stale registry entry) fails.
3. **Mutation checks:** each `MUTATION-POINT: <name>` line in the spec is
   removed (or rewritten) in a scratch copy, and TLC must fail with the named
   invariant. The script also fails if a marker is missing, duplicated, or the
   edit leaves the spec unchanged, so the checks cannot pass by doing nothing.
   Mutations marked `exclusive` also run to completion with their expected
   invariant omitted; every other invariant must still hold.

| Mutation | Edit | Expected violation |
|---|---|---|
| `cas-guard` | drop `gitRef = Oid0` from `GitCasSucceed` | `NoOverwriteExternalRef` |
| `divergence-write` | `divergence' = TRUE` becomes `UNCHANGED divergence` | `NoSilentOverwriteOnDivergence` |
| `divergence-guard` | drop `divergence = FALSE` from `ObserveRefForReconcile` | `NoSilentOverwriteOnDivergence` |
| `quiescence-guard` | drop the `inFlightProc` quiescence guard from `ObserveRefForReconcile` | `NoSettleNotAppliedWhileRunning` |
| `success-guard` | drop `inFlightProc = "exited_ok"` from `SettleOk` | `AppliedHasBasis` |
| `settle-observation-guard` | drop `observedRef = "none"` from `SettleOk` | `NoSettlementIgnoresObservation` |

## Recorded results (2026-11-27)

TLC2 Version 2.19 of 08 August 2024 (rev: 5a47802), from `tla2tools.jar` v1.7.4,
1 worker, Temurin JDK 27, Linux x86_64.

| Run | Result | States generated | Distinct states | Depth |
|---|---|---|---|---|
| positive | No error found | 318 | 84 | 8 |
| `cas-guard` | `Invariant NoOverwriteExternalRef is violated`, exit 12 | 35 | 21 | — |
| `divergence-write` | `Invariant NoSilentOverwriteOnDivergence is violated`, exit 12 | 317 | 89 | — |
| `divergence-guard` | `Invariant NoSilentOverwriteOnDivergence is violated`, exit 12 | 342 | 99 | — |
| `quiescence-guard` | `Invariant NoSettleNotAppliedWhileRunning is violated`, exit 12 | 28 | 21 | — |
| `success-guard` | `Invariant AppliedHasBasis is violated`, exit 12 | 7 | 7 | — |
| `settle-observation-guard` | `Invariant NoSettlementIgnoresObservation is violated`, exit 12 | 41 | 23 | — |

Counts for the mutation runs are at the point TLC stopped on the first violation.

## Model changes made for S1-02

The Day-0 model passed TLC, but removing the CAS guard or the divergence flag
write also passed, so the negative test could not succeed. Review of the first
fix found two more holes. Changes:

- **`overwroteExt` was never assigned.** `GitCasSucceed` now sets it when the
  CAS fires while `gitRef = OidExt`.
- **`NoSilentOverwriteOnDivergence` was stated over `divergence`**, so dropping
  the flag write made it vacuously true. It is now stated over a ghost,
  `everObservedExt`, set when a settlement observes `OidExt`. Meaning is
  unchanged: once Tomte has seen an external OID, only the owner may settle.
- **`AppliedHasBasis` accepted absence of evidence.** Its old
  `observedRef = "none"` disjunct held on the normal `SettleOk` path, which
  leaves `observedRef` as it is, so an erroneous failed-CAS to
  `ObservedApplied` step passed TLC. A ghost, `settleBasis`, now records the
  evidence read from the real state when a settlement step fires
  (`<<"cas", inFlightProc>>` or `<<"ref", observedRef>>`), and
  `ObservedApplied` requires a successful CAS or an observation of `Oid1`.
- **`SettleOk` could ignore a held observation.** TLC reached: CAS succeeds,
  owner moves the ref to `OidExt`, reconcile observes `OidExt`, then `SettleOk`
  records `ObservedApplied` with no divergence. `SettleOk` now requires
  `observedRef = "none"`, so once an observation is held only
  `CommitObservedSettlement` can settle, and the new invariant
  `NoSettlementIgnoresObservation` checks that no automatic settlement leaves an
  observation unconsumed.

The positive state space went from 90 to 84 distinct states: the removed
`SettleOk` interleavings.

## S2-01: Launch fencing

`LaunchFencing.tla` models the replacement barrier and durable permits from
[ADR-0003](../../adr/0003-evidence-compiler-and-parallel-lanes.md).
It starts with two occupied scopes and a capacity of two. Either the review
or CI lane may request replacement. There is one replacement candidate, one
successor builder, one second-generation reviewer and one unrelated work slot.

Each replacement request carries a distinct operation ID, including a retry
by the same lane. Admission uses the durable permit ledger, which is separate
from the physical scope lifecycle. Reservations precede spawn and survive
restart. Restart turns live scopes into adopted scopes, treats unspawned
reservations as possibly occupied, clears fence authority, and requires
occupancy reconciliation before new admission. Only confirmed reap or absence
releases a permit.

The remote CAS may complete while the daemon is recovering; it uses the head
pinned at admission. The human head and base can move independently of the
replacement steps. Review reports require fence authority at acceptance;
previously accepted evidence retains its binding after revocation. Forge CI
observations have no reviewer fence requirement.

| Invariant | Safety property |
|---|---|
| `ReplacementUniqueness` | Outside `OutcomeUnknown`, at most one unresolved operation exists, regardless of lane. |
| `StaleEvidenceExclusion` | Ready requires both evidence bindings to match the epoch, head and base. The two reviewer generations have immutable bindings. |
| `UnknownOutcomeExclusion` | An unknown push has exactly one unresolved operation and cannot be ready. Together with `ReplacementUniqueness`, this covers every phase. |
| `NoOverwriteHumanPush` | A CAS never writes over the intervening human head; the overwrite ghost is independent of the expected head. |
| `StopBeforeReplace` | No successor reservation or spawn while either obsolete scope is occupied. |
| `ResourceSafety` | Every reserved, live, adopted or unconfirmed scope has a permit; permits and physical occupancy together stay within capacity. |
| `RestartSafety` | Fence authority belongs only to known live scopes. No admission occurs with unknown occupancy and no reviewer report is accepted without fence authority. |

### Recorded results (2026-12-01)

Pinned TLC v1.7.4, one worker, Temurin JDK 27. Positive check: 367,570
states generated, 50,473 distinct states, depth 22, no invariant violation.
All 15 mutations stopped with exit 12 and the named invariant violation.

| Mutation | Guard or write changed | Expected violation | Generated | Distinct |
|---|---|---|---:|---:|
| `unique-admission` | Allow competing replacement ID | `ReplacementUniqueness` | 15 | 15 |
| `fresh-head` | Ignore tested head | `StaleEvidenceExclusion` | 2,670 | 966 |
| `fresh-base` | Ignore tested base | `StaleEvidenceExclusion` | 2,802 | 1,008 |
| `fresh-epoch` | Ignore evidence epoch | `StaleEvidenceExclusion` | 220,767 | 35,438 |
| `unknown-readiness` | Allow join during unknown push | `UnknownOutcomeExclusion` | 102,072 | 17,864 |
| `unknown-admission` | Admit a second operation during unknown push | `UnknownOutcomeExclusion` | 37,045 | 7,903 |
| `pinned-cas` | Remove expected-old CAS guard | `NoOverwriteHumanPush` | 37,057 | 7,906 |
| `refresh-cas` | Refresh expected head on dispatch | `NoOverwriteHumanPush` | 37,095 | 7,922 |
| `drain-obsolete` | Reserve successor before old scopes drain | `StopBeforeReplace` | 160 | 99 |
| `drop-adopted-permit` | Drop live/adopted permits on restart | `ResourceSafety` | 14 | 14 |
| `drop-unconfirmed-permit` | Release permit before confirmed reap | `ResourceSafety` | 6 | 6 |
| `occupancy-known` | Reserve with incomplete occupancy discovery | `RestartSafety` | 520 | 262 |
| `replacement-known` | Admit replacement before occupancy discovery | `RestartSafety` | 141 | 89 |
| `report-fence` | Accept a report without fence authority | `RestartSafety` | 21 | 21 |
| `revoke-fence` | Retain fence authority on restart | `RestartSafety` | 14 | 14 |

Discovery and accounting are independent: removing the discovery guard does
not change the permit ledger, and dropping a permit does not grant fence
authority or bypass discovery. In the isolation checks, TLC omits only the
expected invariant and exhausts the mutated state space. All four checks
passed, so the expected failure does not depend on TLC's invariant order.

| Isolation check | Generated | Distinct |
|---|---:|---:|
| `drop-adopted-permit` | 872,573 | 113,475 |
| `drop-unconfirmed-permit` | 577,276 | 76,794 |
| `occupancy-known` | 681,165 | 92,630 |
| `replacement-known` | 708,226 | 97,129 |

The model bounds the number of epochs, scope identities, and ref moves. It
abstracts evidence producer validation into trusted observations and immutable
review bindings; it does not model artifact bytes, CI leaf validation, or
multiple independent resource classes. A divergent remote outcome can remain
unknown indefinitely. It does not prove eventual recovery or scheduler fairness.

## S3-01: Unattended shift safety

[`ShiftSafety.tla`](ShiftSafety.tla) checks the admission, decision and review
boundaries in [ADR-0004](../../adr/0004-unattended-shift-cordon-and-dag.md).
TLC starts from five initial states. Three exercise the same atomic admission
with different inputs: a changing Git DAG, a competing writer, or a hazardous
host. The other two exercise a single question and a single review round.
Restart and recovery can interleave in every case. This split bounds the search;
it does not explore every combination of faults across the five cases.

| Invariants | What TLC checks |
|---|---|
| `DagReadinessSafety` | B requires A. A spec edit can add a back edge. The grant pins both reconciled Git revisions, the human landing observation for A's revision, and its inclusion in B's base. An open or green PR is not a landing. Later ref edits do not update the grant. |
| `WritePathDisjointness`, `AcceptedChangesWithinAuthorizedWriteSet` | A parked incumbent still holds `lib/mod` until reap. `lib` overlaps that reservation; `library` does not. The broker checks edits and both rename endpoints from the candidate tree against the grant. A builder may omit a path from its submission; the accepted diff still includes it. The invariants use explicit subtree sets rather than the broker's prefix predicate. |
| `UnresolvedLaunchHazardSafety`, `CordonAdmissionSafety` | Reap and intent settlement each remove one hazard. Acknowledgement, manual cause clear, cooldown and restart do not settle either. Clearing a keyed cause preserves its neighbors. A cleared cause can recur, including after a fresh sample. Heavy work needs a fresh sample and no Heavy or All cause; a Browser-only cause does not block it. |
| `DecisionDeadlineSafety`, `DecisionTerminalOutcomeUnique` | The answer handler tests the boot and monotonic tick in the terminal write. At the deadline it defaults and parks, even if the timer has not fired. Loss of continuity defaults an open question. Both handlers compete for one terminal outcome. The invariant checks the recorded terminal tick directly, independently of the handler’s cutoff. |
| `DualSeatJoinSafety`, `BudgetConservation` | Draft CI and both frozen seats must pass on the same head, base and epoch. Narrowing the live policy cannot remove a seat. A change request can propose one causal rework operation per seat; at most one wins the epoch, and replay cannot debit twice. Every debit must match a change request from that seat on that exact candidate. |
| `RestartRecoverySafety` | Restart invalidates admission authority and host telemetry while retaining the grant, cordon causes, terminal outcome and entire review round. In every case restart discards the previous sample. Recovery must read a fresh post-restart sample before it can restore admission authority. |

The model takes canonical paths, forge observations, authenticated seat reports
and clock samples as inputs. One host stands for a fixed host key, one tick for
the deadline, and one rework ID per seat for competing causal operations. It
does not check Git ancestry computation, path normalization, SQLite crash
atomicity or supervisor authentication. The mutation registry in `check-tlc.sh`
names the invariant expected to fail for each weakened guard or lost write.

Pinned TLC v1.7.4 generated 111,082 states, found 10,515 distinct states and
reached depth 12 with no violations. All 37 ShiftSafety mutations stopped on
the expected invariant (exit 12).

An independent `gpt-6.2-astra` (medium) review of `b5eeb73` requested changes
to recovery observations, broker inputs, debit authorization, deadline checks
and recurring cordons. The model and mutation registry now cover those five
findings. A review of the revision and the `sol 6.2` challenge remain open.

## Known gaps

- No liveness: the model does not show that an intent eventually settles.
- These model changes touch an authority boundary. They were reviewed by
  `sol 6.2`; the `astra 6.2` round required by `AGENTS.md` has not run.

--------------------------- MODULE IntentJournal ---------------------------
EXTENDS Naturals, Sequences

(*
  TLA+ model of Tomte's journal-before-ref-update protocol (ADR-0001).
  Reworked after sol 6.2 + astra 6.2 Day-0 challenge to model:
    - Local Git CAS subprocess surviving daemon crash (inFlightProc)
    - Quiescence requirement before negative observation settles ObservedNotApplied
    - Separate observation vs SQLite settlement steps (crashable between them)
    - Arbitrary external owner ref edits at ANY point (pre-CAS, post-CAS, revert to Oid0)
    - Action-level no-overwrite tracking (overwroteExt ghost flag)
    - Divergence safety stated over an observation ghost (everObservedExt)

  MUTATION-POINT markers tag the guards that check-tlc.sh removes one at a
  time; each removal must make TLC report an invariant violation.

  Run with the pinned TLC (positive check + mutation checks):
    docs/spec/tla/check-tlc.sh
*)

CONSTANTS Oid0, Oid1, OidExt

VARIABLES
  intentState,    \* "Pending" | "Executing" | "OutcomeUnknown" |
                  \* "ObservedApplied" | "ObservedNotApplied" | "ResolvedByOwner"
  gitRef,         \* Current authoritative Git ref OID: Oid0 | Oid1 | OidExt
  inFlightProc,   \* Local Git CAS subprocess: "idle" | "running" | "exited_ok" | "exited_fail"
  observedRef,    \* Last ref OID observed during settle/reconcile: "none" | Oid0 | Oid1 | OidExt
  divergence,     \* TRUE if UnexpectedRefDivergence recorded
  everApplied,    \* Ghost: TRUE iff Tomte's CAS ever transitioned Oid0 -> Oid1
  overwroteExt,   \* Ghost: TRUE iff Tomte's CAS ever overwrote OidExt
  everObservedExt \* Ghost: TRUE iff a settlement ever observed OidExt (independent of `divergence`)

vars == <<intentState, gitRef, inFlightProc, observedRef, divergence, everApplied, overwroteExt, everObservedExt>>

Init ==
  /\ intentState = "Pending"
  /\ gitRef = Oid0
  /\ inFlightProc = "idle"
  /\ observedRef = "none"
  /\ divergence = FALSE
  /\ everApplied = FALSE
  /\ overwroteExt = FALSE
  /\ everObservedExt = FALSE

\* Step 1: Journal Executing in SQLite WAL and spawn local Git CAS subprocess
JournalAndSpawn ==
  /\ intentState = "Pending"
  /\ inFlightProc = "idle"
  /\ intentState' = "Executing"
  /\ inFlightProc' = "running"
  /\ UNCHANGED <<gitRef, observedRef, divergence, everApplied, overwroteExt, everObservedExt>>

\* Step 2a: In-flight Git CAS succeeds (atomic CAS: requires gitRef = Oid0).
\* Notice: can fire even AFTER daemon crashed (intentState = "OutcomeUnknown")!
\* overwroteExt records the overwrite at action level, so dropping the guard is caught.
GitCasSucceed ==
  /\ inFlightProc = "running"
  /\ gitRef = Oid0                                   \* MUTATION-POINT: cas-guard
  /\ overwroteExt' = (overwroteExt \/ gitRef = OidExt)
  /\ gitRef' = Oid1
  /\ inFlightProc' = "exited_ok"
  /\ everApplied' = TRUE
  /\ UNCHANGED <<intentState, observedRef, divergence, everObservedExt>>

\* Step 2b: In-flight Git CAS fails (transient error or ref != Oid0).
GitCasFail ==
  /\ inFlightProc = "running"
  /\ inFlightProc' = "exited_fail"
  /\ UNCHANGED <<intentState, gitRef, observedRef, divergence, everApplied, overwroteExt, everObservedExt>>

\* Step 3a: Normal settle after CAS returned ok
SettleOk ==
  /\ intentState = "Executing"
  /\ inFlightProc = "exited_ok"
  /\ intentState' = "ObservedApplied"
  /\ UNCHANGED <<gitRef, inFlightProc, observedRef, divergence, everApplied, overwroteExt, everObservedExt>>

\* Step 3b: Observe authoritative Git ref (separate step from SQLite commit!).
\* Requires local subprocess quiescence (inFlightProc # "running").
ObserveRefForReconcile ==
  /\ intentState \in {"Executing", "OutcomeUnknown"}
  /\ inFlightProc \in {"idle", "exited_ok", "exited_fail"}  \* MUTATION-POINT: quiescence-guard
  /\ observedRef = "none"
  /\ divergence = FALSE                                  \* MUTATION-POINT: divergence-guard
  /\ observedRef' = gitRef
  /\ UNCHANGED <<intentState, gitRef, inFlightProc, divergence, everApplied, overwroteExt, everObservedExt>>

\* Step 3c: Commit settlement to SQLite based on previously observedRef.
\* (External owner may have edited gitRef between Observe and Commit!)
CommitObservedSettlement ==
  /\ intentState \in {"Executing", "OutcomeUnknown"}
  /\ observedRef # "none"
  /\ IF observedRef = Oid1 THEN
       /\ intentState' = "ObservedApplied"
       /\ UNCHANGED <<divergence, everObservedExt>>
     ELSE IF observedRef = Oid0 THEN
       /\ intentState' = "ObservedNotApplied"
       /\ UNCHANGED <<divergence, everObservedExt>>
     ELSE
       /\ intentState' = "OutcomeUnknown"
       /\ divergence' = TRUE                             \* MUTATION-POINT: divergence-write
       /\ everObservedExt' = TRUE
  /\ observedRef' = "none"
  /\ UNCHANGED <<gitRef, inFlightProc, everApplied, overwroteExt>>

\* Daemon crash at ANY non-terminal point (leaves inFlightProc untouched!)
DaemonCrash ==
  /\ intentState \in {"Executing", "OutcomeUnknown"}
  /\ intentState' = "OutcomeUnknown"
  /\ observedRef' = "none"
  /\ UNCHANGED <<gitRef, inFlightProc, divergence, everApplied, overwroteExt, everObservedExt>>

\* Owner explicitly resolves a parked divergence / OutcomeUnknown intent
OwnerResolve ==
  /\ intentState = "OutcomeUnknown"
  /\ inFlightProc # "running"
  /\ divergence = TRUE
  /\ intentState' = "ResolvedByOwner"
  /\ UNCHANGED <<gitRef, inFlightProc, observedRef, divergence, everApplied, overwroteExt, everObservedExt>>

\* External owner edits gitRef at ANY time (including post-CAS or reverting to Oid0)
ExternalOwnerEdit ==
  /\ \E nextOid \in {Oid0, Oid1, OidExt} :
       /\ nextOid # gitRef
       /\ gitRef' = nextOid
  /\ UNCHANGED <<intentState, inFlightProc, observedRef, divergence, everApplied, overwroteExt, everObservedExt>>

\* Stuttering step once settled so TLC distinguishes legitimate terminal quiescence
\* from unintended deadlock (with -deadlock or explicit TerminalStutter)
TerminalStutter ==
  /\ intentState \in {"ObservedApplied", "ObservedNotApplied", "ResolvedByOwner"}
  /\ UNCHANGED vars

Next ==
  \/ JournalAndSpawn
  \/ GitCasSucceed
  \/ GitCasFail
  \/ SettleOk
  \/ ObserveRefForReconcile
  \/ CommitObservedSettlement
  \/ DaemonCrash
  \/ OwnerResolve
  \/ ExternalOwnerEdit
  \/ TerminalStutter

Spec == Init /\ [][Next]_vars

\* --- Safety Invariants ---

TypeOK ==
  /\ intentState \in {
       "Pending", "Executing", "OutcomeUnknown",
       "ObservedApplied", "ObservedNotApplied", "ResolvedByOwner"
     }
  /\ gitRef \in {Oid0, Oid1, OidExt}
  /\ inFlightProc \in {"idle", "running", "exited_ok", "exited_fail"}
  /\ observedRef \in {"none", Oid0, Oid1, OidExt}
  /\ divergence \in BOOLEAN
  /\ everApplied \in BOOLEAN
  /\ overwroteExt \in BOOLEAN
  /\ everObservedExt \in BOOLEAN

\* 1. Tomte's CAS NEVER overwrites an external owner ref
NoOverwriteExternalRef ==
  ~overwroteExt

\* 2. Tomte NEVER settles ObservedNotApplied while a local CAS subprocess is still running
NoSettleNotAppliedWhileRunning ==
  (intentState = "ObservedNotApplied") => (inFlightProc # "running")

\* 3. Once a settlement observed OidExt, the intent is NEVER auto-settled
\*    (ObservedApplied / ObservedNotApplied); only the owner can settle it.
\*    Stated over the everObservedExt ghost, not `divergence`, so removing the
\*    divergence flag write or its guard is caught instead of made vacuous.
NoSilentOverwriteOnDivergence ==
  everObservedExt => (intentState \in {"OutcomeUnknown", "ResolvedByOwner"})

\* 4. Settling ObservedApplied implies either Tomte applied Oid1 or Oid1 was observed
AppliedHasBasis ==
  (intentState = "ObservedApplied") => (everApplied \/ gitRef = Oid1 \/ observedRef = "none")

=============================================================================

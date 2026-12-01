--------------------------- MODULE LaunchFencing ---------------------------
EXTENDS Naturals, FiniteSets

(* S2-01: one candidate, two competing failure lanes, one replacement,
   two obsolete scopes and a bounded pool shared with unrelated work.
   Scope identities stand for immutable (launch_id, generation) pairs.
   Remote CAS can finish after a timeout or daemon restart. *)

Old == {"review", "builder"}
Scopes == Old \cup {"successor", "review2", "other"}
Lanes == {"review", "ci"}
OccupiedStates == {"reserved", "live", "ReapUnconfirmed", "adopted"}
Capacity == 2

VARIABLES candidate, ops, push, scopes, known, fence, evidence, ready, overwrite, reviewBinding, unsafeAdmission
vars == <<candidate, ops, push, scopes, known, fence, evidence, ready, overwrite, reviewBinding, unsafeAdmission>>

Occupied == {s \in Scopes : scopes[s] \in OccupiedStates}
KnownOccupied == Occupied \cap known
Current == <<candidate.epoch, candidate.head, candidate.base>>
InitialBinding == <<1, "H1", "B1">>
NoBinding == <<0, "none", "none">>
Unknown == push.phase = "OutcomeUnknown"

Init ==
  /\ candidate = [epoch |-> 1, head |-> "H1", base |-> "B1"]
  /\ ops = {}
  /\ push = [phase |-> "idle", expected |-> "none", result |-> "none"]
  /\ scopes = [s \in Scopes |-> IF s \in Old THEN "live" ELSE "absent"]
  /\ known = Scopes
  /\ fence = Old
  /\ evidence = [l \in Lanes |-> NoBinding]
  /\ ready = FALSE
  /\ overwrite = FALSE
  /\ reviewBinding = NoBinding
  /\ unsafeAdmission = FALSE

AdmitReplacement(l) ==
  /\ candidate.epoch = 1
  /\ candidate.head = "H1"
  /\ push.phase = "idle"
  /\ known = Scopes                           \* MUTATION-POINT: replacement-known
  /\ l \notin ops
  /\ ops = {}                                 \* MUTATION-POINT: unique-admission
  /\ unsafeAdmission' = (unsafeAdmission \/ known # Scopes)
  /\ ops' = ops \cup {l}
  /\ push' = [push EXCEPT !.expected = candidate.head]
  /\ fence' = fence \ Old
  /\ ready' = FALSE
  /\ UNCHANGED <<candidate, scopes, known, evidence, overwrite, reviewBinding>>

Stop(s) ==
  /\ s \in Occupied
  /\ scopes[s] \in {"live", "adopted"}
  /\ scopes' = [scopes EXCEPT ![s] = "ReapUnconfirmed"]
  /\ fence' = fence \ {s}
  /\ UNCHANGED <<candidate, ops, push, known, evidence, ready, overwrite, reviewBinding, unsafeAdmission>>

ConfirmReap(s) ==
  /\ s \in Occupied
  /\ scopes' = [scopes EXCEPT ![s] = "reaped"]
  /\ known' = known \cup {s}
  /\ fence' = fence \ {s}
  /\ UNCHANGED <<candidate, ops, push, evidence, ready, overwrite, reviewBinding, unsafeAdmission>>

Reserve(s) ==
  /\ s \in {"successor", "review2", "other"}
  /\ scopes[s] = "absent"
  /\ known = Scopes                            \* MUTATION-POINT: occupancy-known
  /\ Cardinality(KnownOccupied) < Capacity
  /\ IF s = "successor" THEN
       /\ ops # {}
       /\ Old \cap Occupied = {}              \* MUTATION-POINT: drain-obsolete
     ELSE IF s = "review2" THEN
       /\ candidate.epoch = 2
       /\ scopes["successor"] = "reaped"
     ELSE TRUE
  /\ unsafeAdmission' = (unsafeAdmission \/ known # Scopes)
  /\ scopes' = [scopes EXCEPT ![s] = "reserved"]
  /\ UNCHANGED <<candidate, ops, push, known, fence, evidence, ready, overwrite, reviewBinding>>

Spawn(s) ==
  /\ scopes[s] = "reserved"
  /\ known = Scopes
  /\ reviewBinding' = IF s = "review2" THEN Current ELSE reviewBinding
  /\ scopes' = [scopes EXCEPT ![s] = "live"]
  /\ fence' = fence \cup {s}
  /\ UNCHANGED <<candidate, ops, push, known, evidence, ready, overwrite, unsafeAdmission>>

Dispatch ==
  /\ push.phase = "idle"
  /\ "successor" \in fence
  /\ ops # {}
  /\ push' = [push EXCEPT !.phase = "Executing", !.expected = push.expected]  \* MUTATION-POINT: refresh-cas
  /\ UNCHANGED <<candidate, ops, scopes, known, fence, evidence, ready, overwrite, reviewBinding, unsafeAdmission>>

CasSuccess ==
  /\ push.phase \in {"Executing", "OutcomeUnknown"}
  /\ push.result = "none"
  /\ candidate.head = push.expected            \* MUTATION-POINT: pinned-cas
  /\ overwrite' = (overwrite \/ candidate.head = "H2")
  /\ candidate' = [candidate EXCEPT !.head = "H3"]
  /\ push' = [push EXCEPT !.result = "applied"]
  /\ ready' = FALSE
  /\ UNCHANGED <<ops, scopes, known, fence, evidence, reviewBinding, unsafeAdmission>>

CasReject ==
  /\ push.phase \in {"Executing", "OutcomeUnknown"}
  /\ push.result = "none"
  /\ push' = [push EXCEPT !.result = "rejected"]
  /\ UNCHANGED <<candidate, ops, scopes, known, fence, evidence, ready, overwrite, reviewBinding, unsafeAdmission>>

Timeout ==
  /\ push.phase = "Executing"
  /\ push' = [push EXCEPT !.phase = "OutcomeUnknown"]
  /\ ready' = FALSE
  /\ UNCHANGED <<candidate, ops, scopes, known, fence, evidence, overwrite, reviewBinding, unsafeAdmission>>

SettleApplied ==
  /\ push.phase \in {"Executing", "OutcomeUnknown"}
  /\ push.result = "applied"
  /\ candidate.head = "H3"
  /\ candidate' = [candidate EXCEPT !.epoch = 2]
  /\ push' = [push EXCEPT !.phase = "settled"]
  /\ ops' = {}
  /\ ready' = FALSE
  /\ UNCHANGED <<scopes, known, fence, evidence, overwrite, reviewBinding, unsafeAdmission>>

SettleRejected ==
  /\ push.phase \in {"Executing", "OutcomeUnknown"}
  /\ push.result = "rejected"
  /\ push' = [push EXCEPT !.phase = "rejected"]
  /\ ops' = {}
  /\ UNCHANGED <<candidate, scopes, known, fence, evidence, ready, overwrite, reviewBinding, unsafeAdmission>>

HumanPush ==
  /\ candidate.head # "H2"
  /\ candidate' = [candidate EXCEPT !.head = "H2"]
  /\ ready' = FALSE
  /\ UNCHANGED <<ops, push, scopes, known, fence, evidence, overwrite, reviewBinding, unsafeAdmission>>

MoveBase ==
  /\ candidate.base = "B1"
  /\ candidate' = [candidate EXCEPT !.base = "B2"]
  /\ ready' = FALSE
  /\ UNCHANGED <<ops, push, scopes, known, fence, evidence, overwrite, reviewBinding, unsafeAdmission>>

(* A delayed report may arrive even after its producer has been reaped.
   Review bindings are fixed at launch; CI observations attest the tested pair.
   The two reviewers have distinct immutable scope identities. *)
Report(l, binding) ==
  /\ binding # NoBinding
  /\ IF l = "review" THEN binding \in {InitialBinding, reviewBinding}
     ELSE binding \in {InitialBinding, Current}
  /\ evidence' = [evidence EXCEPT ![l] = binding]
  /\ ready' = FALSE
  /\ UNCHANGED <<candidate, ops, push, scopes, known, fence, overwrite, reviewBinding, unsafeAdmission>>

Join ==
  /\ \A l \in Lanes : evidence[l] # NoBinding
  /\ \A l \in Lanes : evidence[l][1] = candidate.epoch  \* MUTATION-POINT: fresh-epoch
  /\ \A l \in Lanes : evidence[l][2] = candidate.head /\ evidence[l][3] = candidate.base  \* MUTATION-POINT: fresh-evidence
  /\ push.phase # "OutcomeUnknown"             \* MUTATION-POINT: unknown-readiness
  /\ push.phase \notin {"Executing", "rejected"}
  /\ ~(push.phase = "idle" /\ ops # {})
  /\ known = Scopes
  /\ ready' = TRUE
  /\ UNCHANGED <<candidate, ops, push, scopes, known, fence, evidence, overwrite, reviewBinding, unsafeAdmission>>

Restart ==
  /\ known' = Scopes \ Occupied
  /\ fence' = {}                               \* MUTATION-POINT: revoke-fence
  /\ scopes' = [s \in Scopes |-> IF scopes[s] = "live" THEN "adopted"
                                ELSE IF scopes[s] = "reserved" THEN "ReapUnconfirmed"
                                ELSE scopes[s]]
  /\ push' = IF push.phase = "Executing" THEN [push EXCEPT !.phase = "OutcomeUnknown"] ELSE push
  /\ ready' = FALSE
  /\ UNCHANGED <<candidate, ops, evidence, overwrite, reviewBinding, unsafeAdmission>>

Reconcile(s) ==
  /\ s \notin known
  /\ known' = known \cup {s}
  /\ UNCHANGED <<candidate, ops, push, scopes, fence, evidence, ready, overwrite, reviewBinding, unsafeAdmission>>

Next ==
  \/ \E l \in Lanes : AdmitReplacement(l)
  \/ \E s \in Scopes : Stop(s) \/ ConfirmReap(s) \/ Reserve(s) \/ Spawn(s) \/ Reconcile(s)
  \/ Dispatch \/ CasSuccess \/ CasReject \/ Timeout \/ SettleApplied \/ SettleRejected
  \/ HumanPush \/ MoveBase
  \/ \E l \in Lanes, b \in {InitialBinding, Current, reviewBinding} : Report(l, b)
  \/ Join \/ Restart

Spec == Init /\ [][Next]_vars

ReplacementUniqueness == Cardinality(ops) <= 1
StaleEvidenceExclusion == ready => (\A l \in Lanes : evidence[l] = Current)
UnknownOutcomeExclusion == Unknown => (~ready /\ Cardinality(ops) = 1)
NoOverwriteHumanPush == ~overwrite
StopBeforeReplace == scopes["successor"] # "absent" => Old \cap Occupied = {}
ResourceSafety == Cardinality(Occupied) <= Capacity
RestartSafety ==
  /\ ~unsafeAdmission
  /\ fence \subseteq {s \in known : scopes[s] = "live"}
=============================================================================

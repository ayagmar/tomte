--------------------------- MODULE LaunchFencing ---------------------------
EXTENDS Naturals, FiniteSets

(* S2-01: one candidate, two competing failure lanes, one replacement,
   two obsolete scopes and a bounded pool shared with unrelated work.
   Scope identities stand for immutable (launch_id, generation) pairs.
   Operation identities distinguish even retries by the same lane.
   Remote CAS can finish after a timeout or daemon restart. *)

Old == {"review", "builder"}
Scopes == Old \cup {"successor", "review2", "other"}
Lanes == {"review", "ci"}
OpIds == {1, 2}
PhysicalStates == {"live", "ReapUnconfirmed", "adopted"}
Capacity == 2

VARIABLES candidate, ops, push, scopes, permits, known, fence,
          evidence, ready, overwrite, reviewBinding, violations
vars == <<candidate, ops, push, scopes, permits, known, fence,
          evidence, ready, overwrite, reviewBinding, violations>>

\* Physical (including possibly still live) scopes are independent of the
\* durable permit ledger. Reserved slots consume permits before there is a scope.
Physical == {s \in Scopes : scopes[s] \in PhysicalStates}
Reserved == {s \in Scopes : scopes[s] = "reserved"}
UnresolvedScopes == Physical \cup Reserved
Current == <<candidate.epoch, candidate.head, candidate.base>>
InitialBinding == <<1, "H1", "B1">>
NoBinding == <<0, "none", "none">>
Unknown == push.phase = "OutcomeUnknown"
BindingOf(s) == IF s = "review" THEN InitialBinding ELSE reviewBinding

Init ==
  /\ candidate = [epoch |-> 1, head |-> "H1", base |-> "B1"]
  /\ ops = {}
  /\ push = [phase |-> "idle", expected |-> "none", result |-> "none"]
  /\ scopes = [s \in Scopes |-> IF s \in Old THEN "live" ELSE "absent"]
  /\ permits = Old
  /\ known = Scopes
  /\ fence = Old
  /\ evidence = [l \in Lanes |-> NoBinding]
  /\ ready = FALSE
  /\ overwrite = FALSE
  /\ reviewBinding = NoBinding
  /\ violations = [admission |-> FALSE, report |-> FALSE]

AdmitReplacement(l, id) ==
  /\ candidate.epoch = 1
  /\ candidate.head = "H1"
  /\ push.phase \in {"idle", "OutcomeUnknown"}
  /\ ~Unknown                                  \* MUTATION-POINT: unknown-admission
  /\ known = Scopes                             \* MUTATION-POINT: replacement-known
  /\ id \notin {op[2] : op \in ops}
  /\ Unknown \/ ops = {}                        \* MUTATION-POINT: unique-admission
  /\ violations' = [violations EXCEPT !.admission = (@ \/ known # Scopes)]
  /\ ops' = ops \cup {<<l, id>>}
  /\ push' = IF Unknown THEN push ELSE [push EXCEPT !.expected = candidate.head]
  /\ fence' = fence \ Old
  /\ ready' = FALSE
  /\ UNCHANGED <<candidate, scopes, permits, known, evidence, overwrite, reviewBinding>>

Stop(s) ==
  /\ scopes[s] \in {"live", "adopted"}
  /\ scopes' = [scopes EXCEPT ![s] = "ReapUnconfirmed"]
  /\ permits' = permits                         \* MUTATION-POINT: drop-unconfirmed-permit
  /\ fence' = fence \ {s}
  /\ UNCHANGED <<candidate, ops, push, known, evidence, ready, overwrite, reviewBinding, violations>>

ConfirmReap(s) ==
  /\ s \in UnresolvedScopes
  /\ scopes' = [scopes EXCEPT ![s] = "reaped"]
  /\ permits' = permits \ {s}
  /\ known' = known \cup {s}
  /\ fence' = fence \ {s}
  /\ UNCHANGED <<candidate, ops, push, evidence, ready, overwrite, reviewBinding, violations>>

Reserve(s) ==
  /\ s \in {"successor", "review2", "other"}
  /\ scopes[s] = "absent"
  /\ s \notin permits
  /\ known = Scopes                             \* MUTATION-POINT: occupancy-known
  /\ Cardinality(permits) < Capacity
  /\ IF s = "successor" THEN
       /\ ops # {}
       /\ Old \cap UnresolvedScopes = {}        \* MUTATION-POINT: drain-obsolete
     ELSE IF s = "review2" THEN
       /\ candidate.epoch = 2
       /\ scopes["successor"] = "reaped"
     ELSE TRUE
  /\ violations' = [violations EXCEPT !.admission = (@ \/ known # Scopes)]
  /\ permits' = permits \cup {s}
  /\ scopes' = [scopes EXCEPT ![s] = "reserved"]
  /\ UNCHANGED <<candidate, ops, push, known, fence, evidence, ready, overwrite, reviewBinding>>

Spawn(s) ==
  /\ scopes[s] = "reserved"
  /\ s \in permits
  /\ known = Scopes
  /\ reviewBinding' = IF s = "review2" THEN Current ELSE reviewBinding
  /\ scopes' = [scopes EXCEPT ![s] = "live"]
  /\ fence' = fence \cup {s}
  /\ UNCHANGED <<candidate, ops, push, permits, known, evidence, ready, overwrite, violations>>

Dispatch ==
  /\ push.phase = "idle"
  /\ "successor" \in fence
  /\ ops # {}
  /\ push' = [push EXCEPT !.phase = "Executing", !.expected = push.expected]  \* MUTATION-POINT: refresh-cas
  /\ UNCHANGED <<candidate, ops, scopes, permits, known, fence, evidence, ready, overwrite, reviewBinding, violations>>

CasSuccess ==
  /\ push.phase \in {"Executing", "OutcomeUnknown"}
  /\ push.result = "none"
  /\ candidate.head = push.expected             \* MUTATION-POINT: pinned-cas
  /\ overwrite' = (overwrite \/ candidate.head = "H2")
  /\ candidate' = [candidate EXCEPT !.head = "H3"]
  /\ push' = [push EXCEPT !.result = "applied"]
  /\ ready' = FALSE
  /\ UNCHANGED <<ops, scopes, permits, known, fence, evidence, reviewBinding, violations>>

CasReject ==
  /\ push.phase \in {"Executing", "OutcomeUnknown"}
  /\ push.result = "none"
  /\ push' = [push EXCEPT !.result = "rejected"]
  /\ UNCHANGED <<candidate, ops, scopes, permits, known, fence, evidence, ready, overwrite, reviewBinding, violations>>

Timeout ==
  /\ push.phase = "Executing"
  /\ push' = [push EXCEPT !.phase = "OutcomeUnknown"]
  /\ ready' = FALSE
  /\ UNCHANGED <<candidate, ops, scopes, permits, known, fence, evidence, overwrite, reviewBinding, violations>>

SettleApplied ==
  /\ push.phase \in {"Executing", "OutcomeUnknown"}
  /\ push.result = "applied"
  /\ candidate.head = "H3"
  /\ candidate' = [candidate EXCEPT !.epoch = 2]
  /\ push' = [push EXCEPT !.phase = "settled"]
  /\ ops' = {}
  /\ ready' = FALSE
  /\ UNCHANGED <<scopes, permits, known, fence, evidence, overwrite, reviewBinding, violations>>

SettleRejected ==
  /\ push.phase \in {"Executing", "OutcomeUnknown"}
  /\ push.result = "rejected"
  /\ push' = [push EXCEPT !.phase = "rejected"]
  /\ ops' = {}
  /\ UNCHANGED <<candidate, scopes, permits, known, fence, evidence, ready, overwrite, reviewBinding, violations>>

HumanPush ==
  /\ candidate.head # "H2"
  /\ candidate' = [candidate EXCEPT !.head = "H2"]
  /\ ready' = FALSE
  /\ UNCHANGED <<ops, push, scopes, permits, known, fence, evidence, overwrite, reviewBinding, violations>>

MoveBase ==
  /\ candidate.base = "B1"
  /\ candidate' = [candidate EXCEPT !.base = "B2"]
  /\ ready' = FALSE
  /\ UNCHANGED <<ops, push, scopes, permits, known, fence, evidence, overwrite, reviewBinding, violations>>

(* Only accepted reports enter evidence. A revoked reviewer may deliver bytes,
   but cannot create new accepted evidence. Previously accepted evidence retains
   its immutable launch binding; forge CI observations need no reviewer fence. *)
ReviewReport(s) ==
  /\ BindingOf(s) # NoBinding
  /\ s \in fence                                 \* MUTATION-POINT: report-fence
  /\ violations' = [violations EXCEPT !.report = (@ \/ s \notin fence)]
  /\ evidence' = [evidence EXCEPT !["review"] = BindingOf(s)]
  /\ ready' = FALSE
  /\ UNCHANGED <<candidate, ops, push, scopes, permits, known, fence, overwrite, reviewBinding>>

CiObservation(binding) ==
  /\ evidence' = [evidence EXCEPT !["ci"] = binding]
  /\ ready' = FALSE
  /\ UNCHANGED <<candidate, ops, push, scopes, permits, known, fence, overwrite, reviewBinding, violations>>

Join ==
  /\ \A l \in Lanes : evidence[l] # NoBinding
  /\ \A l \in Lanes : evidence[l][1] = candidate.epoch  \* MUTATION-POINT: fresh-epoch
  /\ \A l \in Lanes : evidence[l][2] = candidate.head   \* MUTATION-POINT: fresh-head
  /\ \A l \in Lanes : evidence[l][3] = candidate.base   \* MUTATION-POINT: fresh-base
  /\ push.phase # "OutcomeUnknown"               \* MUTATION-POINT: unknown-readiness
  /\ push.phase \notin {"Executing", "rejected"}
  /\ ~(push.phase = "idle" /\ ops # {})
  /\ known = Scopes
  /\ ready' = TRUE
  /\ UNCHANGED <<candidate, ops, push, scopes, permits, known, fence, evidence, overwrite, reviewBinding, violations>>

Restart ==
  /\ known' = Scopes \ UnresolvedScopes
  /\ fence' = {}                                 \* MUTATION-POINT: revoke-fence
  /\ scopes' = [s \in Scopes |-> IF scopes[s] = "live" THEN "adopted"
                                ELSE IF scopes[s] = "reserved" THEN "ReapUnconfirmed"
                                ELSE scopes[s]]
  /\ permits' = permits                           \* MUTATION-POINT: drop-adopted-permit
  /\ push' = IF push.phase = "Executing" THEN [push EXCEPT !.phase = "OutcomeUnknown"] ELSE push
  /\ ready' = FALSE
  /\ UNCHANGED <<candidate, ops, evidence, overwrite, reviewBinding, violations>>

Reconcile(s) ==
  /\ s \notin known
  /\ known' = known \cup {s}
  /\ UNCHANGED <<candidate, ops, push, scopes, permits, fence, evidence, ready, overwrite, reviewBinding, violations>>

Next ==
  \/ \E l \in Lanes, id \in OpIds : AdmitReplacement(l, id)
  \/ \E s \in Scopes : Stop(s) \/ ConfirmReap(s) \/ Reserve(s) \/ Spawn(s) \/ Reconcile(s)
  \/ Dispatch \/ CasSuccess \/ CasReject \/ Timeout \/ SettleApplied \/ SettleRejected
  \/ HumanPush \/ MoveBase
  \/ \E s \in {"review", "review2"} : ReviewReport(s)
  \/ \E b \in {InitialBinding, Current} : CiObservation(b)
  \/ Join \/ Restart

Spec == Init /\ [][Next]_vars

\* The unknown phase has its own (strictly stronger) uniqueness invariant,
\* so the two competing-admission mutations identify different failures.
ReplacementUniqueness == ~Unknown => Cardinality(ops) <= 1
StaleEvidenceExclusion == ready => (\A l \in Lanes : evidence[l] = Current)
UnknownOutcomeExclusion == Unknown => (~ready /\ Cardinality(ops) = 1)
NoOverwriteHumanPush == ~overwrite
StopBeforeReplace == scopes["successor"] # "absent" => Old \cap UnresolvedScopes = {}
ResourceSafety ==
  /\ UnresolvedScopes \subseteq permits
  /\ Cardinality(permits \cup Physical) <= Capacity
RestartSafety ==
  /\ ~violations.admission
  /\ ~violations.report
  /\ fence \subseteq {s \in known : scopes[s] = "live"}
=============================================================================

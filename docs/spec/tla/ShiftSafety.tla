---------------------------- MODULE ShiftSafety ----------------------------
EXTENDS Naturals, Sequences, FiniteSets

(* One dependent (B -> A), one incumbent writer, one host, one question and
   one dual-review round. Explore each boundary with the others healthy, not
   the Cartesian product of independent faults. All admission slices use
   the same atomic Admit. grant is an immutable receipt of its inputs. *)
VARIABLES slice, dag, host, grant, diff, known, question, round, writer, recoveryOK
shift == <<slice, dag, host, grant, diff, known, question, round>>
vars == <<shift, writer, recoveryOK>>
CONSTANTS None, TreeEdits
Refs == [t \in {"A", "B"} |-> 1]
\* B always requires A. Revision 3 of A introduces a back edge to B.
Deps(refs,t) == IF t = "B" THEN {"A"} ELSE IF refs[t] = 3 THEN {"B"} ELSE {}
Acyclic(refs) == \A t \in DOMAIN refs : \A u \in Deps(refs,t) : t \notin Deps(refs,u)
HealthyDag == [git |-> Refs, index |-> Refs,
               forge |-> "HumanLanded", observedOid |-> 1, baseOid |-> 1]
\* Canonical component sequences; lib and library are siblings, not prefixes.
Lib == <<"lib">>
File == <<"lib", "mod">>
Sibling == <<"library">>
Prefix(p,q) == Len(p) <= Len(q) /\ SubSeq(q,1,Len(p)) = p
Overlap(p,q) == Prefix(p,q) \/ Prefix(q,p)
\* Independent denotation of these finite subtrees for the safety checks.
Child == Append(File,"test")
SiblingFile == Append(Sibling,"mod")
BoundedEdits == SUBSET {File,Sibling}
Tree(p) == CASE p = Lib -> {Lib,File,Child} [] p = File -> {File,Child}
             [] p = Sibling -> {Sibling,SiblingFile} [] OTHER -> {p}
Hazards == {"ReapUnconfirmed", "OutcomeUnknown"}
Keys == {<<"Heavy","thermal">>, <<"Heavy","ram">>, <<"All","disk">>, <<"Browser","ram">>}
Blocking == {k \in Keys : k[1] \in {"Heavy","All"}}
HealthyHost == [hazards |-> {}, settled |-> {}, causes |-> {}, sample |-> "fresh", ack |-> FALSE,
                badCauseUpdate |-> FALSE]

Clock == [boot |-> 1, tick |-> 0, continuous |-> TRUE]
OpenQuestion == [now |-> Clock, deadline |-> [boot |-> 1, tick |-> 1],
                 outcomes |-> {}, terminalAt |-> Clock, parked |-> FALSE]
InTime(c,d) == c.boot = d.boot /\ c.continuous /\ c.tick < d.tick  \* MUTATION-POINT: inclusive-deadline
Seats == {"Primary", "Secondary"}
Lanes == Seats \cup {"CI"}
Candidate == <<"head", "base", 1>>
Bindings == {Candidate, <<"old", "base", 1>>, <<"head", "old", 1>>, <<"head", "base", 0>>}
EmptyRound == [frozen |-> {}, policy |-> Seats, reports |-> [l \in Lanes |-> None],
               joined |-> FALSE, ops |-> {}, spent |-> 0]

Init ==
  /\ slice \in {"dag", "paths", "host", "decision", "review"}
  /\ writer = IF slice = "paths" THEN "running" ELSE "absent"
  /\ dag = HealthyDag
  /\ host = IF slice = "host" THEN [HealthyHost EXCEPT !.hazards = Hazards,
                    !.causes = Keys, !.sample = "missing"] ELSE HealthyHost
  /\ grant = None /\ diff = {} /\ known = TRUE /\ recoveryOK = TRUE
  /\ question = OpenQuestion /\ round = EmptyRound

\* Git edits can supersede an active grant. Only a subsequent reconciliation
\* copies both authoritative revisions; 0 denotes a missing ref or index row.
DagEvent ==
  /\ slice = "dag" /\ grant = None
  /\ \/ \E t \in DOMAIN Refs : dag' = [dag EXCEPT !.git[t] = 2]
     \/ dag' = [dag EXCEPT !.index = dag.git]
     \/ dag' = [dag EXCEPT !.index["A"] = 0]
     \/ dag' = [dag EXCEPT !.git["A"] = 3]
     \/ dag' = [dag EXCEPT !.git["A"] = 0]
     \/ \E f \in {"Open", "Green", "HumanLanded"} :
          dag' = [dag EXCEPT !.forge = f, !.observedOid = dag.git["A"]]
     \/ \E oid \in 0..3 : dag' = [dag EXCEPT !.baseOid = oid]
  /\ UNCHANGED <<slice, host, grant, diff, known, question, round>>

HostEvent ==
  /\ slice = "host" /\ grant = None
  /\ \/ \E h \in host.hazards : host' = [host EXCEPT !.hazards = @ \ {h}, !.settled = @ \cup {h}]  \* authoritative settlement/reap
     \/ host' = [host EXCEPT !.ack = TRUE, !.hazards = host.hazards]  \* MUTATION-POINT: acknowledge-only
     \/ \E v \in {"fresh", "stale"} : host' = [host EXCEPT !.sample = v]
     \/ \E k \in Keys \ host.causes :
          LET asserted == host.causes \cup {k}  \* MUTATION-POINT: assert-cause
          IN host' = [host EXCEPT !.causes = asserted,
                       !.badCauseUpdate = @ \/ k \notin asserted]
     \/ \E k \in host.causes :
          LET remaining == host.causes \ {k}  \* MUTATION-POINT: clear-one
          IN host' = [host EXCEPT !.causes = remaining,
                       !.badCauseUpdate = @ \/ ~((host.causes \ {k}) \subseteq remaining)]
     \/ /\ host.sample = "fresh"              \* MUTATION-POINT: healthy-cooldown
        /\ host' = [host EXCEPT !.causes = @ \ {<<"Heavy","thermal">>},
                    !.badCauseUpdate = @ \/ (<<"Heavy","thermal">> \in host.causes /\ host.sample # "fresh")]
  /\ UNCHANGED <<slice, dag, grant, diff, known, question, round>>

\* The incumbent holds lib/mod (including while parked). An unresolved scope
\* and an unresolved intent also affect lib/mod, independently of its owner.
Incumbent == IF writer \in {"running", "parked"} THEN {File} ELSE {}
Admit(paths) ==
  /\ slice \in {"dag", "paths", "host"} /\ grant = None
  /\ known                                     \* MUTATION-POINT: recover-first
  /\ dag.index = dag.git                       \* MUTATION-POINT: pinned-index
  /\ 0 \notin {dag.git[t] : t \in DOMAIN Refs}  \* MUTATION-POINT: present-refs
  /\ Acyclic(dag.index)                        \* MUTATION-POINT: acyclic
  /\ dag.forge = "HumanLanded"                 \* MUTATION-POINT: human-landed
  /\ dag.observedOid = dag.git["A"]             \* MUTATION-POINT: landed-revision
  /\ dag.baseOid = dag.observedOid             \* MUTATION-POINT: prerequisite-base
  /\ \A p \in paths, q \in Incumbent : ~Overlap(p,q)  \* MUTATION-POINT: reserve-disjoint
  /\ "ReapUnconfirmed" \notin host.hazards \/ (\A p \in paths : ~Overlap(p,File))  \* MUTATION-POINT: confirmed-reap
  /\ "OutcomeUnknown" \notin host.hazards \/ (\A p \in paths : ~Overlap(p,File))  \* MUTATION-POINT: settled-intent
  /\ host.causes \cap Blocking = {}            \* MUTATION-POINT: all-causes
  /\ host.sample = "fresh"                     \* MUTATION-POINT: fresh-sample
  /\ grant' = [pin |-> dag.index, observed |-> dag, host |-> host, paths |-> paths, recovered |-> known]
  /\ UNCHANGED <<slice, dag, host, diff, known, question, round>>

\* tree is the candidate's broker-observed diff; submitted is the builder's
\* independent claim about non-rename edits, which can omit an entire path.
Broker(tree,submitted) ==
  /\ \E p \in grant.paths : Prefix(p,tree.src)  \* MUTATION-POINT: rename-source
  /\ \E p \in grant.paths : Prefix(p,tree.dst)  \* MUTATION-POINT: rename-destination
  /\ \A f \in tree.edits : \E p \in grant.paths : Prefix(p,f)  \* MUTATION-POINT: tree-edits
  /\ diff' = tree.edits \cup {tree.src,tree.dst}
  /\ UNCHANGED <<slice, dag, host, grant, known, question, round>>

Default(q) == [q EXCEPT !.outcomes = @ \cup {"ExpiredDefaulted"}, !.terminalAt = q.now, !.parked = TRUE]  \* MUTATION-POINT: atomic-park
Decide ==
  /\ slice = "decision"
  /\ \/ /\ question.outcomes = {}              \* MUTATION-POINT: terminal-cas
        /\ question' = IF InTime(question.now, question.deadline)  \* MUTATION-POINT: timely-answer
                       THEN [question EXCEPT !.outcomes = @ \cup {"Answered"}, !.terminalAt = question.now]
                       ELSE Default(question)
     \/ /\ question.outcomes = {}              \* MUTATION-POINT: timer-terminal-cas
        /\ ~InTime(question.now, question.deadline)  \* MUTATION-POINT: timer-due
        /\ question' = Default(question)
     \/ /\ question.now.tick < 2
        /\ question' = [question EXCEPT !.now.tick = @ + 1]
  /\ UNCHANGED <<slice, dag, host, grant, diff, known, round>>

Restart(c) ==
  /\ known' = FALSE
  /\ host' = [host EXCEPT !.sample = "missing",  \* MUTATION-POINT: invalidate-sample
                         !.hazards = host.hazards]  \* MUTATION-POINT: durable-hazards
  /\ LET q == [question EXCEPT !.now = c]
     IN question' = IF q.outcomes = {} /\ (c.boot # q.deadline.boot \/ ~c.continuous)
                    THEN Default(q)            \* MUTATION-POINT: discontinuity-default
                    ELSE q
  /\ round' = round                            \* MUTATION-POINT: restore-round
  /\ UNCHANGED <<slice, dag, grant, diff>>
  /\ recoveryOK' = (recoveryOK /\ ~known' /\ grant' = grant /\ round' = round
         /\ host'.sample = "missing" /\ host'.causes = host.causes
         /\ (question.outcomes # {} => question'.outcomes = question.outcomes))
ObserveAfterRestart ==
  /\ ~known /\ host' = [host EXCEPT !.sample = "fresh"]
  /\ UNCHANGED <<slice, dag, grant, diff, known, question, round, recoveryOK, writer>>
Recover ==
  /\ ~known /\ known' = TRUE
  /\ host.sample = "fresh"                     \* MUTATION-POINT: observe-before-recovery
  /\ recoveryOK' = (recoveryOK /\ host.sample = "fresh")
  /\ UNCHANGED <<slice, dag, host, grant, diff, question, round, writer>>

Reported == {l \in Lanes : round.reports[l] # None}
Review ==
  /\ slice = "review" /\ known
  /\ \/ /\ round.frozen = {} /\ round' = [round EXCEPT !.frozen = round.policy]
     \/ /\ round.frozen # {} /\ round' = [round EXCEPT !.policy = {"Primary"}]
     \/ \E l \in Lanes, b \in Bindings, v \in {"Pass", "Changes", "InfraFault"} :
          /\ round.frozen # {} /\ round.reports[l] = None
          /\ v = "Pass" \/ b = Candidate \/ (v = "Changes" /\ b = <<"head", "base", 0>>)
          /\ round' = [round EXCEPT !.reports[l] = <<v,b>>]
     \/ /\ round.frozen # {}
        /\ round.reports["CI"] # None          \* MUTATION-POINT: draft-ci
        /\ \A l \in round.frozen : round.reports[l] # None  \* MUTATION-POINT: complete-round
        /\ \A l \in Reported : round.reports[l][1] = "Pass"  \* MUTATION-POINT: verdict-pass
        /\ \A l \in Reported : round.reports[l][2] = Candidate  \* MUTATION-POINT: exact-review
        /\ round' = [round EXCEPT !.joined = TRUE]
     \/ \E l \in round.frozen :
          /\ round.reports[l] = <<"Changes",Candidate>>  \* MUTATION-POINT: causal-verdict
          /\ round.ops = {} \/ <<l,Candidate>> \in round.ops  \* MUTATION-POINT: one-rework
          /\ round' = [round EXCEPT !.ops = @ \cup {<<l,Candidate>>},
                    !.spent = IF <<l,Candidate>> \in round.ops THEN @ ELSE @ + 1]  \* MUTATION-POINT: replay-debit
  /\ UNCHANGED <<slice, dag, host, grant, diff, known, question>>

ShiftStep ==
  \/ /\ slice = "dag" /\ grant # None
     /\ dag' = [dag EXCEPT !.git["B"] = 2]
     /\ UNCHANGED <<slice, host, grant, diff, known, question, round>>
  \/ DagEvent \/ HostEvent \/ Decide \/ Review
  \/ \E paths \in {{Sibling}, {Lib}, {File}, {Child}, {Sibling,File}} : Admit(paths)
  \/ /\ slice = "paths" /\ grant # None
     /\ \E tree \in [edits : TreeEdits, src : {File,Child,Sibling,SiblingFile}, dst : {File,Child,Sibling,SiblingFile}] :
          \E submitted \in SUBSET tree.edits : Broker(tree,submitted)
Next ==
  \/ ShiftStep /\ UNCHANGED <<writer, recoveryOK>>
  \/ ObserveAfterRestart \/ Recover
  \/ Restart(question.now) /\ UNCHANGED writer
  \/ /\ slice = "decision" /\ UNCHANGED writer
     /\ \E c \in {IF question.now.boot = 1 THEN [Clock EXCEPT !.boot = 2] ELSE question.now,
                  [question.now EXCEPT !.continuous = FALSE]} : Restart(c)
  \/ writer = "running" /\ writer' = "parked" /\ UNCHANGED <<shift, recoveryOK>>
  \/ writer \in {"running","parked"} /\ writer' = "reaped" /\ UNCHANGED <<shift, recoveryOK>>
Spec == Init /\ [][Next]_vars

DagReadinessSafety == grant # None =>
  /\ \A t \in DOMAIN Refs : grant.pin[t] > 0
  /\ grant.pin = grant.observed.git /\ Acyclic(grant.observed.git)
  /\ grant.observed.forge = "HumanLanded"
  /\ grant.pin["A"] = grant.observed.observedOid /\ grant.pin["A"] = grant.observed.baseOid
WritePathDisjointness == grant # None => \A p \in grant.paths, q \in Incumbent : Tree(p) \cap Tree(q) = {}
AcceptedChangesWithinAuthorizedWriteSet == grant # None => diff \subseteq UNION {Tree(p) : p \in grant.paths}
UnresolvedLaunchHazardSafety ==
  /\ slice = "host" => host.hazards = Hazards \ host.settled
  /\ grant # None /\ grant.host.hazards # {} => (\A p \in grant.paths : Tree(p) \cap Tree(File) = {})
CordonAdmissionSafety == ~host.badCauseUpdate /\ (grant # None => grant.host.causes \cap Blocking = {} /\ grant.host.sample = "fresh")
DecisionDeadlineSafety ==
  /\ question.outcomes = {"Answered"} =>
       /\ question.terminalAt.boot = question.deadline.boot /\ question.terminalAt.continuous
       /\ question.terminalAt.tick < question.deadline.tick
  /\ question.outcomes = {"ExpiredDefaulted"} =>
       question.terminalAt.boot # question.deadline.boot \/ ~question.terminalAt.continuous
         \/ question.terminalAt.tick >= question.deadline.tick
  /\ question.parked = ("ExpiredDefaulted" \in question.outcomes)
  /\ question.outcomes = {} => question.now.boot = question.deadline.boot /\ question.now.continuous
DecisionTerminalOutcomeUnique == Cardinality(question.outcomes) <= 1
DualSeatJoinSafety == round.joined => \A l \in Lanes : round.reports[l] = <<"Pass",Candidate>>
BudgetConservation ==
  /\ round.spent = Cardinality(round.ops) /\ round.spent <= 1
  /\ \A op \in round.ops : op[1] \in round.frozen /\ op[2] = Candidate
                          /\ round.reports[op[1]] = <<"Changes",op[2]>>
RestartRecoverySafety == recoveryOK /\ (grant # None => grant.recovered)
=============================================================================

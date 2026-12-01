//! ShiftSafety invariants at the domain boundary. No runtime, clock or filesystem fixtures.
// Fallible fixture setup uses `?`; assertions are test failures, not domain panics.
#![allow(clippy::panic_in_result_fn)]
mod common;
use common::{candidate, config, oid};
use proptest::prelude::*;
use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU64,
};
use tomte_core::{
    change::{Change, ChangeEvent, LandingObserved},
    evidence::{self, *},
    fence::FenceTable,
    ids::*,
    schedule::*,
    seat_review::{DualSeatReview, ReviewSeatPolicy, RoundStatus, SeatId as Seat, SeatRefusal},
    shift::*,
    task_graph::*,
    write_paths::*,
};
fn err(e: impl std::fmt::Debug) -> String {
    format!("{e:?}")
}
fn path(s: &str) -> Result<RepoPath, String> {
    RepoPath::try_from(s.to_owned()).map_err(err)
}
fn task(s: &str) -> Result<TaskId, String> {
    TaskId::new(s).map_err(err)
}
fn scope(s: &str) -> Result<ScopeId, String> {
    Ok(ScopeId {
        launch: LaunchId::new(s).map_err(err)?,
        generation: Generation(1),
    })
}
fn time(boot: &str, elapsed_ms: u64) -> Result<BootInstant, String> {
    Ok(BootInstant {
        boot_id: BootId::new(boot).map_err(err)?,
        elapsed_ms,
    })
}
fn note() -> Result<Rationale, String> {
    Rationale::new("owner response").map_err(err)
}
fn open() -> Result<Change, String> {
    Change::drafting()
        .apply(&ChangeEvent::PrCreated(candidate()))
        .map_err(err)
}

#[test]
fn malformed_paths_and_either_side_of_a_rename_fail_closed() -> Result<(), String> {
    for s in [
        "", "/src", "src/", "./src", "a/./b", "a/../b", "../b", "a//b", "a\\b", "a\0b",
    ] {
        assert!(path(s).is_err());
        assert!(serde_json::from_value::<RepoPath>(serde_json::Value::from(s)).is_err());
    }
    let link = [path("alias")?].into();
    assert_eq!(
        WritePathSet::new([path("alias/src")?]).check_roots(&link),
        Err(path("alias/src")?)
    );
    let roots = WritePathSet::new([path("src")?]);
    for (a, b) in [("src/x", "src2/x"), ("lib/x", "src/x")] {
        assert!(
            roots
                .check_diff(&[TreeEdit::Renamed {
                    source: path(a)?,
                    destination: path(b)?
                }])
                .is_err()
        );
    }
    let diff = [
        TreeEdit::Changed(path("src/x")?),
        TreeEdit::Changed(path("lib/x")?),
    ];
    assert_eq!(roots.check_diff(&diff), Err(path("lib/x")?));
    assert!(WritePathSet::default().check_diff(&diff).is_ok());
    Ok(())
}

#[test]
fn only_landed_pinned_prerequisites_in_this_base_enter_the_queue() -> Result<(), String> {
    let a = task("a")?;
    let b = task("b")?;
    let c = task("c")?;
    let root = TaskSpec {
        spec_oid: oid(1),
        depends_on: BTreeSet::new(),
        paths: WritePathSet::default(),
        lane: LaneKind::Product,
        seats: ReviewSeatPolicy::Single,
    };
    let git = BTreeMap::from([
        (a.clone(), root.clone()),
        (
            b.clone(),
            TaskSpec {
                depends_on: [a.clone()].into(),
                ..root.clone()
            },
        ),
        (c.clone(), root.clone()),
    ]);
    let mut index = git.clone();
    index.remove(&a);
    assert_eq!(
        TaskGraph::reconcile(git.clone(), &index).err(),
        Some(DagBlock::Unindexed(a.clone()))
    );
    index.insert(
        a.clone(),
        TaskSpec {
            depends_on: [b.clone()].into(),
            ..root
        },
    );
    assert_eq!(
        TaskGraph::reconcile(index.clone(), &index).err(),
        Some(DagBlock::Cycle)
    );
    assert_eq!(
        TaskGraph::reconcile(git.clone(), &index).err(),
        Some(DagBlock::Stale(a.clone()))
    );
    let mut absent = git.clone();
    absent.remove(&a);
    assert_eq!(
        TaskGraph::reconcile(absent.clone(), &absent).err(),
        Some(DagBlock::Missing(a.clone()))
    );
    let graph = TaskGraph::reconcile(git.clone(), &git).map_err(err)?;
    let mut base = BuilderBase {
        repo: candidate().repo,
        target: candidate().target_ref,
        oid: oid(4),
        ancestors: [oid(5)].into(),
        symlinks: BTreeSet::new(),
    };
    let key = (a.clone(), oid(1));
    let mut landings = Landings::from([(key.clone(), ForgeObservation::Human(Box::new(open()?)))]);
    assert_eq!(
        graph.ready(&b, &base, &landings).err(),
        Some(DagBlock::Dependency(a.clone()))
    );
    // B arrives first. It cannot ticket until its landed prerequisite is in the base.
    let eligible = AdmissionView {
        graph: &graph,
        landings: &landings,
        contenders: &[(&b, &base), (&a, &base), (&c, &base)],
    };
    let mut q = ConflictTickets::default();
    let sa = scope("a")?;
    let sc = scope("c")?;
    assert_eq!(q.consider(&b, &eligible, &sc), Err(PathBlock::Ineligible));
    assert_eq!(
        q.consider(&c, &eligible, &sc),
        Err(PathBlock::EarlierTicket(a.clone()))
    );
    let grant = q.consider(&a, &eligible, &sa).map_err(err)?;
    assert_eq!(grant.pins().get(&a), Some(&oid(1)));
    q = serde_json::from_slice(&serde_json::to_vec(&q).map_err(err)?).map_err(err)?;
    let mut permits = ResourcePermitTable::new(1, 1);
    permits.reserve(sa.clone(), BTreeSet::new()).map_err(err)?;
    assert!(!q.release(&sa, &permits));
    assert_eq!(
        q.consider(&c, &eligible, &sc),
        Err(PathBlock::Reserved(a.clone()))
    );
    permits.confirm_gone(&sa).map_err(err)?;
    assert!(q.release(&sa, &permits));
    q.consider(&c, &eligible, &sc).map_err(err)?;
    let landed = open()?
        .apply(&ChangeEvent::LandingObserved(LandingObserved {
            repo: candidate().repo,
            pr_number: candidate().pr_number,
            target_ref: candidate().target_ref,
            merged_pr_head_oid: candidate().pr_head_oid,
            landed_sha: oid(5),
            human_merger: true,
            observed_at: ObservedAt(0),
        }))
        .map_err(err)?;
    landings = Landings::from([(
        (a.clone(), oid(2)),
        ForgeObservation::Human(Box::new(landed.clone())),
    )]);
    assert!(graph.ready(&b, &base, &landings).is_err());
    for unproven in [ForgeObservation::ActorUnknown, ForgeObservation::Automated] {
        landings.insert(key.clone(), unproven);
        assert!(graph.ready(&b, &base, &landings).is_err());
    }
    landings.insert(key, ForgeObservation::Human(Box::new(landed)));
    assert!(graph.ready(&b, &base, &landings).is_ok());
    base.ancestors.clear();
    assert!(graph.ready(&b, &base, &landings).is_err());
    Ok(())
}

#[test]
fn lost_eligibility_without_a_grant_turn_expires_the_ticket_across_restart() -> Result<(), String> {
    let a = task("a")?;
    let b = task("b")?;
    let spec = TaskSpec {
        spec_oid: oid(1),
        depends_on: BTreeSet::new(),
        paths: WritePathSet::default(),
        lane: LaneKind::Product,
        seats: ReviewSeatPolicy::Single,
    };
    let git = BTreeMap::from([(a.clone(), spec.clone()), (b.clone(), spec)]);
    let graph = TaskGraph::reconcile(git.clone(), &git).map_err(err)?;
    let base = BuilderBase {
        repo: candidate().repo,
        target: candidate().target_ref,
        oid: oid(4),
        ancestors: BTreeSet::new(),
        symlinks: BTreeSet::new(),
    };
    let both = AdmissionView {
        graph: &graph,
        landings: &Landings::new(),
        contenders: &[(&a, &base), (&b, &base)],
    };
    let mut q = ConflictTickets::default();
    assert_eq!(
        q.consider(&b, &both, &scope("b")?),
        Err(PathBlock::EarlierTicket(a.clone()))
    );
    q.reconcile_eligible(&AdmissionView {
        contenders: &[(&b, &base)],
        ..both
    });
    let mut restored: ConflictTickets =
        serde_json::from_slice(&serde_json::to_vec(&q).map_err(err)?).map_err(err)?;
    assert_eq!(
        restored.consider(&a, &both, &scope("a")?),
        Err(PathBlock::EarlierTicket(b.clone()))
    );
    restored.consider(&b, &both, &scope("b")?).map_err(err)?;
    Ok(())
}

#[test]
fn delayed_delivery_at_the_assertion_tick_cannot_clear_a_cooldown() -> Result<(), String> {
    let mut host = HostCordon::new(HostId::new("host").map_err(err)?);
    let key = CauseKey::new("thermal").map_err(err)?;
    let assertion = time("boot", 30)?;
    let delivery = time("boot", 40)?;
    host.assert(
        Capability::Heavy,
        key.clone(),
        Cause::Cooldown {
            asserted_at: assertion.clone(),
            not_before: assertion.clone(),
        },
    );
    for (seq, tick) in [(1, 29), (2, 30)] {
        assert!(host.observe(
            HealthySample {
                seq,
                at: time("boot", tick)?
            },
            &delivery
        ));
        assert!(!host.clear(Capability::Heavy, &key, &delivery, 20));
    }
    assert!(host.observe(
        HealthySample {
            seq: 3,
            at: time("boot", 31)?
        },
        &delivery
    ));
    assert!(host.clear(Capability::Heavy, &key, &delivery, 20));
    assert!(!host.clear(Capability::Heavy, &key, &delivery, 20));

    // A delayed assertion arrives after sample 3. Sample 4 has a higher sequence
    // but shares sample 3's collection tick, so it cannot prove recovery either.
    host.assert(
        Capability::Heavy,
        key.clone(),
        Cause::Cooldown {
            asserted_at: assertion.clone(),
            not_before: assertion,
        },
    );
    for (seq, tick, cleared) in [(4, 31, false), (5, 32, true)] {
        assert!(host.observe(
            HealthySample {
                seq,
                at: time("boot", tick)?
            },
            &delivery
        ));
        assert_eq!(host.clear(Capability::Heavy, &key, &delivery, 20), cleared);
    }
    Ok(())
}

#[test]
fn delayed_reassertion_cannot_shorten_an_active_cooldown() -> Result<(), String> {
    let key = CauseKey::new("thermal").map_err(err)?;
    let cap = Capability::Heavy;
    let cooldown = |at, deadline| -> Result<Cause, String> {
        Ok(Cause::Cooldown {
            asserted_at: time("boot", at)?,
            not_before: time("boot", deadline)?,
        })
    };
    let mut host = HostCordon::new(HostId::new("host").map_err(err)?);
    assert!(host.assert(cap, key.clone(), cooldown(30, 60)?));
    assert!(!host.assert(cap, key.clone(), cooldown(10, 20)?));
    for (seq, taken, delivered, cleared) in
        [(1, 25, 35, false), (2, 59, 59, false), (3, 60, 60, true)]
    {
        let now = time("boot", delivered)?;
        assert!(host.observe(
            HealthySample {
                seq,
                at: time("boot", taken)?
            },
            &now
        ));
        assert_eq!(host.clear(cap, &key, &now, 20), cleared);
    }
    // Neither bound can compensate for rolling back the other.
    assert!(host.assert(cap, key.clone(), cooldown(70, 100)?));
    assert!(!host.assert(cap, key.clone(), cooldown(69, 101)?));
    assert!(!host.assert(cap, key.clone(), cooldown(71, 99)?));
    assert!(host.assert(cap, key, cooldown(71, 101)?));
    Ok(())
}

#[test]
fn clear_ack_and_restart_cannot_erase_independent_hazards() -> Result<(), String> {
    let mut host = HostCordon::new(HostId::new("h").map_err(err)?);
    let cap = Capability::Heavy;
    let req = [cap].into();
    let a = CauseKey::new("disk").map_err(err)?;
    let b = CauseKey::new("thermal").map_err(err)?;
    let now = time("boot", 10)?;
    let later = time("boot", 20)?;
    let sample = HealthySample {
        at: now.clone(),
        seq: 1,
    };
    assert!(host.observe(sample.clone(), &now));
    host.assert(Capability::All, a.clone(), Cause::Manual);
    host.assert(
        cap,
        b.clone(),
        Cause::Cooldown {
            asserted_at: now.clone(),
            not_before: later.clone(),
        },
    );
    assert!(host.clear(Capability::All, &a, &now, 100));
    assert_eq!(
        host.check(&req, &now, 100, &[]),
        Err(HostBlock::Active(cap, b.clone()))
    );
    assert!(!host.clear(cap, &b, &later, 100));
    host.invalidate();
    assert!(!host.observe(sample, &later));
    assert_eq!(host.check(&req, &later, 100, &[]), Err(HostBlock::Unknown));
    assert!(host.observe(
        HealthySample {
            at: later.clone(),
            seq: 2
        },
        &later
    ));
    assert!(host.clear(cap, &b, &later, 100));
    assert!(host.check(&req, &later, 100, &[]).is_ok());
    assert_eq!(
        host.check(&req, &time("new", 20)?, 100, &[]),
        Err(HostBlock::Unknown)
    );
    assert_eq!(
        host.check(&req, &time("boot", 121)?, 100, &[]),
        Err(HostBlock::Unknown)
    );
    assert!(host.observe(
        HealthySample {
            at: later.clone(),
            seq: 3
        },
        &later
    ));
    let s = scope("launch")?;
    let mut i = Incident::Open {
        kind: IncidentKind::ReapUnconfirmed(s.clone()),
        severity: Severity::Critical,
    };
    i.apply(IncidentEvent::Acknowledge(note()?)).map_err(err)?;
    let mut permits = ResourcePermitTable::new(1, 1);
    permits.reserve(s.clone(), BTreeSet::new()).map_err(err)?;
    assert_eq!(
        i.apply(IncidentEvent::Resolve {
            resolution: note()?,
            permits: &permits,
            intents: &[]
        }),
        Err(IncidentRefusal::MissingProof)
    );
    assert!(matches!(
        host.check(&req, &later, 100, std::slice::from_ref(&i)),
        Err(HostBlock::Hazard(_))
    ));
    permits.confirm_gone(&s).map_err(err)?;
    i.apply(IncidentEvent::Resolve {
        resolution: note()?,
        permits: &permits,
        intents: &[],
    })
    .map_err(err)?;
    assert!(host.check(&req, &later, 100, &[i]).is_ok());
    Ok(())
}

#[test]
fn an_acknowledged_unknown_intent_needs_settlement_of_the_same_operation() -> Result<(), String> {
    use tomte_core::{
        fence::Admission,
        intent::{IntentEvent, SuccessEvidence},
    };
    let pending = common::intent("push", common::push_target());
    let running = pending
        .apply(&IntentEvent::Dispatch(Admission::Admitted))
        .map_err(err)?;
    let unknown = running.apply(&IntentEvent::TimedOut).map_err(err)?;
    let other = common::intent("different", common::push_target())
        .apply(&IntentEvent::Dispatch(Admission::Admitted))
        .map_err(err)?
        .apply(&IntentEvent::AuthoritativeSuccess(
            SuccessEvidence::PushExitedOk,
        ))
        .map_err(err)?;
    let permits = ResourcePermitTable::new(0, 0);
    let mut incident = Incident::Open {
        severity: Severity::Critical,
        kind: IncidentKind::OutcomeUnknown(pending.op_id().clone()),
    };
    incident
        .apply(IncidentEvent::Acknowledge(note()?))
        .map_err(err)?;
    assert!(incident.unresolved_hazard().is_some());
    let entity = tomte_core::why::Entity::Intent(pending.op_id().clone());
    let why = tomte_core::why::Why::incident(entity.clone(), &incident);
    assert_eq!(why.state, "Acknowledged");
    assert_eq!(
        why.blocked_by.first().map(|n| n.state),
        Some("UnresolvedHazard")
    );
    assert_eq!(
        incident.apply(IncidentEvent::Resolve {
            resolution: note()?,
            permits: &permits,
            intents: &[unknown, other]
        }),
        Err(IncidentRefusal::MissingProof)
    );
    let settled = running
        .apply(&IntentEvent::AuthoritativeSuccess(
            SuccessEvidence::PushExitedOk,
        ))
        .map_err(err)?;
    incident
        .apply(IncidentEvent::Resolve {
            resolution: note()?,
            permits: &permits,
            intents: &[settled],
        })
        .map_err(err)?;
    assert!(incident.unresolved_hazard().is_none());
    assert!(
        tomte_core::why::Why::incident(entity, &incident)
            .wake
            .is_empty()
    );
    Ok(())
}

#[test]
fn full_lane_does_not_win_a_finish_first_turn() -> Result<(), String> {
    let job = |class| {
        Ok::<_, String>(WorkId {
            attempt: AttemptId::new("a").map_err(err)?,
            class,
        })
    };
    let ready = job(WorkClass::Ready)?;
    let fix = job(WorkClass::Rework)?;
    let lanes = BTreeMap::from([
        (ready.clone(), LaneKind::Product),
        (fix.clone(), LaneKind::Maintenance),
    ]);
    let mut ledger = WaitLedger::default();
    for id in lanes.keys() {
        ledger.eligible(id.clone(), ObservedAt(1));
    }
    let mut quota = BTreeMap::from([(LaneKind::Product, 1)]);
    assert_eq!(
        next_in_quota(&mut ledger, ObservedAt(2), NonZeroU64::MIN, &lanes, &quota),
        Some(ready)
    );
    quota.insert(LaneKind::Maintenance, 1);
    assert_eq!(
        next_in_quota(&mut ledger, ObservedAt(2), NonZeroU64::MIN, &lanes, &quota),
        Some(fix)
    );
    Ok(())
}

fn assignment(
    binding: &EvidenceBinding,
    name: &str,
    number: NonZeroU64,
    role: ReviewRole,
) -> Result<ReviewAssignment, String> {
    Ok(ReviewAssignment {
        binding: binding.clone(),
        launch_id: scope(name)?.launch,
        generation: Generation(1),
        role,
        seat: evidence::SeatId(number),
        isolated_workspace: name.into(),
    })
}

#[test]
fn either_seat_can_veto_but_only_its_own_operation_can_spend() -> Result<(), String> {
    let change = open()?;
    let binding = EvidenceBinding::current(&change).ok_or("no open candidate")?;
    let builder = assignment(&binding, "builder", NonZeroU64::MIN, ReviewRole::Builder)?;
    let p = assignment(&binding, "primary", NonZeroU64::MIN, ReviewRole::Reviewer)?;
    let s = assignment(
        &binding,
        "secondary",
        NonZeroU64::new(2).ok_or("seat")?,
        ReviewRole::Reviewer,
    )?;
    let mut fences = FenceTable::at_startup();
    for a in [&p, &s] {
        fences.authorize(&a.launch_id, a.generation).map_err(err)?;
    }
    let report = |a: &ReviewAssignment, v| {
        ReviewObservation {
            assignment: a.clone(),
            verdict: v,
        }
        .compile(
            &ScopeId {
                launch: a.launch_id.clone(),
                generation: a.generation,
            },
            std::slice::from_ref(a),
            &builder,
            &fences,
        )
    };
    let ci_policy = DraftCiPolicy {
        producer: "forge".into(),
        workflow: "ci".into(),
        required_leaves: vec!["test".into()],
    };
    let mut ci = CiLane::new(binding.clone(), ci_policy);
    let missing = ci.clone();
    ci.observe(&DraftCiObservation {
        binding: binding.clone(),
        tested: TestedPair::Direct {
            head: binding.head_oid.clone(),
            base: binding.base_oid.clone(),
        },
        producer: "forge".into(),
        workflow: "ci".into(),
        run_number: Some(NonZeroU64::MIN),
        run_attempt: Some(NonZeroU64::MIN),
        trusted_observer: true,
        leaves: [("test".into(), LeafVerdict::Passed)].into(),
        gate: CiGate::Passed,
    });
    let new_round = || {
        DualSeatReview::admit(&change, ReviewSeatPolicy::Dual, p.clone(), Some(s.clone()))
            .map_err(err)
    };
    let op1 = OpId::new("r1").map_err(err)?;
    let op2 = OpId::new("r2").map_err(err)?;
    let mut wrong_workspace = s.clone();
    wrong_workspace.isolated_workspace = p.isolated_workspace.clone();
    let misplaced = report(&wrong_workspace, ReviewVerdict::Pass);
    assert_eq!(
        misplaced.verdict(),
        EvidenceVerdict::Review(ReviewVerdict::Pass)
    );
    assert_eq!(
        new_round()?.report(Seat::Secondary, op2.clone(), &misplaced),
        Err(SeatRefusal::Untrusted)
    );
    let mut shared = s.clone();
    shared.isolated_workspace = p.isolated_workspace.clone();
    assert!(
        DualSeatReview::admit(&change, ReviewSeatPolicy::Dual, p.clone(), Some(shared)).is_err()
    );
    let mut single =
        DualSeatReview::admit(&change, ReviewSeatPolicy::Single, p.clone(), None).map_err(err)?;
    single
        .report(Seat::Primary, op1.clone(), &report(&p, ReviewVerdict::Pass))
        .map_err(err)?;
    assert_eq!(single.compile_join(&change, &ci), RoundStatus::Passed);
    assert_eq!(
        single.report(
            Seat::Secondary,
            op2.clone(),
            &report(&s, ReviewVerdict::Pass)
        ),
        Err(SeatRefusal::Assignment)
    );
    for vp in [ReviewVerdict::Pass, ReviewVerdict::Findings] {
        for vs in [ReviewVerdict::Pass, ReviewVerdict::Findings] {
            let mut r = new_round()?;
            assert_eq!(
                r.report(Seat::Secondary, op1.clone(), &report(&p, vp)),
                Err(SeatRefusal::Untrusted)
            );
            let first = r
                .report(Seat::Primary, op1.clone(), &report(&p, vp))
                .map_err(err)?;
            assert_ne!(r.compile_join(&change, &ci), RoundStatus::Passed);
            let second = r
                .report(Seat::Secondary, op2.clone(), &report(&s, vs))
                .map_err(err)?;
            for (entry, id, a, v) in [
                (&first, Seat::Primary, &p, vp),
                (&second, Seat::Secondary, &s, vs),
            ] {
                assert_eq!(entry.round_seat, Some(id));
                assert_eq!(entry.binding, binding);
                assert_eq!(entry.verdict, EvidenceVerdict::Review(v));
                assert!(
                    matches!(&entry.source,EvidenceSource::Review{launch_id,generation,seat,isolated_workspace:Some(ws)} if launch_id==&a.launch_id && *generation==a.generation && *seat==a.seat && ws==&a.isolated_workspace)
                );
            }
            check_receipt_round_trip(vec![
                first,
                second,
                ci.current().ok_or("missing CI")?.into(),
            ])?;
            r.report(Seat::Secondary, op2.clone(), &report(&s, vs))
                .map_err(err)?;
            assert_ne!(r.compile_join(&change, &missing), RoundStatus::Passed);
            assert_eq!(
                r.compile_join(&change, &ci) == RoundStatus::Passed,
                vp == ReviewVerdict::Pass && vs == ReviewVerdict::Pass
            );
            assert_eq!(
                r.compile_join(&change, &ci) == RoundStatus::Disagreement,
                vp != vs
            );
            let budget = AttemptBudget::new(3, 2);
            assert_eq!(
                r.debit(&change, Seat::Primary, &op2, &budget),
                Err(SeatRefusal::NoCausalChanges)
            );
            for (seat, op, v) in [(Seat::Primary, &op1, vp), (Seat::Secondary, &op2, vs)] {
                if v == ReviewVerdict::Findings {
                    let spent = r.debit(&change, seat, op, &budget).map_err(err)?;
                    assert_eq!(spent.reworks_used(), 1);
                    assert_eq!(r.debit(&change, seat, op, &spent), Ok(spent.clone()));
                    let other = if seat == Seat::Primary {
                        (Seat::Secondary, &op2)
                    } else {
                        (Seat::Primary, &op1)
                    };
                    assert!(r.debit(&change, other.0, other.1, &spent).is_err());
                } else {
                    assert!(r.debit(&change, seat, op, &budget).is_err());
                }
            }
            let moved = change
                .apply(&ChangeEvent::ForgeObservedBaseMoved {
                    new_base_oid: oid(42),
                })
                .map_err(err)?;
            assert_eq!(r.compile_join(&moved, &ci), RoundStatus::Stale);
            assert_eq!(
                r.debit(&moved, Seat::Primary, &op1, &budget),
                Err(SeatRefusal::Stale)
            );
        }
    }
    let mut r = new_round()?;
    r.infra_fault(Seat::Secondary, op2.clone(), &scope("secondary")?)
        .map_err(err)?;
    assert_eq!(
        r.compile_join(&change, &ci),
        RoundStatus::InfraFault(Seat::Secondary)
    );
    assert_eq!(
        r.report(Seat::Secondary, op2, &report(&s, ReviewVerdict::Pass)),
        Err(SeatRefusal::ConflictingResult)
    );
    Ok(())
}

fn check_receipt_round_trip(evidence: Vec<ReceiptEvidence>) -> Result<(), String> {
    let receipt = OutcomeReceipt {
        task_id: task("a")?,
        spec_oid: oid(1),
        final_state: ReceiptState::Parked,
        pr_number: Some(3),
        head_oid: Some(oid(4)),
        landed_oid: None,
        evidence,
        launches_spent: 2,
        reworks_spent: 1,
        open_decisions: vec![],
        open_incidents: vec!["scope".into()],
        why_summary: "waiting for confirmed reap".into(),
    };
    let wire = serde_json::to_string(&receipt).map_err(err)?;
    assert_eq!(
        serde_json::from_str::<OutcomeReceipt>(&wire).map_err(err)?,
        receipt
    );
    assert!(
        serde_json::from_str::<OutcomeReceipt>(&wire.replace(oid(1).as_str(), &"0".repeat(40)))
            .is_err()
    );
    Ok(())
}

proptest! {
    #![proptest_config(config())]
    #[test]
    fn terminal_decision_and_single_park_survive_late_events(seq in prop::collection::vec((0u8..4,0u64..3,0u8..3),1..25)) {
        let deadline = time("boot",1).map_err(TestCaseError::fail)?;
        let text = note().map_err(TestCaseError::fail)?;
        let mut d = Decision::Open{deadline, default: SafeDefault::ParkAttempt};
        for (clock,tick,event) in seq {
            let now = time(if clock==1 {"other"} else {"boot"},tick).map_err(TestCaseError::fail)?;
            let before = d.clone();
            let e = match event {0=>DecisionEvent::Tick,1=>DecisionEvent::Cancel,_=>DecisionEvent::Answer{choice:text.clone(), rationale:text.clone()}};
            let res = d.apply((clock!=2).then_some(&now),e);
            if !matches!(before,Decision::Open{..}) {
                prop_assert_eq!(res,Err(DecisionRefusal::Terminal)); prop_assert_eq!(&before,&d);
            } else if clock==1 || clock==2 || tick>=1 {
                prop_assert_eq!(res,Ok(Some(SafeDefault::ParkAttempt)));
                prop_assert_eq!(&d,&Decision::ExpiredDefaulted(SafeDefault::ParkAttempt));
            } else if event==0 { prop_assert_eq!(res,Err(DecisionRefusal::NotDue)); }
            else { prop_assert_eq!(res,Ok(None)); }
        }
    }
    #[test]
    fn clearing_one_cause_never_unblocks_another(events in prop::collection::vec((0u8..3,0u8..2,any::<bool>()),1..45)) {
        let mut host=HostCordon::new(HostId::new("h").map_err(|e|TestCaseError::fail(err(e)))?);
        let now=time("boot",0).map_err(TestCaseError::fail)?;
        host.observe(HealthySample{at:now.clone(),seq:1},&now);
        let mut model=BTreeSet::new();
        for (lane,key,set) in events {
            let cap=match lane {0=>Capability::All,1=>Capability::Heavy,_=>Capability::Browser};
            let cause=CauseKey::new(format!("cause-{key}")).map_err(|e|TestCaseError::fail(err(e)))?;
            if set {host.assert(cap,cause,Cause::Manual);model.insert((lane,key));}
            else {host.clear(cap,&cause,&now,0);model.remove(&(lane,key));}
            for (n,c) in [(1,Capability::Heavy),(2,Capability::Browser)] {
                prop_assert_eq!(host.check(&[c].into(),&now,0,&[]).is_ok(),!model.iter().any(|(l,_)|*l==0||*l==n));
            }
        }
    }
    #[test]
    fn component_overlap_is_symmetric_not_a_string_prefix(a in prop::collection::vec(prop_oneof![Just("a"),Just("aa"),Just("b")],0..5), b in prop::collection::vec(prop_oneof![Just("a"),Just("aa"),Just("b")],0..5)) {
        let roots=|v:&[&str]|->Result<WritePathSet,String>{if v.is_empty(){Ok(WritePathSet::default())}else{Ok(WritePathSet::new([path(&v.join("/"))?]))}};
        let x=roots(&a).map_err(TestCaseError::fail)?;
        let y=roots(&b).map_err(TestCaseError::fail)?;
        prop_assert_eq!(x.conflicts(&y),a.starts_with(&b)||b.starts_with(&a));
        prop_assert_eq!(x.conflicts(&y),y.conflicts(&x));
    }
}

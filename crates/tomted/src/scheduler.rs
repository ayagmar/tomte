//! Admission is a writer decision. The observer can update every Change,
//! but only the selected lane may start a successor on this pass.
use crate::{
    Engine, Result,
    daemon::{Daemon, log},
    engine::TaskView,
    ids::now_ms,
    lanes, status,
    store::WaitEvent,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU64,
    sync::Arc,
    thread,
};
use tomte_core::{
    attempt::AttemptState,
    evidence::{EvidenceBinding, ReviewRole},
    ids::{AttemptId, ObservedAt, OpId},
    review::{ReviewRoundState, RoundKind},
    schedule::{ScopeId, WorkClass, WorkId},
};

pub(crate) fn launch_limit(policy: tomte_core::seat_review::ReviewSeatPolicy) -> usize {
    match policy {
        tomte_core::seat_review::ReviewSeatPolicy::Single => 4,
        tomte_core::seat_review::ReviewSeatPolicy::Dual => 6,
    }
}
pub(crate) const REWORK_LIMIT: usize = 1;

pub(crate) const CADENCE: NonZeroU64 = match NonZeroU64::new(1000) {
    Some(n) => n,
    None => NonZeroU64::MIN,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Dispatch {
    Attended,
    Periodic,
}
enum Action {
    Drain,
    Poll(OpId),
    Lane,
    Ready(TaskView),
}

fn select(
    e: &mut Engine,
    lanes_enabled: bool,
    mode: Dispatch,
    broker: bool,
    running: &BTreeSet<AttemptId>,
    readable: &BTreeSet<OpId>,
    now: ObservedAt,
) -> Result<Option<(WorkId, Action)>> {
    let mut work = BTreeMap::new();
    let lanes_enabled = lanes_enabled
        && e.store.shift_dispatch()?
        && (e.store.running_shift()?.is_none()
            || e.host_ready(&BTreeSet::from([tomte_core::schedule::Resource::Heavy]))?);
    let slot = e.lane_slot_available(&[])?;
    let candidates = match e.shift_candidates() {
        Ok(ready) => ready,
        Err(err) => {
            log(&format!("shift admission blocked: {err}"));
            Some(BTreeSet::new())
        }
    };
    let tasks = status::task_reports(e.store())?;
    let landed: BTreeSet<_> = tasks
        .iter()
        .filter(|t| {
            t.attempt
                .as_ref()
                .is_some_and(|a| a.attempt.state() == &AttemptState::Succeeded)
        })
        .map(|t| t.task.spec.task_id.clone())
        .collect();
    for task in tasks {
        let spec = &task.task.spec;
        let ready = lanes_enabled
            && (mode == Dispatch::Attended || candidates.is_some())
            && slot
            && spec.tombstone.is_none()
            && candidates.as_ref().map_or_else(
                || spec.deps.iter().all(|dep| landed.contains(dep)),
                |ready| ready.contains(&spec.task_id),
            );
        let ids = e.store.attempts(&spec.task_id)?;
        if ids.is_empty() && ready {
            let id = crate::ids::new_attempt_id()?;
            e.store.queue_first(
                &id,
                &spec.task_id,
                launch_limit(spec.policy.review_seats),
                now.0,
            )?;
            work.insert(
                WorkId {
                    attempt: id,
                    class: WorkClass::Ready,
                },
                Action::Ready(task.task),
            );
            continue;
        }
        let mut latest = task.attempt;
        for id in ids {
            let r = match latest.take() {
                Some(r) if r.id == id => r,
                _ => status::attempt_report(e.store(), id.clone())?,
            };
            let put = |class| WorkId {
                attempt: id.clone(),
                class,
            };
            if matches!(r.attempt.state(), AttemptState::DrainingLaunch(_)) {
                work.insert(put(WorkClass::Reconcile), Action::Drain);
            } else if broker
                && let Some(i) = r
                    .view()
                    .intents
                    .iter()
                    .find(|i| crate::gitbroker::pollable(i))
            {
                work.insert(put(WorkClass::Reconcile), Action::Poll(i.op_id().clone()));
            }
            let seats = match &r.review_round {
                Some(round) if round.state() == &ReviewRoundState::Open => {
                    e.store.seats(&id, round)?
                }
                _ => Vec::new(),
            };
            let peer = |l: &tomte_core::launch::Launch| {
                seats.iter().any(|s| &s.assignment.launch_id == l.id())
            };
            if !lanes_enabled
                || !slot
                || !r.journaled
                || r.attempt.budget().remaining_launches() == 0
                || !r.launches.iter().all(|l| lanes::reaped(l) || peer(l))
                || !r.view().unresolved_intents().is_empty()
            {
                continue;
            }
            if ready
                && r.launches.is_empty()
                && e.store.scheduler_owned(&id)?
                && r.setup_failed.is_none()
                && !running.contains(&id)
                && r.attempt.state() == &AttemptState::Active
            {
                work.insert(put(WorkClass::Ready), Action::Ready(task.task.clone()));
                continue;
            }
            if !r.submissions.iter().any(|s| {
                s.change.as_ref() == Some(r.view().change)
                    && readable.contains(&s.submission.push_op)
            }) {
                continue;
            }
            let Some(binding) = EvidenceBinding::current(r.view().change) else {
                continue;
            };
            if !matches!(
                r.attempt.state(),
                AttemptState::PreparedForHuman(_) | AttemptState::Active
            ) {
                continue;
            }
            if r.attempt.state() == &AttemptState::Active && r.view().prepared_candidate().is_err()
            {
                continue;
            }
            let scopes: Vec<_> = r
                .launches
                .iter()
                .filter(|l| !peer(l))
                .map(|l| ScopeId {
                    launch: l.id().clone(),
                    generation: l.generation(),
                })
                .collect();
            if !e.lane_slot_available(&scopes)? {
                continue;
            }
            let class = if let Some(round) = &r.review_round {
                if &binding != round.binding() {
                    continue;
                }
                let (class, role) = match round.state() {
                    ReviewRoundState::Open => (
                        match round.kind() {
                            RoundKind::First => WorkClass::RoundOneReview,
                            RoundKind::ScopedRecheck => WorkClass::ScopedRecheck,
                        },
                        ReviewRole::Reviewer,
                    ),
                    ReviewRoundState::ReplacementAdmitted(a)
                        if !r
                            .submissions
                            .iter()
                            .any(|s| s.submission.push_op == a.op_id) =>
                    {
                        (WorkClass::Rework, ReviewRole::Builder)
                    }
                    _ => continue,
                };
                let g = lanes::generation(round, role)?;
                if r.launches.iter().any(|l| l.generation() == g)
                    && !seats.iter().any(|s| {
                        s.result.is_none()
                            && !r.launches.iter().any(|l| l.id() == &s.assignment.launch_id)
                    })
                {
                    continue;
                }
                class
            } else {
                WorkClass::RoundOneReview
            };
            if class == WorkClass::Rework
                && candidates
                    .as_ref()
                    .is_some_and(|ready| !ready.contains(&spec.task_id))
            {
                continue;
            }
            work.insert(put(class), Action::Lane);
        }
    }
    let first = e
        .store
        .schedule_tick(&work.keys().cloned().collect(), running, now, CADENCE)?;
    Ok(first.and_then(|id| work.remove(&id).map(|action| (id, action))))
}

#[derive(Debug, Default)]
pub(crate) struct Scheduler {
    builders: BTreeMap<AttemptId, thread::JoinHandle<()>>,
}
impl Scheduler {
    pub(crate) fn tick(
        &mut self,
        d: &Arc<Daemon>,
        readable: BTreeSet<OpId>,
        mode: Dispatch,
    ) -> Result<Option<WorkId>> {
        self.builders.retain(|_, j| !j.is_finished());
        let running = self.builders.keys().cloned().collect();
        let enabled = d.draft_ci.is_some() && d.runtime.as_ref().and_then(|r| r.pi()).is_some();
        let broker = d.broker.is_some();
        let Some((work, action)) = d.ask(move |e| {
            select(
                e,
                enabled,
                mode,
                broker,
                &running,
                &readable,
                ObservedAt(now_ms()),
            )
        })?
        else {
            return Ok(None);
        };
        let id = work.attempt.clone();
        match action {
            Action::Lane => return Ok(Some(work)),
            Action::Ready(task) => {
                if let Some(runtime) = d.runtime.clone() {
                    let daemon = d.clone();
                    self.builders.insert(
                        id.clone(),
                        thread::spawn(move || {
                            if let Err(err) = daemon.run_builder(&runtime, id, task, &mut |_| {}) {
                                log(&format!("scheduled builder: {err}"));
                            }
                        }),
                    );
                }
            }
            Action::Drain => {
                dispatched(d, work)?;
                return drain(d, id).map(|()| None);
            }
            Action::Poll(op) => {
                dispatched(d, work)?;
                if let Some(b) = &d.broker {
                    b.poll_unknown(&op)?;
                }
                return Ok(None);
            }
        }
        Ok(None)
    }
}
pub(crate) fn stop_owned(d: &Daemon, id: &tomte_core::ids::LaunchId) -> Result<()> {
    let stopped = d
        .sup
        .stop(id)
        .map_err(|e| crate::Error::Admission(e.to_string()))?;
    if !crate::control::StopReportWire::from(&stopped).clean() {
        return Err(crate::Error::Admission(format!("{id}: reap unconfirmed")));
    }
    if matches!(stopped.state, tomte_core::launch::LaunchState::Reaping(_)) {
        d.sup
            .reconcile(id, Default::default())
            .map_err(|e| crate::Error::Admission(e.to_string()))?;
    }
    Ok(())
}
pub(crate) fn drain(d: &Daemon, id: AttemptId) -> Result<()> {
    let key = id.clone();
    let launches = d.ask(move |e| {
        let report = status::attempt_report(e.store(), key)?;
        Ok(e.undrained(&report.launches)?
            .into_iter()
            .map(|l| l.id().clone())
            .collect::<Vec<_>>())
    })?;
    for id in launches {
        stop_owned(d, &id)?;
    }
    d.ask(move |e| e.finish_drain(&id))
}
fn dispatched(d: &Daemon, work: WorkId) -> Result<()> {
    d.ask(move |e| {
        e.store
            .record_wait(&WaitEvent::Dispatched(work, ObservedAt(now_ms())))
            .map(|_| ())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Config, NewTask};
    use tomte_core::{
        attempt::AttemptEvent,
        ids::{Generation, LaunchId},
        launch::Launch,
    };

    /// An undrained attempt remains due indefinitely. Across a restart with a
    /// rolled-back clock it must yield to the waiting, dependency-free task.
    #[test]
    fn interrupted_reconciliation_yields_to_the_same_ready_attempt_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        assert!(
            std::process::Command::new("git")
                .env("HOME", dir.path())
                .args(["init", "-q"])
                .arg(&repo)
                .status()
                .unwrap()
                .success()
        );
        let open = || Engine::open(Config::new(dir.path().join("state"), repo.clone())).unwrap();
        let mut e = open();
        let add = |e: &mut Engine, name: &str, deps: Vec<String>| {
            e.add_task(NewTask {
                title: name.into(),
                body: String::new(),
                acceptance: vec![],
                deps,
                policy: Default::default(),
            })
            .unwrap()
            .task_id
        };
        let draining = add(&mut e, "draining", vec![]);
        let ready = add(&mut e, "ready", vec![]);
        let blocked = add(&mut e, "blocked", vec![ready.clone()]);
        let (a, _) = e.begin_attempt(&draining).unwrap();
        e.store.set_attempt_budget(&a, 3, 1, 1).unwrap();
        let l = Launch::registered(LaunchId::new("hung").unwrap(), a.clone(), Generation(1));
        e.store.register_launch(&l, "hung.scope", "[]", 2).unwrap();
        e.store
            .apply_attempt_event(&a, AttemptEvent::OwnerParked, 3)
            .unwrap();
        let tick = |e: &mut Engine, now| {
            select(
                e,
                true,
                Dispatch::Attended,
                true,
                &BTreeSet::new(),
                &BTreeSet::new(),
                ObservedAt(now),
            )
            .unwrap()
            .unwrap()
            .0
        };
        let first = tick(&mut e, 100);
        assert_eq!(
            first,
            WorkId {
                attempt: a,
                class: WorkClass::Reconcile
            }
        );
        let queued = WorkId {
            attempt: e.store.attempts(&ready).unwrap().pop().unwrap(),
            class: WorkClass::Ready,
        };
        assert!(e.store.attempts(&blocked).unwrap().is_empty());
        e.store
            .record_wait(&WaitEvent::Dispatched(first, ObservedAt(110)))
            .unwrap();
        drop(e);
        let mut e = open();
        e.close_orphan_attempts().unwrap();
        assert_eq!(tick(&mut e, 50), queued);
        assert_eq!(tick(&mut e, 10000), queued);
        assert_eq!(
            e.store.wait_ledger().unwrap().wait_since(&queued),
            Some(ObservedAt(100))
        );
        assert_eq!(e.store.attempts(&ready).unwrap().len(), 1);
        // The builder worker is staging: no second worker may take the turn,
        // but neither a tick nor the loss of that worker can consume its age.
        let staging = BTreeSet::from([queued.attempt.clone()]);
        let next = select(
            &mut e,
            true,
            Dispatch::Attended,
            true,
            &staging,
            &BTreeSet::new(),
            ObservedAt(12000),
        )
        .unwrap()
        .unwrap()
        .0;
        assert_eq!(next.class, WorkClass::Reconcile);
        drop(e);
        let mut e = open();
        e.close_orphan_attempts().unwrap();
        assert_eq!(
            e.store.wait_ledger().unwrap().wait_since(&queued),
            Some(ObservedAt(100))
        );
        assert_eq!(tick(&mut e, 13000), queued);
        let builder = Launch::registered(
            LaunchId::new("builder").unwrap(),
            queued.attempt.clone(),
            Generation(1),
        );
        let mut claims = crate::store::LaunchClaims {
            resources: [tomte_core::schedule::Resource::Heavy].into(),
            capacity: crate::store::PermitCapacity {
                heavy: 0,
                browser: 0,
            },
            artifact_role: Some(ReviewRole::Builder),
        };
        assert!(
            e.store
                .register_launch_with(&builder, "builder.scope", "[]", &claims, 14000)
                .is_err()
        );
        assert_eq!(
            e.store.wait_ledger().unwrap().wait_since(&queued),
            Some(ObservedAt(100))
        );
        claims.capacity.heavy = 1;
        e.store
            .register_launch_with(&builder, "builder.scope", "[]", &claims, 15000)
            .unwrap();
        assert_eq!(e.store.wait_ledger().unwrap().wait_since(&queued), None);
    }
}

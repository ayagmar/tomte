//! What `tomte status`, `tomte why` and `tomte try` report about tasks,
//! Attempts, Launches, submissions and Changes, computed once from the
//! state database and worded once here.
//!
//! The Attempt's state is derived, never stored: the core `Attempt` machine
//! is driven from `Active` against the durable facts (its Launches, its
//! push and PR intents, its Change, a recorded setup failure) with the
//! events those facts imply, in a fixed order ([`derive`]). Each event the
//! machine refuses is skipped. That projection is S1's: an Attempt with a
//! v6 journal (`attempt_events`) reports its journaled state instead, never
//! a projection that ignores its journaled lifecycle and budget.

use serde_json::{Value, json};
use tomte_core::attempt::{Attempt, AttemptEvent, AttemptState, AttemptView, BindingError};
use tomte_core::change::Change;
use tomte_core::ids::AttemptId;
use tomte_core::intent::Intent;
use tomte_core::launch::{FailureReason, Launch, LaunchState};
use tomte_core::review::ReviewRound;

use crate::engine::TaskView;
use crate::error::Result;
use crate::store::{DivergenceRecord, Store, Submission, change_label, state_label};

/// One submission with its intents and Change.
#[derive(Debug, Clone)]
pub struct SubmissionReport {
    /// The submission row.
    pub submission: Submission,
    /// Its push intent.
    pub push: Option<Intent>,
    /// Its PR intent.
    pub pr: Option<Intent>,
    /// Its Change, once the PR was created.
    pub change: Option<Change>,
}

/// One Attempt.
#[derive(Debug, Clone)]
pub struct AttemptReport {
    /// The Attempt id.
    pub id: AttemptId,
    /// Its Launches, oldest first.
    pub launches: Vec<Launch>,
    /// Its submissions, newest first.
    pub submissions: Vec<SubmissionReport>,
    /// The Attempt: journaled for a v6 Attempt, derived for an S1 one.
    pub attempt: Attempt,
    /// Whether `attempt` is the journaled state rather than the S1 projection.
    pub journaled: bool,
    /// Why it ended before its Launch was registered, if it did.
    pub setup_failed: Option<String>,
    /// Its current durable review round, if it has one.
    pub review_round: Option<ReviewRound>,
    details: Details,
    intents: Vec<Intent>,
    change: Change,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
struct Details {
    resume_ack: Option<String>,
    #[serde(skip)]
    join: Option<tomte_core::why::Why>,
    draft_ci: Option<String>,
    independent_review: Option<String>,
    permits: std::collections::BTreeMap<String, Vec<&'static str>>,
    waits: Vec<WaitInfo>,
}
#[derive(Debug, Clone, serde::Serialize)]
struct WaitInfo {
    class: String,
    age_ms: u64,
    position: Option<usize>,
    #[serde(skip)]
    work: tomte_core::schedule::WorkId,
}

impl AttemptReport {
    /// Populate owner-facing diagnostics separately from the guard view. The
    /// latter is also loaded inside write transactions and never reads a clock.
    pub fn enrich(
        &mut self,
        store: &Store,
        policy: Option<&tomte_core::evidence::DraftCiPolicy>,
        now: tomte_core::ids::ObservedAt,
    ) -> Result<()> {
        use tomte_core::{
            evidence::EvidenceRecord,
            schedule::{Resource, ScopeId, rank_finish_first},
        };
        let mut d = Details {
            resume_ack: self.park_ack(store)?,
            ..Details::default()
        };
        let mut ledger = store.wait_ledger()?;
        let queue = rank_finish_first(&mut ledger, now, crate::scheduler::CADENCE);
        let snap = ledger.snapshot();
        for (id, since) in snap.waits.into_iter().filter(|(w, _)| w.attempt == self.id) {
            d.waits.push(WaitInfo {
                class: format!("{:?}", id.class),
                age_ms: snap.high_water.saturating_sub(since.0),
                position: queue.iter().position(|w| w == &id).map(|i| i + 1),
                work: id,
            });
        }
        let table = store.permits(Default::default())?;
        for l in &self.launches {
            if let Some(resources) = table.reservation(&ScopeId {
                launch: l.id().clone(),
                generation: l.generation(),
            }) {
                d.permits.insert(
                    l.id().to_string(),
                    resources
                        .iter()
                        .map(|r| match r {
                            Resource::Heavy => "heavy",
                            Resource::Browser => "browser",
                        })
                        .collect(),
                );
            }
        }
        if let Some(round) = &self.review_round {
            use tomte_core::evidence::{
                DraftCiVerdict, EvidenceStatus, EvidenceVerdict, ReviewVerdict, compile_join,
            };
            let ci = policy
                .map(|p| store.ci_lane(&self.id, round.binding(), p))
                .transpose()?;
            let (review, _) = store.joined_review(&self.id, round, &self.change, ci.as_ref())?;
            let label = |r: &EvidenceRecord| match (r.status(), r.verdict()) {
                (EvidenceStatus::Superseded, v) => {
                    format!("Superseded: {v:?} belongs to an earlier candidate binding")
                }
                (_, EvidenceVerdict::DraftCi(DraftCiVerdict::Unknown)) => {
                    "Unknown: CI did not verify the trusted workflow, tested pair and required jobs"
                        .into()
                }
                (_, EvidenceVerdict::Review(ReviewVerdict::Unknown)) => {
                    "Unknown: review ingestion did not establish an independent verdict".into()
                }
                (_, v) => format!("{v:?}"),
            };
            d.draft_ci = Some(match &ci {
                Some(c) => c
                    .current()
                    .map_or_else(|| "Unknown: no CI observation".into(), label),
                None => "Unknown: no trusted CI policy".into(),
            });
            d.independent_review = Some(
                review
                    .as_ref()
                    .map_or_else(|| "Unknown: no reviewer verdict".into(), label),
            );
            d.join = Some(tomte_core::why::Why::evidence_join(
                round.binding().pr_number,
                compile_join(
                    &self.change,
                    round,
                    ci.as_ref(),
                    review.as_ref(),
                    &self.intents,
                    &table,
                ),
            ));
        }
        self.details = d;
        Ok(())
    }

    /// Exact text required by `attempt resume --ack`.
    pub fn park_ack(&self, store: &Store) -> Result<Option<String>> {
        use tomte_core::attempt::ParkReason;
        let AttemptState::Parked(reason) = self.attempt.state() else {
            return Ok(None);
        };
        if *reason == ParkReason::OwnerParked
            && let Some(note) = store
                .attempt_records(&self.id)?
                .into_iter()
                .rev()
                .find_map(|record| match record {
                    crate::store::AttemptRecord::Lifecycle {
                        event: AttemptEvent::OwnerParked,
                        reason,
                        ..
                    } => Some(reason),
                    _ => None,
                })
                .flatten()
        {
            return Ok(Some(note));
        }
        Ok(Some(format!("{reason:?}")))
    }

    /// The view the Attempt machine judges.
    pub fn view(&self) -> AttemptView<'_> {
        AttemptView {
            review_round: self.review_round.as_ref(),
            launches: &self.launches,
            intents: &self.intents,
            change: &self.change,
        }
    }
}

/// One task.
#[derive(Debug, Clone)]
pub struct TaskReport {
    /// The task.
    pub task: TaskView,
    /// Its latest Attempt.
    pub attempt: Option<AttemptReport>,
}

/// The whole home.
#[derive(Debug, Clone)]
pub struct Report {
    /// Every task, by id.
    pub tasks: Vec<TaskReport>,
    /// Every unresolved intent.
    pub unresolved: Vec<Intent>,
    /// Every divergence record.
    pub divergences: Vec<DivergenceRecord>,
}

/// The report for one task id or `#alias`.
pub fn task_report(store: &Store, task: &str) -> Result<TaskReport> {
    let task = store.task_view(task)?;
    let attempt = match store.attempts(&task.spec.task_id)?.into_iter().next() {
        Some(id) => Some(attempt_report(store, id)?),
        None => None,
    };
    Ok(TaskReport { task, attempt })
}

/// The report for the whole home.
pub fn report(store: &Store) -> Result<Report> {
    Ok(Report {
        tasks: task_reports(store)?,
        unresolved: store.unresolved()?,
        divergences: store.all_divergences()?,
    })
}

pub(crate) fn task_reports(store: &Store) -> Result<Vec<TaskReport>> {
    store
        .task_heads()?
        .into_iter()
        .map(|(id, _)| task_report(store, &id))
        .collect()
}

/// The report for one Attempt.
pub fn attempt_report(store: &Store, id: AttemptId) -> Result<AttemptReport> {
    let mut launches = Vec::new();
    let mut submissions = Vec::new();
    for launch_id in store.attempt_launches(&id)? {
        if let Some(launch) = store.launch(&launch_id)? {
            launches.push(launch);
        }
        for submission in store.submissions(&launch_id)? {
            let push = store.intent(&submission.push_op)?;
            let pr = match &submission.pr_op {
                Some(op) => store.intent(op)?,
                None => None,
            };
            let change = store.change(&submission.push_op)?;
            submissions.push(SubmissionReport {
                submission,
                push,
                pr,
                change,
            });
        }
    }
    let intents: Vec<Intent> = submissions
        .iter()
        .flat_map(|s| s.push.iter().chain(s.pr.iter()).cloned())
        .collect();
    let change = submissions
        .iter()
        .find_map(|s| s.change.clone())
        .unwrap_or_default();
    let journaled = store.journaled_attempt(&id)?;
    let mut report = AttemptReport {
        details: Details::default(),
        journaled: journaled.is_some(),
        attempt: journaled.unwrap_or_else(|| Attempt::new(id.clone())),
        setup_failed: store.setup_failed(&id)?,
        review_round: store.review_round(&id)?,
        id,
        launches,
        submissions,
        intents,
        change,
    };
    if !report.journaled {
        report.attempt = derive(
            report.attempt.clone(),
            &report.view(),
            report.setup_failed.is_some(),
        );
    }
    Ok(report)
}

/// Why this Attempt still owns its task, if it does. A new Attempt on the
/// task is refused while any earlier one may still act or still has a PR,
/// judged on durable facts, not only the derived state: a Launch whose scope
/// is live or never confirmed gone, an unresolved intent, or a PR that is
/// open (its Change not terminal, or created with no Change recorded yet).
pub fn task_hold(report: &AttemptReport) -> Option<String> {
    let view = report.view();
    if let Some(l) = report.launches.iter().find(|l| {
        !l.state().is_terminal() || l.state() == LaunchState::Failed(FailureReason::ReapUnconfirmed)
    }) {
        return Some(format!("launch {} is {}", l.id(), state_label(l.state())));
    }
    if let Some(i) = view.unresolved_intents().first() {
        return Some(format!("intent {} is unresolved", i.op_id()));
    }
    for s in &report.submissions {
        let pr_open = match &s.change {
            Some(change) => !change.state().is_terminal(),
            None => s.pr.as_ref().is_some_and(|i| i.applied_pr().is_some()),
        };
        if pr_open {
            return Some(format!("its PR for {} is open", s.submission.candidate));
        }
    }
    match report.attempt.state() {
        AttemptState::Active
        | AttemptState::DrainingLaunch(_)
        | AttemptState::AwaitingReconciliation
        | AttemptState::PreparedForHuman(_) => {
            Some(format!("it is {}", report.attempt.why(&view).state))
        }
        AttemptState::Parked(_) | AttemptState::Succeeded | AttemptState::Exhausted => None,
    }
}

/// Derives the Attempt from `attempt` (fresh, `Active`) and the durable
/// facts in `view`. S1 budgets one Launch per Attempt, so:
///
/// 1. a Launch whose scope was never confirmed gone raises an incident
///    (`Parked(Incident)` once the Launches are terminal);
/// 2. `IntentAmbiguous`, `CandidateSubmitted`, `IntentsSettled`,
///    `ChangeObserved` (twice) follow the push, the PR and the Change;
/// 3. an Attempt still `Active` whose budget is spent, every Launch terminal
///    (or setup failed before one was registered) with every intent
///    settled and no candidate waiting only for its Change to be recorded,
///    gets `BudgetExhausted`.
pub fn derive(mut attempt: Attempt, view: &AttemptView<'_>, setup_failed: bool) -> Attempt {
    let apply = |attempt: &mut Attempt, event| {
        if let Ok(step) = attempt.apply(event, view) {
            *attempt = step.attempt;
        }
    };
    let unconfirmed = view
        .launches
        .iter()
        .any(|l| l.state() == LaunchState::Failed(FailureReason::ReapUnconfirmed));
    if unconfirmed {
        apply(&mut attempt, AttemptEvent::IncidentRaised);
    }
    for event in [
        AttemptEvent::IntentAmbiguous,
        AttemptEvent::CandidateSubmitted,
        AttemptEvent::IntentsSettled,
        AttemptEvent::ChangeObserved,
        AttemptEvent::ChangeObserved,
    ] {
        apply(&mut attempt, event);
    }
    let spent = if view.launches.is_empty() {
        setup_failed
    } else {
        view.live_launches().is_empty()
    };
    let change_pending = matches!(view.prepared_candidate(), Err(BindingError::ChangeDrafting));
    if attempt.state() == &AttemptState::Active
        && spent
        && view.unresolved_intents().is_empty()
        && !change_pending
    {
        apply(&mut attempt, AttemptEvent::BudgetExhausted);
    }
    attempt
}

fn intent_line(kind: &str, intent: Option<&Intent>) -> String {
    match intent {
        Some(i) => format!("{kind} {}: {}", i.op_id(), i.why().state),
        None => format!("{kind}: not journaled"),
    }
}

fn round_number(r: &ReviewRound) -> u8 {
    match r.kind() {
        tomte_core::review::RoundKind::First => 1,
        tomte_core::review::RoundKind::ScopedRecheck => 2,
    }
}

fn change_text(change: &Change) -> String {
    match change.state().candidate() {
        Some(c) => format!(
            "{} (PR {} in {})",
            change_label(change.state()),
            c.pr_number,
            c.repo
        ),
        None => change_label(change.state()).to_owned(),
    }
}

impl AttemptReport {
    /// The Attempt's lines in `tomte status`.
    pub fn render(&self) -> String {
        let mut out = format!(
            "  attempt {}: {} ({})\n",
            self.id,
            self.attempt.why(&self.view()).state,
            if self.journaled {
                "journaled"
            } else {
                "derived"
            }
        );
        if let Some(round) = &self.review_round {
            out.push_str(&format!(
                "  review epoch {} (round {}): {}\n",
                round.binding().epoch.0,
                round_number(round),
                tomte_core::why::Why::review_round(round).state
            ));
        }
        if self.journaled {
            let b = self.attempt.budget();
            out.push_str(&format!(
                "  budget: {} launches and {} rework rounds remaining\n",
                b.remaining_launches(),
                b.remaining_reworks()
            ));
        }
        let d = &self.details;
        if let Some(ack) = &d.resume_ack {
            out.push_str(&format!("  resume acknowledgement: {ack}\n"));
        }
        if let Some(ci) = &d.draft_ci {
            out.push_str(&format!("  draft CI: {ci}\n"));
        }
        if let Some(review) = &d.independent_review {
            out.push_str(&format!("  independent review: {review}\n"));
        }
        for (id, permits) in &d.permits {
            out.push_str(&format!("  launch {id} permits: {}\n", permits.join(", ")));
        }
        for w in &d.waits {
            let pos = w
                .position
                .map_or_else(|| "not due".into(), |n| n.to_string());
            out.push_str(&format!(
                "  waiting {}: {} ms (queue {pos})\n",
                w.class, w.age_ms
            ));
        }
        if let Some(why) = &self.setup_failed {
            out.push_str(&format!("  setup failed: {why}\n"));
        }
        for launch in &self.launches {
            out.push_str(&format!(
                "  launch {}: {}\n",
                launch.id(),
                state_label(launch.state())
            ));
        }
        for s in &self.submissions {
            out.push_str(&format!(
                "  submission {} -> {}\n",
                s.submission.candidate, s.submission.target_ref
            ));
            out.push_str(&format!("    {}\n", intent_line("push", s.push.as_ref())));
            out.push_str(&format!("    {}\n", intent_line("pr", s.pr.as_ref())));
            if let Some(change) = &s.change {
                out.push_str(&format!("    change: {}\n", change_text(change)));
            }
        }
        out
    }

    /// The `why` trees of the Attempt, its Launches and Changes.
    pub fn explain(&self) -> String {
        let mut out = self.attempt.why(&self.view()).render();
        if let Some(join) = &self.details.join {
            out.push_str(&join.render());
        }
        for w in &self.details.waits {
            out.push_str(&tomte_core::why::Why::finish_first(&w.work).render());
        }
        if let Some(round) = &self.review_round {
            out.push_str(&tomte_core::why::Why::review_round(round).render());
        }
        for launch in &self.launches {
            out.push_str(&launch.why().render());
        }
        for s in &self.submissions {
            for intent in s.push.iter().chain(s.pr.iter()) {
                out.push_str(&intent.why().render());
            }
            if let Some(change) = &s.change {
                out.push_str(&change.why().render());
            }
        }
        out
    }

    /// As JSON.
    pub fn to_json(&self) -> Value {
        json!({
            "attempt": self.id.as_str(),
            "state": self.attempt.why(&self.view()).state,
            "journaled": self.journaled,
            "budget":self.journaled.then(||json!({"launches_remaining":self.attempt.budget().remaining_launches(),"reworks_remaining":self.attempt.budget().remaining_reworks()})),
            "scheduling": self.details,
            "review_round":self.review_round.as_ref().map(|r|json!({"epoch":r.binding().epoch.0,"number":round_number(r),"state":tomte_core::why::Why::review_round(r).state})),
            "setup_failed": self.setup_failed,
            "launches": self.launches.iter().map(|l| json!({
                "launch": l.id().as_str(),
                "state": state_label(l.state()),
            })).collect::<Vec<_>>(),
            "submissions": self.submissions.iter().map(|s| json!({
                "candidate": s.submission.candidate.to_string(),
                "target_ref": s.submission.target_ref.to_string(),
                "push": s.push.as_ref().map(|i| json!({"op": i.op_id().as_str(), "state": i.why().state})),
                "pr": s.pr.as_ref().map(|i| json!({
                    "op": i.op_id().as_str(),
                    "state": i.why().state,
                    "number": i.applied_pr().map(|n| n.0),
                })),
                "change": s.change.as_ref().map(|c| change_label(c.state())),
            })).collect::<Vec<_>>(),
        })
    }
}

impl TaskReport {
    /// The task's lines in `tomte status`.
    pub fn render(&self) -> String {
        let spec = &self.task.spec;
        let alias = self
            .task
            .alias
            .map(|a| format!(" (#{a})"))
            .unwrap_or_default();
        let status = if spec.tombstone.is_some() {
            "tombstoned"
        } else {
            "active"
        };
        let mut out = format!("{}{alias} [{status}] {}\n", spec.task_id, spec.title);
        match &self.attempt {
            Some(attempt) => out.push_str(&attempt.render()),
            None => out.push_str("  no attempt yet\n"),
        }
        out
    }

    /// The `why` trees of the latest Attempt, its Launches and Changes.
    pub fn explain(&self) -> String {
        self.attempt
            .as_ref()
            .map_or_else(String::new, AttemptReport::explain)
    }

    /// As JSON.
    pub fn to_json(&self) -> Value {
        let spec = &self.task.spec;
        json!({
            "task_id": spec.task_id,
            "alias": self.task.alias,
            "title": spec.title,
            "tombstoned": spec.tombstone.is_some(),
            "attempt": self.attempt.as_ref().map(AttemptReport::to_json),
        })
    }
}

/// Class 1/2 display rows. Never serialize task specs, journal notes, paths,
/// evidence payloads or arbitrary owner text across the HTTP boundary.
#[derive(Default, serde::Serialize)]
pub struct Dashboard {
    now: Vec<String>,
    work: Vec<String>,
    waits: Vec<String>,
    why: Vec<String>,
    evidence: Vec<String>,
    budgets: Vec<String>,
    permits: Vec<String>,
}

impl Report {
    /// Read the same scheduling and evidence facts for both status clients.
    pub fn enrich(
        &mut self,
        store: &Store,
        policy: Option<&tomte_core::evidence::DraftCiPolicy>,
    ) -> Result<()> {
        let now = tomte_core::ids::ObservedAt(crate::ids::now_ms());
        for attempt in self.tasks.iter_mut().filter_map(|t| t.attempt.as_mut()) {
            attempt.enrich(store, policy, now)?;
        }
        Ok(())
    }

    /// Read-only subset of the CLI report, grouped by the operator's question.
    pub fn dashboard(&self) -> Dashboard {
        let mut rows = Dashboard::default();
        for task in &self.tasks {
            let name = task
                .task
                .alias
                .map_or_else(|| "Unaliased task".into(), |a| format!("Task #{a}"));
            let Some(a) = &task.attempt else {
                rows.work.push(format!("{name}: no attempt yet"));
                continue;
            };
            let why = a.attempt.why(&a.view());
            rows.work.push(format!("{name}: {}", why.state));
            rows.why
                .push(format!("{name}: {} ({})", why.reason, why.consumer));
            for l in &a.launches {
                if !l.state().is_terminal() {
                    rows.now
                        .push(format!("{name}: {} {}", l.id(), state_label(l.state())));
                }
            }
            for w in &a.details.waits {
                let pos = w
                    .position
                    .map_or_else(|| "not due".into(), |n| n.to_string());
                rows.waits.push(format!(
                    "{name}: {}, {} ms (queue {pos})",
                    w.class, w.age_ms
                ));
            }
            if let Some(join) = &a.details.join {
                rows.why
                    .push(format!("{name}: {}: {}", join.state, join.reason));
            }
            for (lane, verdict) in [
                ("Draft CI", &a.details.draft_ci),
                ("Independent review", &a.details.independent_review),
            ] {
                if let Some(verdict) = verdict {
                    rows.evidence.push(format!("{name}: {lane}: {verdict}"));
                }
            }
            if a.journaled {
                let b = a.attempt.budget();
                rows.budgets.push(format!(
                    "{name}: {} launches and {} rework rounds remaining",
                    b.remaining_launches(),
                    b.remaining_reworks()
                ));
            }
            for (id, permits) in &a.details.permits {
                rows.permits
                    .push(format!("{name}: {id}: {}", permits.join(", ")));
            }
        }
        rows
    }

    /// `tomte status` text, without the daemon line.
    pub fn render(&self) -> String {
        let mut out = String::new();
        if self.tasks.is_empty() {
            out.push_str("no tasks\n");
        }
        for task in &self.tasks {
            out.push_str(&task.render());
        }
        if self.unresolved.is_empty() {
            out.push_str("unresolved intents: none\n");
        } else {
            out.push_str("unresolved intents:\n");
            for intent in &self.unresolved {
                out.push_str(&format!(
                    "  {}: {}; see `tomte why {}`\n",
                    intent.op_id(),
                    intent.why().state,
                    intent.op_id()
                ));
            }
        }
        if self.divergences.is_empty() {
            out.push_str("divergences: none\n");
        } else {
            out.push_str("divergences:\n");
            for d in &self.divergences {
                out.push_str(&format!(
                    "  {} {}: observed {}, expected {} or {}\n",
                    d.op_id,
                    d.ref_name,
                    d.observed.as_deref().unwrap_or("absent"),
                    d.expected_old.as_deref().unwrap_or("absent"),
                    d.expected_new
                ));
            }
        }
        out
    }

    /// As JSON.
    pub fn to_json(&self) -> Value {
        json!({
            "tasks": self.tasks.iter().map(TaskReport::to_json).collect::<Vec<_>>(),
            "unresolved_intents": self.unresolved.iter().map(|i| json!({
                "op": i.op_id().as_str(),
                "state": i.why().state,
            })).collect::<Vec<_>>(),
            "divergences": self.divergences.iter().map(|d| json!({
                "op": d.op_id,
                "ref": d.ref_name,
                "observed": d.observed,
                "expected_old": d.expected_old,
                "expected_new": d.expected_new,
            })).collect::<Vec<_>>(),
        })
    }
}

#[cfg(test)]
mod tests {
    use tomte_core::attempt::ParkReason;
    use tomte_core::fence::Admission;
    use tomte_core::ids::{BranchName, Generation, LaunchId, OpId, RefValue, Remote, Repo};
    use tomte_core::intent::{IntentEvent, IntentTarget};
    use tomte_core::launch::LaunchEvent;

    use super::*;

    fn launch(events: &[LaunchEvent]) -> Launch {
        events.iter().fold(
            Launch::registered(
                LaunchId::new("l-1").unwrap(),
                AttemptId::new("att-1").unwrap(),
                Generation(1),
            ),
            |l, e| l.apply(*e).unwrap().launch,
        )
    }

    fn completed() -> Launch {
        launch(&[
            LaunchEvent::ScopeSpawned,
            LaunchEvent::ProcessExited(1),
            LaunchEvent::ScopeReaped,
            LaunchEvent::ReportConsumed,
        ])
    }

    /// The report `attempt_report` would build from these facts (no
    /// submissions).
    fn report(launches: &[Launch], intents: &[Intent], setup_failed: bool) -> AttemptReport {
        let mut report = AttemptReport {
            details: Default::default(),
            id: AttemptId::new("att-1").unwrap(),
            launches: launches.to_vec(),
            submissions: Vec::new(),
            attempt: Attempt::new(AttemptId::new("att-1").unwrap()),
            journaled: false,
            setup_failed: setup_failed.then(|| "spawn failed".to_owned()),
            review_round: None,
            intents: intents.to_vec(),
            change: Change::drafting(),
        };
        report.attempt = derive(report.attempt.clone(), &report.view(), setup_failed);
        report
    }

    fn derived(launches: &[Launch], intents: &[Intent], setup_failed: bool) -> AttemptState {
        report(launches, intents, setup_failed)
            .attempt
            .state()
            .clone()
    }

    /// Catches an Attempt that ended without a PR staying `Active`, which
    /// would hold its task forever (`begin_attempt` refuses a new one).
    #[test]
    fn spent_attempts_without_a_candidate_are_exhausted() {
        // The Launch failed to register (setup failure).
        assert_eq!(derived(&[], &[], true), AttemptState::Exhausted);
        // The agent exited without submitting.
        assert_eq!(derived(&[completed()], &[], false), AttemptState::Exhausted);
        assert_eq!(task_hold(&report(&[], &[], true)), None);
        assert_eq!(task_hold(&report(&[completed()], &[], false)), None);
    }

    /// Catches an Attempt being released while it may still act: a Launch
    /// running, a Launch not registered yet, or an intent whose outcome is
    /// unknown.
    #[test]
    fn live_or_unresolved_attempts_keep_their_task() {
        let running = launch(&[LaunchEvent::ScopeSpawned]);
        assert_eq!(
            derived(std::slice::from_ref(&running), &[], false),
            AttemptState::Active
        );
        assert!(task_hold(&report(&[running], &[], false)).is_some_and(|w| w.contains("launch")));
        assert_eq!(derived(&[], &[], false), AttemptState::Active);
        assert!(task_hold(&report(&[], &[], false)).is_some());
        let push = IntentTarget::RemotePush {
            remote: Remote::new("origin").unwrap(),
            repo: Repo::new("acme/widgets").unwrap(),
            branch: BranchName::new("tomte/l-1").unwrap(),
            expected_remote_old: RefValue::Absent,
            candidate: tomte_core::ids::Oid::parse(&"c".repeat(40)).unwrap(),
        };
        let timed_out = Intent::new(OpId::new("op-push").unwrap(), push, None)
            .apply(&IntentEvent::Dispatch(Admission::Admitted))
            .unwrap()
            .apply(&IntentEvent::TimedOut)
            .unwrap();
        let unresolved = report(&[completed()], &[timed_out], false);
        assert_eq!(
            unresolved.attempt.state(),
            &AttemptState::AwaitingReconciliation
        );
        assert!(task_hold(&unresolved).is_some_and(|w| w.contains("unresolved")));
    }

    /// Catches a Launch whose scope may still be running (reap unconfirmed)
    /// being reported as an ordinary exhausted Attempt, or its task being
    /// released to a new Attempt that would run beside it.
    #[test]
    fn unconfirmed_reap_parks_the_attempt_as_an_incident() {
        let stuck = launch(&[
            LaunchEvent::ScopeSpawned,
            LaunchEvent::ProgressTimeout,
            LaunchEvent::ReapDeadlineExpired,
        ]);
        assert_eq!(
            stuck.state(),
            LaunchState::Failed(FailureReason::ReapUnconfirmed)
        );
        let parked = report(&[stuck], &[], false);
        assert_eq!(
            parked.attempt.state(),
            &AttemptState::Parked(ParkReason::Incident)
        );
        assert!(task_hold(&parked).is_some_and(|w| w.contains("ReapUnconfirmed")));
    }
}

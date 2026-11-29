//! What `tomte status`, `tomte why` and `tomte try` report about tasks,
//! Attempts, Launches, submissions and Changes, computed once from the
//! state database and worded once here.
//!
//! The Attempt's state is derived, never stored: the core `Attempt` machine
//! is driven from `Active` against the durable facts (its Launches, its
//! push and PR intents, its Change) with the events those facts imply, in a
//! fixed order. Each event the machine refuses is skipped.

use serde_json::{Value, json};
use tomte_core::attempt::{Attempt, AttemptEvent, AttemptView};
use tomte_core::change::{Change, ChangeState};
use tomte_core::ids::AttemptId;
use tomte_core::intent::Intent;
use tomte_core::launch::Launch;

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
    /// The derived Attempt.
    pub attempt: Attempt,
    intents: Vec<Intent>,
    change: Change,
}

impl AttemptReport {
    /// The view the Attempt machine judges.
    pub fn view(&self) -> AttemptView<'_> {
        AttemptView {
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
    let mut tasks = Vec::new();
    for (task_id, _) in store.task_heads()? {
        tasks.push(task_report(store, &task_id)?);
    }
    Ok(Report {
        tasks,
        unresolved: store.unresolved()?,
        divergences: store.all_divergences()?,
    })
}

fn attempt_report(store: &Store, id: AttemptId) -> Result<AttemptReport> {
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
    let mut report = AttemptReport {
        attempt: Attempt::new(id.clone()),
        id,
        launches,
        submissions,
        intents,
        change,
    };
    report.attempt = derive(&report);
    Ok(report)
}

/// The derived Attempt (module docs).
fn derive(report: &AttemptReport) -> Attempt {
    let view = report.view();
    let mut attempt = report.attempt.clone();
    for event in [
        AttemptEvent::IntentAmbiguous,
        AttemptEvent::CandidateSubmitted,
        AttemptEvent::IntentsSettled,
        AttemptEvent::ChangeObserved,
        AttemptEvent::ChangeObserved,
    ] {
        if let Ok(step) = attempt.apply(event, &view) {
            attempt = step.attempt;
        }
    }
    attempt
}

fn intent_line(kind: &str, intent: Option<&Intent>) -> String {
    match intent {
        Some(i) => format!("{kind} {}: {}", i.op_id(), i.why().state),
        None => format!("{kind}: not journaled"),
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
        let Some(attempt) = &self.attempt else {
            out.push_str("  no attempt yet\n");
            return out;
        };
        out.push_str(&format!(
            "  attempt {}: {} (derived)\n",
            attempt.id,
            attempt.attempt.why(&attempt.view()).state
        ));
        for launch in &attempt.launches {
            out.push_str(&format!(
                "  launch {}: {}\n",
                launch.id(),
                state_label(launch.state())
            ));
        }
        for s in &attempt.submissions {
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

    /// The `why` trees of the latest Attempt, its Launches and Changes.
    pub fn explain(&self) -> String {
        let Some(attempt) = &self.attempt else {
            return String::new();
        };
        let mut out = attempt.attempt.why(&attempt.view()).render();
        for launch in &attempt.launches {
            out.push_str(&launch.why().render());
        }
        for s in &attempt.submissions {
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
        let spec = &self.task.spec;
        let attempt = self.attempt.as_ref().map(|a| {
            json!({
                "attempt": a.id.as_str(),
                "state": a.attempt.why(&a.view()).state,
                "launches": a.launches.iter().map(|l| json!({
                    "launch": l.id().as_str(),
                    "state": state_label(l.state()),
                })).collect::<Vec<_>>(),
                "submissions": a.submissions.iter().map(|s| json!({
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
        });
        json!({
            "task_id": spec.task_id,
            "alias": self.task.alias,
            "title": spec.title,
            "tombstoned": spec.tombstone.is_some(),
            "attempt": attempt,
        })
    }

    /// Whether the latest Attempt's Change landed the evaluated candidate.
    pub fn landed(&self) -> bool {
        self.attempt.as_ref().is_some_and(|a| {
            a.submissions.iter().any(|s| {
                s.change.as_ref().is_some_and(|c| {
                    matches!(c.state(), ChangeState::LandedMatchingCandidate { .. })
                })
            })
        })
    }
}

impl Report {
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

//! The Attempt journal (S2-03): the append-only `attempt_events` table.
//!
//! - Budget accounting is event-sourced: limits, then acceptances replayed
//!   through `tomte_core::schedule::AttemptBudget::apply`. Every acceptance
//!   is journaled before the work it pays for, and a replayed acceptance
//!   writes nothing, so a retry never double-counts. The unique
//!   `(attempt_id, acceptance_id)` and `(attempt_id, epoch)` constraints
//!   hold the same rule below the core check.
//! - Lifecycle events are journaled with the state they reached. The store
//!   applies the event through `tomte_core::attempt::Attempt::apply` inside
//!   the writing transaction, against the journaled Attempt and a view read
//!   from the durable facts in that same transaction; callers pass only the
//!   event. A refused event writes nothing. A transition's guards read views
//!   that cannot be replayed later, so the accepted state is stored, and
//!   replay checks each row is an edge the machine has (`reachable`).
//!
//! A v6 Attempt's journal starts with its budget limits, written before its
//! first Launch, so it starts `Active`. Its state is the journaled one,
//! never the S1 projection of `crate::status::derive`; an Attempt without a
//! journal keeps that projection and accepts no journal writes but limits.

use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use tomte_core::attempt::{
    Attempt, AttemptEvent, AttemptState, AttemptStep, BudgetAcceptanceRefusal, DrainTarget,
    ParkReason, PreparedCandidate,
};
use tomte_core::change::CandidateEpoch;
use tomte_core::ids::{AttemptId, BranchName, LaunchId, OpId, PrNumber, Repo};
use tomte_core::schedule::{AttemptBudget, BudgetEvent};

use super::Store;
use super::evidence_records::{id_err, oid_in};
use super::review_rounds::{ParkDto as RoundParkDto, park_in as round_in, park_out as round_out};
use crate::error::{Error, Result};

/// A `u64` key or count as an SQLite integer; refused, never clamped, when
/// it does not fit.
pub(super) fn sql_int(what: &str, value: u64) -> Result<i64> {
    i64::try_from(value).map_err(|_| Error::Invalid(format!("{what} {value} is out of range")))
}

/// An SQLite integer read back as a `u64` key; a negative value is corrupt.
pub(super) fn sql_uint(what: &str, value: i64) -> Result<u64> {
    u64::try_from(value).map_err(|_| Error::Invalid(format!("stored {what} {value} is negative")))
}

/// One journaled Attempt event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttemptRecord {
    /// The Attempt's budget limits. Only ever its first event; an Attempt
    /// without one keeps the S1 budget of `Attempt::new` (Launches counted
    /// outside the budget, no rework).
    BudgetLimits {
        /// Launches the Attempt may start.
        max_launches: usize,
        /// Rework rounds it may admit.
        max_rework_rounds: usize,
    },
    /// A budget acceptance, journaled before the work it pays for.
    Budget(BudgetEvent),
    /// A lifecycle event the core machine accepted, and the state it reached.
    Lifecycle {
        /// Optional acknowledgement text supplied when the owner parked.
        reason: Option<String>,
        /// The accepted event.
        event: AttemptEvent,
        /// The state after it.
        state: AttemptState,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum RecordDto {
    BudgetLimits {
        max_launches: u64,
        max_rework_rounds: u64,
    },
    LaunchAccepted {
        launch_id: String,
    },
    ReworkAccepted {
        epoch: u64,
        op_id: String,
    },
    Lifecycle {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        event: EventDto,
        state: StateDto,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum ParkDto {
    OwnerParked,
    Incident,
    ReconciledNotApplied,
    LandedDifferentHead,
    PrClosedUnmerged,
    HeadMovedExternally,
    OwnerRequestedRework,
    CandidateUnbound,
    ReviewRound { round: RoundParkDto },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum EventDto {
    CandidateSubmitted,
    CandidateReplaced,
    IntentAmbiguous,
    BudgetExhausted,
    OwnerParked,
    ReviewRoundParked { round: RoundParkDto },
    IncidentRaised,
    AllLaunchesTerminal,
    IntentsSettled,
    ChangeObserved,
    OwnerRequestedRework,
    OwnerResumed { reason: ParkDto },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum DrainDto {
    Exhausted,
    Parked { reason: ParkDto },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum StateDto {
    Active,
    DrainingLaunch {
        target: DrainDto,
    },
    AwaitingReconciliation,
    PreparedForHuman {
        candidate: String,
        branch: String,
        repo: String,
        pr: u64,
    },
    Parked {
        reason: ParkDto,
    },
    Succeeded,
    Exhausted,
}

fn park_out(reason: ParkReason) -> ParkDto {
    match reason {
        ParkReason::OwnerParked => ParkDto::OwnerParked,
        ParkReason::Incident => ParkDto::Incident,
        ParkReason::ReconciledNotApplied => ParkDto::ReconciledNotApplied,
        ParkReason::LandedDifferentHead => ParkDto::LandedDifferentHead,
        ParkReason::PrClosedUnmerged => ParkDto::PrClosedUnmerged,
        ParkReason::HeadMovedExternally => ParkDto::HeadMovedExternally,
        ParkReason::OwnerRequestedRework => ParkDto::OwnerRequestedRework,
        ParkReason::CandidateUnbound => ParkDto::CandidateUnbound,
        ParkReason::ReviewRound(r) => ParkDto::ReviewRound {
            round: round_out(r),
        },
    }
}

fn park_in(reason: ParkDto) -> ParkReason {
    match reason {
        ParkDto::OwnerParked => ParkReason::OwnerParked,
        ParkDto::Incident => ParkReason::Incident,
        ParkDto::ReconciledNotApplied => ParkReason::ReconciledNotApplied,
        ParkDto::LandedDifferentHead => ParkReason::LandedDifferentHead,
        ParkDto::PrClosedUnmerged => ParkReason::PrClosedUnmerged,
        ParkDto::HeadMovedExternally => ParkReason::HeadMovedExternally,
        ParkDto::OwnerRequestedRework => ParkReason::OwnerRequestedRework,
        ParkDto::CandidateUnbound => ParkReason::CandidateUnbound,
        ParkDto::ReviewRound { round } => ParkReason::ReviewRound(round_in(round)),
    }
}

fn event_out(event: AttemptEvent) -> EventDto {
    match event {
        AttemptEvent::CandidateSubmitted => EventDto::CandidateSubmitted,
        AttemptEvent::CandidateReplaced => EventDto::CandidateReplaced,
        AttemptEvent::IntentAmbiguous => EventDto::IntentAmbiguous,
        AttemptEvent::BudgetExhausted => EventDto::BudgetExhausted,
        AttemptEvent::OwnerParked => EventDto::OwnerParked,
        AttemptEvent::ReviewRoundParked(r) => EventDto::ReviewRoundParked {
            round: round_out(r),
        },
        AttemptEvent::IncidentRaised => EventDto::IncidentRaised,
        AttemptEvent::AllLaunchesTerminal => EventDto::AllLaunchesTerminal,
        AttemptEvent::IntentsSettled => EventDto::IntentsSettled,
        AttemptEvent::ChangeObserved => EventDto::ChangeObserved,
        AttemptEvent::OwnerRequestedRework => EventDto::OwnerRequestedRework,
        AttemptEvent::OwnerResumed(reason) => EventDto::OwnerResumed {
            reason: park_out(reason),
        },
    }
}

fn event_in(event: EventDto) -> AttemptEvent {
    match event {
        EventDto::CandidateSubmitted => AttemptEvent::CandidateSubmitted,
        EventDto::CandidateReplaced => AttemptEvent::CandidateReplaced,
        EventDto::IntentAmbiguous => AttemptEvent::IntentAmbiguous,
        EventDto::BudgetExhausted => AttemptEvent::BudgetExhausted,
        EventDto::OwnerParked => AttemptEvent::OwnerParked,
        EventDto::ReviewRoundParked { round } => AttemptEvent::ReviewRoundParked(round_in(round)),
        EventDto::IncidentRaised => AttemptEvent::IncidentRaised,
        EventDto::AllLaunchesTerminal => AttemptEvent::AllLaunchesTerminal,
        EventDto::IntentsSettled => AttemptEvent::IntentsSettled,
        EventDto::ChangeObserved => AttemptEvent::ChangeObserved,
        EventDto::OwnerRequestedRework => AttemptEvent::OwnerRequestedRework,
        EventDto::OwnerResumed { reason } => AttemptEvent::OwnerResumed(park_in(reason)),
    }
}

fn state_out(state: &AttemptState) -> StateDto {
    match state {
        AttemptState::Active => StateDto::Active,
        AttemptState::DrainingLaunch(DrainTarget::Exhausted) => StateDto::DrainingLaunch {
            target: DrainDto::Exhausted,
        },
        AttemptState::DrainingLaunch(DrainTarget::Parked(reason)) => StateDto::DrainingLaunch {
            target: DrainDto::Parked {
                reason: park_out(*reason),
            },
        },
        AttemptState::AwaitingReconciliation => StateDto::AwaitingReconciliation,
        AttemptState::PreparedForHuman(c) => StateDto::PreparedForHuman {
            candidate: c.candidate.to_string(),
            branch: c.branch.to_string(),
            repo: c.repo.to_string(),
            pr: c.pr.0,
        },
        AttemptState::Parked(reason) => StateDto::Parked {
            reason: park_out(*reason),
        },
        AttemptState::Succeeded => StateDto::Succeeded,
        AttemptState::Exhausted => StateDto::Exhausted,
    }
}

fn state_in(state: StateDto) -> std::result::Result<AttemptState, String> {
    Ok(match state {
        StateDto::Active => AttemptState::Active,
        StateDto::DrainingLaunch {
            target: DrainDto::Exhausted,
        } => AttemptState::DrainingLaunch(DrainTarget::Exhausted),
        StateDto::DrainingLaunch {
            target: DrainDto::Parked { reason },
        } => AttemptState::DrainingLaunch(DrainTarget::Parked(park_in(reason))),
        StateDto::AwaitingReconciliation => AttemptState::AwaitingReconciliation,
        StateDto::PreparedForHuman {
            candidate,
            branch,
            repo,
            pr,
        } => AttemptState::PreparedForHuman(PreparedCandidate {
            candidate: oid_in(&candidate)?,
            branch: BranchName::new(branch).map_err(id_err)?,
            repo: Repo::new(repo).map_err(id_err)?,
            pr: PrNumber(pr),
        }),
        StateDto::Parked { reason } => AttemptState::Parked(park_in(reason)),
        StateDto::Succeeded => AttemptState::Succeeded,
        StateDto::Exhausted => AttemptState::Exhausted,
    })
}

/// The unique accounting key of a record: its acceptance id and epoch.
fn key(record: &AttemptRecord) -> (Option<String>, Option<u64>) {
    match record {
        AttemptRecord::BudgetLimits { .. } | AttemptRecord::Lifecycle { .. } => (None, None),
        AttemptRecord::Budget(BudgetEvent::LaunchAccepted(id)) => {
            (Some(format!("launch:{id}")), None)
        }
        AttemptRecord::Budget(BudgetEvent::ReworkAccepted(epoch, op)) => {
            (Some(format!("rework:{op}")), Some(epoch.0))
        }
    }
}

fn limit(value: usize) -> Result<u64> {
    let wide = u64::try_from(value)
        .map_err(|_| Error::Invalid(format!("budget limit {value} is out of range")))?;
    sql_int("budget limit", wide)?;
    Ok(wide)
}

fn encode(record: &AttemptRecord) -> Result<String> {
    let dto = match record {
        AttemptRecord::BudgetLimits {
            max_launches,
            max_rework_rounds,
        } => RecordDto::BudgetLimits {
            max_launches: limit(*max_launches)?,
            max_rework_rounds: limit(*max_rework_rounds)?,
        },
        AttemptRecord::Budget(BudgetEvent::LaunchAccepted(id)) => RecordDto::LaunchAccepted {
            launch_id: id.to_string(),
        },
        AttemptRecord::Budget(BudgetEvent::ReworkAccepted(epoch, op)) => {
            RecordDto::ReworkAccepted {
                epoch: epoch.0,
                op_id: op.to_string(),
            }
        }
        AttemptRecord::Lifecycle {
            event,
            state,
            reason,
        } => RecordDto::Lifecycle {
            reason: reason.clone(),
            event: event_out(*event),
            state: state_out(state),
        },
    };
    serde_json::to_string(&dto).map_err(|e| Error::Invalid(format!("attempt event: {e}")))
}

fn decode(json: &str) -> std::result::Result<AttemptRecord, String> {
    let dto: RecordDto = serde_json::from_str(json).map_err(|e| e.to_string())?;
    let size = |v: u64| usize::try_from(v).map_err(|_| format!("limit {v} is out of range"));
    Ok(match dto {
        RecordDto::BudgetLimits {
            max_launches,
            max_rework_rounds,
        } => AttemptRecord::BudgetLimits {
            max_launches: size(max_launches)?,
            max_rework_rounds: size(max_rework_rounds)?,
        },
        RecordDto::LaunchAccepted { launch_id } => AttemptRecord::Budget(
            BudgetEvent::LaunchAccepted(LaunchId::new(launch_id).map_err(id_err)?),
        ),
        RecordDto::ReworkAccepted { epoch, op_id } => AttemptRecord::Budget(
            BudgetEvent::ReworkAccepted(CandidateEpoch(epoch), OpId::new(op_id).map_err(id_err)?),
        ),
        RecordDto::Lifecycle {
            event,
            state,
            reason,
        } => AttemptRecord::Lifecycle {
            reason,
            event: event_in(event),
            state: state_in(state)?,
        },
    })
}

/// Whether `to` is a state the core machine can reach from `from` on
/// `event`, judged on shape alone (`docs/spec/state-machines.md` §3). Replay
/// cannot re-run a transition's guards, whose views are gone, but a journal
/// row no transition produces is corrupt.
fn reachable(from: &AttemptState, event: AttemptEvent, to: &AttemptState) -> bool {
    use AttemptState as S;
    let parked_or_draining = |reason: ParkReason| {
        to == &S::Parked(reason) || to == &S::DrainingLaunch(DrainTarget::Parked(reason))
    };
    match from {
        S::Active => match event {
            AttemptEvent::CandidateSubmitted => matches!(to, S::PreparedForHuman(_)),
            AttemptEvent::IntentAmbiguous => to == &S::AwaitingReconciliation,
            AttemptEvent::BudgetExhausted => {
                to == &S::Exhausted || to == &S::DrainingLaunch(DrainTarget::Exhausted)
            }
            AttemptEvent::OwnerParked => parked_or_draining(ParkReason::OwnerParked),
            AttemptEvent::ReviewRoundParked(r) => parked_or_draining(ParkReason::ReviewRound(r)),
            AttemptEvent::IncidentRaised => parked_or_draining(ParkReason::Incident),
            AttemptEvent::CandidateReplaced
            | AttemptEvent::AllLaunchesTerminal
            | AttemptEvent::IntentsSettled
            | AttemptEvent::ChangeObserved
            | AttemptEvent::OwnerRequestedRework
            | AttemptEvent::OwnerResumed(_) => false,
        },
        S::DrainingLaunch(target) => match event {
            AttemptEvent::OwnerParked => parked_or_draining(ParkReason::OwnerParked),
            AttemptEvent::AllLaunchesTerminal | AttemptEvent::IntentsSettled => match target {
                DrainTarget::Exhausted => to == &S::Exhausted,
                DrainTarget::Parked(reason) => to == &S::Parked(*reason),
            },
            AttemptEvent::IncidentRaised => {
                to == &S::DrainingLaunch(DrainTarget::Parked(ParkReason::Incident))
            }
            AttemptEvent::CandidateSubmitted
            | AttemptEvent::CandidateReplaced
            | AttemptEvent::IntentAmbiguous
            | AttemptEvent::BudgetExhausted
            | AttemptEvent::ReviewRoundParked(_)
            | AttemptEvent::ChangeObserved
            | AttemptEvent::OwnerRequestedRework
            | AttemptEvent::OwnerResumed(_) => false,
        },
        S::AwaitingReconciliation => match event {
            AttemptEvent::OwnerParked => parked_or_draining(ParkReason::OwnerParked),
            AttemptEvent::IntentsSettled
            | AttemptEvent::AllLaunchesTerminal
            | AttemptEvent::ChangeObserved => {
                matches!(to, S::PreparedForHuman(_))
                    || to == &S::Parked(ParkReason::ReconciledNotApplied)
                    || to == &S::Parked(ParkReason::CandidateUnbound)
            }
            AttemptEvent::CandidateSubmitted
            | AttemptEvent::CandidateReplaced
            | AttemptEvent::IntentAmbiguous
            | AttemptEvent::BudgetExhausted
            | AttemptEvent::ReviewRoundParked(_)
            | AttemptEvent::IncidentRaised
            | AttemptEvent::OwnerRequestedRework
            | AttemptEvent::OwnerResumed(_) => false,
        },
        S::PreparedForHuman(bound) => match event {
            AttemptEvent::OwnerParked => parked_or_draining(ParkReason::OwnerParked),
            AttemptEvent::CandidateReplaced => matches!(to, S::PreparedForHuman(next)
                if next.repo == bound.repo && next.pr == bound.pr && next.branch == bound.branch),
            AttemptEvent::ChangeObserved => {
                to == &S::Succeeded
                    || [
                        ParkReason::CandidateUnbound,
                        ParkReason::LandedDifferentHead,
                        ParkReason::PrClosedUnmerged,
                        ParkReason::HeadMovedExternally,
                    ]
                    .iter()
                    .any(|r| to == &S::Parked(*r))
            }
            AttemptEvent::ReviewRoundParked(r) => parked_or_draining(ParkReason::ReviewRound(r)),
            AttemptEvent::OwnerRequestedRework => {
                to == &S::Parked(ParkReason::OwnerRequestedRework)
            }
            AttemptEvent::CandidateSubmitted
            | AttemptEvent::IntentAmbiguous
            | AttemptEvent::BudgetExhausted
            | AttemptEvent::IncidentRaised
            | AttemptEvent::AllLaunchesTerminal
            | AttemptEvent::IntentsSettled
            | AttemptEvent::OwnerResumed(_) => false,
        },
        S::Parked(reason) => event == AttemptEvent::OwnerResumed(*reason) && to == &S::Active,
        S::Succeeded | S::Exhausted => false,
    }
}

/// A journaled Attempt and the length of its journal. Only a v6 Attempt
/// (its first event sets the budget limits) has one; it starts `Active`.
pub(super) struct Journaled {
    /// The budget and state replayed from the journal.
    pub attempt: Attempt,
    /// How many events it has.
    pub seq: u64,
}

/// `attempt` replayed from its journal; `None` for an empty journal.
pub(super) fn load(conn: &Connection, attempt: &AttemptId) -> Result<Option<Journaled>> {
    let corrupt = |detail: String| Error::Invalid(format!("attempt events of {attempt}: {detail}"));
    let mut stmt = conn.prepare(
        "SELECT seq, event, acceptance_id, epoch FROM attempt_events
         WHERE attempt_id = ?1 ORDER BY seq",
    )?;
    let rows = stmt
        .query_map([attempt.as_str()], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<i64>>(3)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let mut current: Option<Attempt> = None;
    let mut count = 0u64;
    for (seq, text, acceptance, epoch) in rows {
        let seq = sql_uint("seq", seq)?;
        let epoch = epoch.map(|e| sql_uint("epoch", e)).transpose()?;
        let expected = count.saturating_add(1);
        if seq != expected {
            return Err(corrupt(format!(
                "event {seq} where {expected} was expected"
            )));
        }
        let record = decode(&text).map_err(|e| corrupt(format!("event {seq}: {e}")))?;
        if key(&record) != (acceptance, epoch) {
            return Err(corrupt(format!(
                "event {seq}: key columns disagree with the event"
            )));
        }
        let next = match (current.take(), record) {
            (
                None,
                AttemptRecord::BudgetLimits {
                    max_launches,
                    max_rework_rounds,
                },
            ) => Attempt::with_budget(
                attempt.clone(),
                AttemptBudget::new(max_launches, max_rework_rounds),
            ),
            (None, _) => return Err(corrupt(format!("event {seq} before the budget limits"))),
            (Some(_), AttemptRecord::BudgetLimits { .. }) => {
                return Err(corrupt(format!("event {seq}: limits set twice")));
            }
            (Some(a), AttemptRecord::Budget(event)) => {
                if a.budget().accepted(&event) {
                    return Err(corrupt(format!("event {seq}: duplicate acceptance")));
                }
                a.accept_budget(&event)
                    .map_err(|r| corrupt(format!("event {seq} refused on replay: {r:?}")))?
            }
            (Some(a), AttemptRecord::Lifecycle { event, state, .. }) => {
                let bound = match &state {
                    AttemptState::PreparedForHuman(c) => c.pr.0 > 0,
                    AttemptState::Active
                    | AttemptState::DrainingLaunch(_)
                    | AttemptState::AwaitingReconciliation
                    | AttemptState::Parked(_)
                    | AttemptState::Succeeded
                    | AttemptState::Exhausted => true,
                };
                if !bound || !reachable(a.state(), event, &state) {
                    return Err(corrupt(format!(
                        "event {seq}: {event:?} cannot reach {state:?} from {:?}",
                        a.state()
                    )));
                }
                Attempt::restore(attempt.clone(), state, a.budget().clone())
            }
        };
        current = Some(next);
        count = seq;
    }
    Ok(current.map(|attempt| Journaled {
        attempt,
        seq: count,
    }))
}

/// [`load`], refusing an Attempt without a journal.
pub(super) fn load_v6(conn: &Connection, attempt: &AttemptId) -> Result<Journaled> {
    load(conn, attempt)?.ok_or_else(|| {
        Error::Admission(format!(
            "attempt {attempt} has no v6 journal (set its budget before its first Launch)"
        ))
    })
}

/// Appends `record` as event `seq + 1` of `attempt`.
pub(super) fn append(
    conn: &Connection,
    attempt: &AttemptId,
    seq: u64,
    record: &AttemptRecord,
    now: u64,
) -> Result<()> {
    let (acceptance, epoch) = key(record);
    conn.execute(
        "INSERT INTO attempt_events (attempt_id, seq, event, acceptance_id, epoch, recorded_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            attempt.as_str(),
            sql_int("seq", seq.saturating_add(1))?,
            encode(record)?,
            acceptance,
            epoch.map(|e| sql_int("epoch", e)).transpose()?,
            sql_int("timestamp", now)?
        ],
    )?;
    if matches!(record, AttemptRecord::Lifecycle {state,..} if state.is_terminal()) {
        conn.execute("UPDATE decisions SET status='cancelled',version=version+1 WHERE attempt_id=?1 AND status='open'",[attempt.as_str()])?;
    }
    Ok(())
}

pub(super) fn refusal(attempt: &AttemptId, refusal: BudgetAcceptanceRefusal) -> Error {
    Error::Admission(format!("budget of attempt {attempt}: {refusal:?}"))
}

impl Store {
    /// Runs `body` in one `BEGIN IMMEDIATE` transaction, so every durable
    /// fact it reads through the Store's own readers is the one its writes
    /// commit against. Commits on `Ok`, rolls back on `Err`. `body` must not
    /// start another transaction.
    pub(super) fn immediate<T>(&mut self, body: impl FnOnce(&Self) -> Result<T>) -> Result<T> {
        self.conn.execute_batch("BEGIN IMMEDIATE")?;
        let result = body(self).and_then(|value| {
            self.conn.execute_batch("COMMIT")?;
            Ok(value)
        });
        if result.is_err() && !self.conn.is_autocommit() {
            self.conn.execute_batch("ROLLBACK")?;
        }
        result
    }

    /// Settle a decided landing, or a first builder that ended without a
    /// candidate. Called inside the transaction recording the last fact.
    pub(super) fn settle_lane_attempt(&self, attempt: &AttemptId, now: u64) -> Result<()> {
        let Some(journaled) = load(&self.conn, attempt)? else {
            let report = crate::status::attempt_report(self, attempt.clone())?;
            return self.after_attempt_transition(attempt, report.attempt.state(), 0);
        };
        if !matches!(
            journaled.attempt.state(),
            AttemptState::Active | AttemptState::PreparedForHuman(_)
        ) {
            return Ok(());
        }
        let report = crate::status::attempt_report(self, attempt.clone())?;
        let view = report.view();
        if view.launches.iter().any(|l| !l.state().is_terminal())
            || view.intents.iter().any(|i| !i.state().is_terminal())
        {
            return Ok(());
        }
        let mut current = journaled.attempt;
        let mut seq = journaled.seq;
        let events: &[AttemptEvent] = if view.change.state().is_terminal() {
            &[
                AttemptEvent::CandidateSubmitted,
                AttemptEvent::ChangeObserved,
            ]
        } else {
            let no_candidate = report.submissions.iter().all(|s| {
                s.push.as_ref().is_some_and(|i| {
                    i.state().outcome() == Some(tomte_core::intent::OwnerDecision::NotApplied)
                })
            });
            if current.state() != &AttemptState::Active
                || report.review_round.is_some()
                || !no_candidate
            {
                return Ok(());
            }
            let staged: bool = self.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM active_launch_artifacts WHERE attempt_id=?1 AND role='builder')",
                [attempt.as_str()], |r| r.get(0),
            )?;
            if !staged && report.setup_failed.is_none() {
                return Ok(());
            }
            if view.launches.iter().any(|l| {
                l.state()
                    == tomte_core::launch::LaunchState::Failed(
                        tomte_core::launch::FailureReason::ReapUnconfirmed,
                    )
            }) {
                &[AttemptEvent::IncidentRaised]
            } else {
                &[AttemptEvent::BudgetExhausted]
            }
        };
        for &event in events {
            if let Ok(step) = current.apply(event, &view)
                && step.attempt.state() != current.state()
            {
                current = step.attempt;
                append(
                    &self.conn,
                    attempt,
                    seq,
                    &AttemptRecord::Lifecycle {
                        event,
                        state: current.state().clone(),
                        reason: None,
                    },
                    now,
                )?;
                self.after_attempt_transition(attempt, current.state(), seq)?;
                seq = seq.saturating_add(1);
            }
        }
        Ok(())
    }

    /// Create the scheduled first attempt and its budget together. Before
    /// registration a crash can safely leave this attempt queued.
    pub(crate) fn queue_first(
        &mut self,
        id: &AttemptId,
        task: &str,
        max_launches: usize,
        now: u64,
    ) -> Result<()> {
        self.immediate(|store| {
            store.conn.execute(
                "INSERT INTO attempts (attempt_id,task_id,created_at,admission) VALUES (?1,?2,?3,'scheduler')",
                rusqlite::params![id.as_str(), task, sql_int("tick", now)?],
            )?;
            append(
                &store.conn,
                id,
                0,
                &AttemptRecord::BudgetLimits {
                    max_launches,
                    max_rework_rounds: crate::scheduler::REWORK_LIMIT,
                },
                now,
            )?;
            super::waits::first_ready(&store.conn,id,tomte_core::ids::ObservedAt(now))
        })
    }

    /// Sets the budget limits of `attempt` as its first journal event,
    /// making it a v6 Attempt that starts `Active`. Only before its first
    /// Launch is registered and before any setup failure, so the journaled
    /// start is the Attempt's real state. Repeating the same limits is a
    /// replay; other limits are refused.
    pub fn set_attempt_budget(
        &mut self,
        attempt: &AttemptId,
        max_launches: usize,
        max_rework_rounds: usize,
        now: u64,
    ) -> Result<Attempt> {
        let record = AttemptRecord::BudgetLimits {
            max_launches,
            max_rework_rounds,
        };
        let json = encode(&record)?;
        self.immediate(|store| {
            if let Some(journaled) = load(&store.conn, attempt)? {
                let first: String = store.conn.query_row(
                    "SELECT event FROM attempt_events WHERE attempt_id = ?1 AND seq = 1",
                    [attempt.as_str()],
                    |r| r.get(0),
                )?;
                return if first == json {
                    Ok(journaled.attempt)
                } else {
                    Err(Error::Admission(format!(
                        "attempt {attempt}: budget already set to other limits"
                    )))
                };
            }
            if !store.attempt_launches(attempt)?.is_empty()
                || store.setup_failed(attempt)?.is_some()
            {
                return Err(Error::Admission(format!(
                    "attempt {attempt} already started; its budget is set only before its first Launch"
                )));
            }
            append(&store.conn, attempt, 0, &record, now)?;
            Ok(Attempt::with_budget(
                attempt.clone(),
                AttemptBudget::new(max_launches, max_rework_rounds),
            ))
        })
    }

    /// The journaled Attempt, or `None` for an Attempt with no journal
    /// (an S1 Attempt, whose state `crate::status::derive` projects).
    pub fn journaled_attempt(&self, attempt: &AttemptId) -> Result<Option<Attempt>> {
        Ok(load(&self.conn, attempt)?.map(|j| j.attempt))
    }

    /// The durable budget of `attempt`. An Attempt without a journal has
    /// the S1 budget of `Attempt::new`.
    pub fn attempt_budget(&self, attempt: &AttemptId) -> Result<AttemptBudget> {
        Ok(match load(&self.conn, attempt)? {
            Some(j) => j.attempt.budget().clone(),
            None => Attempt::new(attempt.clone()).budget().clone(),
        })
    }

    /// Every event of `attempt`, oldest first, after validating the journal.
    pub fn attempt_records(&self, attempt: &AttemptId) -> Result<Vec<AttemptRecord>> {
        load(&self.conn, attempt)?;
        let mut stmt = self
            .conn
            .prepare("SELECT event FROM attempt_events WHERE attempt_id = ?1 ORDER BY seq")?;
        let rows = stmt
            .query_map([attempt.as_str()], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        rows.iter()
            .map(|t| decode(t).map_err(Error::Invalid))
            .collect()
    }

    /// Applies the lifecycle `event` to the journaled Attempt through the
    /// core machine and journals the state it reaches, in one transaction.
    /// The guards read the durable facts as of that transaction: the
    /// Attempt's Launches, push and PR intents, Change and review round
    /// (`crate::status::attempt_report`). Nothing caller-held is trusted, so
    /// a stale view or snapshot cannot authorize a transition. A refused
    /// event writes nothing; an accepted one that keeps the state writes
    /// nothing either. The effects are the caller's to carry out.
    pub fn apply_attempt_event(
        &mut self,
        attempt: &AttemptId,
        event: AttemptEvent,
        now: u64,
    ) -> Result<AttemptStep> {
        self.apply_with_note(attempt, event, None, now)
    }

    pub(crate) fn apply_with_note(
        &mut self,
        attempt: &AttemptId,
        event: AttemptEvent,
        reason: Option<String>,
        now: u64,
    ) -> Result<AttemptStep> {
        self.immediate(|store| store.transition_attempt(attempt, event, reason, now))
    }

    /// Called only inside a writing transaction, including decision default + park.
    pub(super) fn transition_attempt(
        &self,
        attempt: &AttemptId,
        event: AttemptEvent,
        reason: Option<String>,
        now: u64,
    ) -> Result<AttemptStep> {
        let journaled = load_v6(&self.conn, attempt)?;
        let report = crate::status::attempt_report(self, attempt.clone())?;
        let step = journaled
            .attempt
            .apply(event, &report.view())
            .map_err(|refusal| {
                Error::Admission(format!("attempt {attempt}: {event:?} refused: {refusal:?}"))
            })?;
        if step.attempt.state() != journaled.attempt.state() {
            let record = AttemptRecord::Lifecycle {
                event,
                reason,
                state: step.attempt.state().clone(),
            };
            append(&self.conn, attempt, journaled.seq, &record, now)?;
            self.after_attempt_transition(attempt, step.attempt.state(), journaled.seq)?;
            if !matches!(
                step.attempt.state(),
                AttemptState::Active | AttemptState::PreparedForHuman(_)
            ) {
                super::waits::withdraw_attempt(&self.conn, attempt)?;
            }
        }
        Ok(step)
    }

    /// Charges `launch` to the journaled budget of `attempt` before the
    /// Launch is registered, and returns the journaled Attempt after it. A
    /// Launch already charged is acknowledged with the current journaled
    /// Attempt and writes nothing; the acknowledgment is not a second
    /// authorization to register it. Rework is charged only by
    /// `Store::admit_rework`.
    pub fn accept_launch(
        &mut self,
        attempt: &AttemptId,
        launch: &LaunchId,
        now: u64,
    ) -> Result<Attempt> {
        let event = BudgetEvent::LaunchAccepted(launch.clone());
        self.immediate(|store| {
            let journaled = load_v6(&store.conn, attempt)?;
            if journaled.attempt.budget().accepted(&event) {
                return Ok(journaled.attempt);
            }
            let charged = journaled
                .attempt
                .accept_budget(&event)
                .map_err(|r| refusal(attempt, r))?;
            append(
                &store.conn,
                attempt,
                journaled.seq,
                &AttemptRecord::Budget(event),
                now,
            )?;
            Ok(charged)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Frozen rows: a later build must keep reading what this one wrote.
    #[test]
    fn frozen_rows_decode_to_the_same_encoding() {
        let rows = [
            r#"{"kind":"budget_limits","max_launches":8,"max_rework_rounds":2}"#,
            r#"{"kind":"launch_accepted","launch_id":"launch-1"}"#,
            r#"{"kind":"rework_accepted","epoch":1,"op_id":"op-1"}"#,
            r#"{"kind":"lifecycle","event":{"kind":"candidate_submitted"},"state":{"kind":"prepared_for_human","candidate":"c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0","branch":"tomte/tm-01","repo":"owner/repo","pr":7}}"#,
            r#"{"kind":"lifecycle","event":{"kind":"review_round_parked","round":"stale_admission"},"state":{"kind":"draining_launch","target":{"kind":"parked","reason":{"kind":"review_round","round":"stale_admission"}}}}"#,
            r#"{"kind":"lifecycle","event":{"kind":"owner_resumed","reason":{"kind":"owner_parked"}},"state":{"kind":"active"}}"#,
        ];
        for row in rows {
            assert_eq!(encode(&decode(row).unwrap()).unwrap(), row);
        }
    }

    #[test]
    fn limits_that_do_not_fit_sqlite_are_refused_not_clamped() {
        let record = AttemptRecord::BudgetLimits {
            max_launches: usize::MAX,
            max_rework_rounds: 1,
        };
        assert!(encode(&record).is_err());
    }
}

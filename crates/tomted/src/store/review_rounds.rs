//! Review rounds (S2-03): one durable `ReviewRound` row per Attempt and
//! candidate epoch, the latest epoch being the current round. Rows of older
//! epochs stay as history and never change again.
//!
//! Callers never hand the store a round. Each write runs the core
//! transition inside one `BEGIN IMMEDIATE` transaction against the stored
//! current round and the durable facts read there (journaled Attempt,
//! Launches, intents, Change, CI projection, review evidence); the caller
//! names the event and supplies only what the store does not own (the
//! supervisor's permit and fence tables, the CI policy). The successor is
//! then written by compare-and-set from the stored record. Rework admission
//! stores the round and journals its budget charge in the same transaction,
//! before anything is dispatched (`docs/spec/state-machines.md` §5).

use rusqlite::{Connection, OptionalExtension as _, params};
use serde::{Deserialize, Serialize};
use tomte_core::attempt::BudgetAcceptanceRefusal;
use tomte_core::evidence::{DraftCiPolicy, EvidenceBinding, ReworkCause, compile_join};
use tomte_core::fence::FenceTable;
use tomte_core::ids::{AttemptId, BranchName, Generation, LaunchId, OpId};
use tomte_core::intent::Intent;
use tomte_core::review::{
    ReplacementAdmission, ReviewRound, ReviewRoundState, ReworkView, RiskPolicy, RoundEvent,
    RoundKind, RoundParkReason, RoundRefusal,
};
use tomte_core::schedule::{BudgetEvent, ScopeId};

use super::Store;
use super::attempt_events::{
    AttemptRecord, append, load as load_journal, load_v6, refusal, sql_int, sql_uint,
};
use super::evidence_records::{
    BindingDto, binding_in, binding_out, ci_projection, current_review, id_err, oid_in,
};
use super::recording::guard_structured;
use crate::error::{Error, Result};

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum PolicyDto {
    LowRiskPolicyMatched,
    Standard,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum KindDto {
    First,
    ScopedRecheck,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ParkDto {
    RoundBudgetExhausted,
    ScopeExpanded,
    VetoedPathTouched,
    ReplacementRejected,
    ReplacementOwnerResolved,
    BuilderWithoutPush,
    ReviewerWithoutVerdict,
    ReplacementSuperseded,
    StaleAdmission,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ScopeDto {
    launch_id: String,
    generation: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum StateDto {
    Open,
    ReplacementAdmitted {
        op_id: String,
        expected_remote_old: String,
        branch: String,
        obsolete: Vec<ScopeDto>,
    },
    Passed,
    Parked {
        reason: ParkDto,
    },
}

/// The admission's binding is the round's (`ReviewRound::restore` checks).
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RoundDto {
    binding: BindingDto,
    policy: PolicyDto,
    kind: KindDto,
    state: StateDto,
}

/// The `review_rounds.state` label.
fn label(state: &ReviewRoundState) -> &'static str {
    match state {
        ReviewRoundState::Open => "open",
        ReviewRoundState::ReplacementAdmitted(_) => "replacement_admitted",
        ReviewRoundState::Passed => "passed",
        ReviewRoundState::Parked(_) => "parked",
    }
}

pub(super) fn park_out(reason: RoundParkReason) -> ParkDto {
    match reason {
        RoundParkReason::RoundBudgetExhausted => ParkDto::RoundBudgetExhausted,
        RoundParkReason::ScopeExpanded => ParkDto::ScopeExpanded,
        RoundParkReason::VetoedPathTouched => ParkDto::VetoedPathTouched,
        RoundParkReason::ReplacementRejected => ParkDto::ReplacementRejected,
        RoundParkReason::ReplacementOwnerResolved => ParkDto::ReplacementOwnerResolved,
        RoundParkReason::BuilderWithoutPush => ParkDto::BuilderWithoutPush,
        RoundParkReason::ReviewerWithoutVerdict => ParkDto::ReviewerWithoutVerdict,
        RoundParkReason::ReplacementSuperseded => ParkDto::ReplacementSuperseded,
        RoundParkReason::StaleAdmission => ParkDto::StaleAdmission,
    }
}

pub(super) fn park_in(reason: ParkDto) -> RoundParkReason {
    match reason {
        ParkDto::RoundBudgetExhausted => RoundParkReason::RoundBudgetExhausted,
        ParkDto::ScopeExpanded => RoundParkReason::ScopeExpanded,
        ParkDto::VetoedPathTouched => RoundParkReason::VetoedPathTouched,
        ParkDto::ReplacementRejected => RoundParkReason::ReplacementRejected,
        ParkDto::ReplacementOwnerResolved => RoundParkReason::ReplacementOwnerResolved,
        ParkDto::BuilderWithoutPush => RoundParkReason::BuilderWithoutPush,
        ParkDto::ReviewerWithoutVerdict => RoundParkReason::ReviewerWithoutVerdict,
        ParkDto::ReplacementSuperseded => RoundParkReason::ReplacementSuperseded,
        ParkDto::StaleAdmission => RoundParkReason::StaleAdmission,
    }
}

fn encode(round: &ReviewRound) -> Result<String> {
    let state = match round.state() {
        ReviewRoundState::Open => StateDto::Open,
        ReviewRoundState::ReplacementAdmitted(a) => StateDto::ReplacementAdmitted {
            op_id: a.op_id.to_string(),
            expected_remote_old: a.expected_remote_old.to_string(),
            branch: a.branch.to_string(),
            obsolete: a
                .obsolete()
                .iter()
                .map(|s| ScopeDto {
                    launch_id: s.launch.to_string(),
                    generation: s.generation.0,
                })
                .collect(),
        },
        ReviewRoundState::Passed => StateDto::Passed,
        ReviewRoundState::Parked(reason) => StateDto::Parked {
            reason: park_out(*reason),
        },
    };
    let dto = RoundDto {
        binding: binding_out(round.binding()),
        policy: match round.policy() {
            RiskPolicy::LowRiskPolicyMatched => PolicyDto::LowRiskPolicyMatched,
            RiskPolicy::Standard => PolicyDto::Standard,
        },
        kind: match round.kind() {
            RoundKind::First => KindDto::First,
            RoundKind::ScopedRecheck => KindDto::ScopedRecheck,
        },
        state,
    };
    let json =
        serde_json::to_string(&dto).map_err(|e| Error::Invalid(format!("review round: {e}")))?;
    guard_structured("review round", &json)?;
    Ok(json)
}

pub(super) fn decode(json: &str) -> std::result::Result<ReviewRound, String> {
    let dto: RoundDto = serde_json::from_str(json).map_err(|e| e.to_string())?;
    let binding = binding_in(dto.binding)?;
    let state = match dto.state {
        StateDto::Open => ReviewRoundState::Open,
        StateDto::ReplacementAdmitted {
            op_id,
            expected_remote_old,
            branch,
            obsolete,
        } => ReviewRoundState::ReplacementAdmitted(ReplacementAdmission::restore(
            OpId::new(op_id).map_err(id_err)?,
            oid_in(&expected_remote_old)?,
            BranchName::new(branch).map_err(id_err)?,
            binding.clone(),
            obsolete
                .into_iter()
                .map(|s| {
                    Ok(ScopeId {
                        launch: LaunchId::new(s.launch_id).map_err(id_err)?,
                        generation: Generation(s.generation),
                    })
                })
                .collect::<std::result::Result<_, String>>()?,
        )),
        StateDto::Passed => ReviewRoundState::Passed,
        StateDto::Parked { reason } => ReviewRoundState::Parked(park_in(reason)),
    };
    let policy = match dto.policy {
        PolicyDto::LowRiskPolicyMatched => RiskPolicy::LowRiskPolicyMatched,
        PolicyDto::Standard => RiskPolicy::Standard,
    };
    let kind = match dto.kind {
        KindDto::First => RoundKind::First,
        KindDto::ScopedRecheck => RoundKind::ScopedRecheck,
    };
    ReviewRound::restore(binding, policy, kind, state)
        .ok_or_else(|| "no transition produces this round".to_owned())
}

/// The current (latest epoch) round of `attempt`, validated: the record
/// decodes to a reachable round, its epoch and state columns agree with it,
/// and an admitted replacement has its rework charge in the Attempt journal.
/// Also returns the stored record text the next compare-and-set matches.
fn load(conn: &Connection, attempt: &AttemptId) -> Result<Option<(ReviewRound, String)>> {
    let row = conn
        .query_row(
            "SELECT epoch, state, record FROM review_rounds WHERE attempt_id = ?1
             ORDER BY epoch DESC LIMIT 1",
            [attempt.as_str()],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            },
        )
        .optional()?;
    let Some((epoch, state, record)) = row else {
        return Ok(None);
    };
    let epoch = sql_uint("epoch", epoch)?;
    let corrupt = |detail: &str| {
        Error::Invalid(format!(
            "review round of {attempt} at epoch {epoch}: {detail}"
        ))
    };
    let round = decode(&record).map_err(|e| corrupt(&e))?;
    if round.binding().epoch.0 != epoch {
        return Err(corrupt("epoch column disagrees with the round"));
    }
    if label(round.state()) != state {
        return Err(corrupt("state column disagrees with the round"));
    }
    if let ReviewRoundState::ReplacementAdmitted(a) = round.state() {
        let charged = load_journal(conn, attempt)?.is_some_and(|j| {
            j.attempt.budget().accepted(&BudgetEvent::ReworkAccepted(
                round.binding().epoch,
                a.op_id.clone(),
            ))
        });
        if !charged {
            return Err(corrupt("admitted replacement has no rework charge"));
        }
    }
    Ok(Some((round, record)))
}

/// Stores `after`, the core successor of the stored current round `before`
/// (`record` is its stored text): a compare-and-set of the row at the same
/// epoch, or a new row at a later one, leaving the old row as history.
fn persist(
    conn: &Connection,
    attempt: &AttemptId,
    before: &ReviewRound,
    record: &str,
    after: &ReviewRound,
) -> Result<()> {
    if before == after {
        return Ok(());
    }
    let (from, to) = (before.binding().epoch, after.binding().epoch);
    if to > from {
        return insert(conn, attempt, after);
    }
    let changed = conn.execute(
        "UPDATE review_rounds SET state = ?3, record = ?4
         WHERE attempt_id = ?1 AND epoch = ?2 AND state = ?5 AND record = ?6
           AND NOT EXISTS (SELECT 1 FROM review_rounds later
                           WHERE later.attempt_id = ?1 AND later.epoch > ?2)",
        params![
            attempt.as_str(),
            sql_int("epoch", from.0)?,
            label(after.state()),
            encode(after)?,
            label(before.state()),
            record
        ],
    )?;
    if to == from && changed == 1 {
        Ok(())
    } else {
        Err(Error::Invalid(format!(
            "review round of attempt {attempt}: stored round moved from epoch {} to {} under its transaction",
            from.0, to.0
        )))
    }
}

fn insert(conn: &Connection, attempt: &AttemptId, round: &ReviewRound) -> Result<()> {
    conn.execute(
        "INSERT INTO review_rounds (attempt_id, epoch, state, record) VALUES (?1, ?2, ?3, ?4)",
        params![
            attempt.as_str(),
            sql_int("epoch", round.binding().epoch.0)?,
            label(round.state()),
            encode(round)?
        ],
    )?;
    super::seats::freeze(conn, attempt, round)
}

/// A round event, named by the caller; its inputs are read from the store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoundInput<'a> {
    /// The join passed: the stored CI projection under this policy and the
    /// latest stored review, both on the current binding.
    JoinPassed(&'a DraftCiPolicy),
    /// The admitted replacement push settled as not applied.
    ReplacementRejected,
    /// The owner resolved the admitted replacement push.
    ReplacementOwnerResolved,
    LaneEndedWithoutOutput(tomte_core::evidence::ReviewRole),
    ReplacementSuperseded {
        tip: &'a tomte_core::ids::RefValue,
        original: &'a OpId,
        op: &'a OpId,
        now: u64,
    },
    /// The Change's base moved.
    BaseMoved,
}

/// The durable facts a round transition reads, as of one transaction.
struct Facts {
    report: crate::status::AttemptReport,
    round: ReviewRound,
    record: String,
}

fn facts(store: &Store, attempt: &AttemptId) -> Result<Facts> {
    load_v6(&store.conn, attempt)?;
    let report = crate::status::attempt_report(store, attempt.clone())?;
    let (round, record) = load(&store.conn, attempt)?
        .ok_or_else(|| Error::NotFound(format!("review round of attempt {attempt}")))?;
    Ok(Facts {
        report,
        round,
        record,
    })
}

fn refused(attempt: &AttemptId, refusal: &RoundRefusal) -> Error {
    Error::Admission(format!("review round of attempt {attempt}: {refusal:?}"))
}

impl Store {
    /// The current review round of `attempt`, validated, if it has one.
    pub fn review_round(&self, attempt: &AttemptId) -> Result<Option<ReviewRound>> {
        Ok(load(&self.conn, attempt)?.map(|(round, _)| round))
    }

    pub(crate) fn rework_cause(
        &self,
        attempt: &AttemptId,
        epoch: tomte_core::change::CandidateEpoch,
    ) -> Result<ReworkCause> {
        let reason: Option<String> = self.conn.query_row(
            "SELECT rework_cause FROM review_rounds WHERE attempt_id=?1 AND epoch=?2",
            params![attempt.as_str(), sql_int("epoch", epoch.0)?],
            |row| row.get(0),
        )?;
        match reason.as_deref() {
            Some("required_leaf") => Ok(ReworkCause::RequiredLeaf),
            Some("workflow_gate") => Ok(ReworkCause::WorkflowGate),
            Some("review_findings") => Ok(ReworkCause::ReviewFindings),
            _ => Err(Error::Admission(
                "replacement has no recorded failure route".into(),
            )),
        }
    }

    /// Starts the review of a v6 Attempt: the first round on its stored
    /// Change's current binding. Refused once the Attempt has a round (the
    /// stored round is replayed, never constructed again) and while its
    /// Change has no open candidate.
    pub fn start_review_round(
        &mut self,
        attempt: &AttemptId,
        policy: RiskPolicy,
    ) -> Result<ReviewRound> {
        self.immediate(|store| {
            load_v6(&store.conn, attempt)?;
            if load(&store.conn, attempt)?.is_some() {
                return Err(Error::Admission(format!(
                    "attempt {attempt} already has a review round; replay it"
                )));
            }
            let report = crate::status::attempt_report(store, attempt.clone())?;
            let round = ReviewRound::first(report.view().change, policy).ok_or_else(|| {
                Error::Admission(format!(
                    "attempt {attempt}: its Change has no open candidate"
                ))
            })?;
            insert(&store.conn, attempt, &round)?;
            Ok(round)
        })
    }

    /// Finish an admitted push without a Git/SQLite transaction. All three local
    /// journals move together, including after a crash following the remote CAS.
    pub fn finish_replacement(
        &mut self,
        attempt: &AttemptId,
        original: &OpId,
        scope: tomte_core::review::ScopeAssessment,
        now: u64,
    ) -> Result<ReviewRound> {
        use tomte_core::{
            attempt::AttemptEvent,
            change::ChangeEvent,
            launch::{FailureReason, LaunchState},
        };
        self.immediate(|store| {
            let Facts {
                report,
                round,
                record,
            } = facts(store, attempt)?;
            let ReviewRoundState::ReplacementAdmitted(admission) = round.state() else {
                return Err(refused(attempt, &RoundRefusal::Closed));
            };
            let view = report.view();
            if view.intents.iter().any(|i| !i.state().is_terminal())
                || view.launches.iter().any(|l| {
                    !l.state().is_terminal()
                        || l.state() == LaunchState::Failed(FailureReason::ReapUnconfirmed)
                })
            {
                return Err(refused(attempt, &RoundRefusal::ObsoleteNotDrained));
            }
            let change = report
                .submissions
                .iter()
                .find(|s| &s.submission.push_op == original)
                .and_then(|s| s.change.as_ref())
                .filter(|c| *c == view.change)
                .ok_or_else(|| refused(attempt, &RoundRefusal::StaleCandidate))?;
            let mut candidate = change
                .state()
                .candidate()
                .cloned()
                .ok_or_else(|| refused(attempt, &RoundRefusal::StaleCandidate))?;
            let submission = report
                .submissions
                .iter()
                .find(|s| s.submission.push_op == admission.op_id)
                .ok_or_else(|| refused(attempt, &RoundRefusal::WrongOperation))?;
            let push = submission
                .push
                .as_ref()
                .ok_or_else(|| refused(attempt, &RoundRefusal::WrongOperation))?;
            if submission.submission.target_base != candidate.target_base_oid
                || submission.submission.target_ref != candidate.target_ref
            {
                return Err(refused(attempt, &RoundRefusal::StaleCandidate));
            }
            candidate.pr_head_oid = submission.submission.candidate.clone();
            candidate.tree_oid = submission.submission.tree.clone();
            let event = ChangeEvent::CandidateReplaced {
                new_candidate: candidate,
                expected_old_oid: admission.expected_remote_old.clone(),
            };
            let permits = store.permits(super::permits::NO_NEW_RESERVATIONS)?;
            let (next, changed) = round
                .replaced(change, push, &event, scope, &permits)
                .map_err(|r| refused(attempt, &r))?;
            let journaled = load_v6(&store.conn, attempt)?;
            let event_view = tomte_core::attempt::AttemptView {
                change: &changed,
                review_round: Some(&next),
                ..view
            };
            let step = journaled
                .attempt
                .apply(AttemptEvent::CandidateReplaced, &event_view)
                .map_err(|r| Error::Admission(format!("replacement: {r:?}")))?;
            Self::append_change(&store.conn, original, &event, now)?;
            persist(&store.conn, attempt, &round, &record, &next)?;
            append(
                &store.conn,
                attempt,
                journaled.seq,
                &AttemptRecord::Lifecycle {
                    reason: None,
                    event: AttemptEvent::CandidateReplaced,
                    state: step.attempt.state().clone(),
                },
                now,
            )?;
            Ok(next)
        })
    }

    /// Append the observation and invalidate a former pass in the same commit:
    /// a crash between polling and dispatch cannot leave a stale durable pass.
    pub(crate) fn record_lane_ci(
        &mut self,
        original: &OpId,
        observation: &tomte_core::evidence::DraftCiObservation,
        policy: &DraftCiPolicy,
        now: u64,
    ) -> Result<()> {
        self.immediate(|s| {
            s.append_ci(observation, now)?;
            let Some(sub) = s.submission(original)? else {
                return Ok(());
            };
            let Some(builder) = s.launch(&sub.launch)? else {
                return Ok(());
            };
            let evidence = tomte_core::shift::ReceiptEvidence::from(&observation.compile(policy));
            let json =
                serde_json::to_string(&evidence).map_err(|e| Error::Invalid(e.to_string()))?;
            super::guard_structured("CI provenance", &json)?;
            s.conn.execute(
                "INSERT OR IGNORE INTO receipt_evidence VALUES(?1,?2)",
                params![builder.attempt().as_str(), json],
            )?;
            s.refresh_pass(builder.attempt(), policy)
        })
    }

    pub(crate) fn revalidate_pass(&mut self, id: &AttemptId, policy: &DraftCiPolicy) -> Result<()> {
        self.immediate(|s| s.refresh_pass(id, policy))
    }

    fn refresh_pass(&self, id: &AttemptId, policy: &DraftCiPolicy) -> Result<()> {
        let Some((round, record)) = load(&self.conn, id)? else {
            return Ok(());
        };
        if round.state() != &ReviewRoundState::Passed {
            return Ok(());
        }
        let report = crate::status::attempt_report(self, id.clone())?;
        let view = report.view();
        let ci = ci_projection(&self.conn, round.binding(), policy, view.change)?;
        let (review, _) = self.joined_review(id, &round, view.change, Some(&ci))?;
        let join = compile_join(
            view.change,
            &round,
            Some(&ci),
            review.as_ref(),
            view.intents,
            &self.permits(super::permits::NO_NEW_RESERVATIONS)?,
        );
        persist(&self.conn, id, &round, &record, &round.refresh_pass(join))
    }

    /// Applies `input` to the stored current round through
    /// `ReviewRound::apply`, reading its Change, intents, CI projection and
    /// review evidence from the store in the same transaction, and stores
    /// the successor. Occupancy is read in that transaction as well.
    pub fn apply_review_round(
        &mut self,
        attempt: &AttemptId,
        input: RoundInput<'_>,
    ) -> Result<ReviewRound> {
        self.immediate(|store| {
            let permits = &store.permits(super::permits::NO_NEW_RESERVATIONS)?;
            let Facts {
                report,
                round,
                record,
            } = facts(store, attempt)?;
            let view = report.view();
            let admitted_push = || -> Result<Intent> {
                let ReviewRoundState::ReplacementAdmitted(a) = round.state() else {
                    return Err(refused(attempt, &RoundRefusal::WrongOperation));
                };
                store
                    .intent(&a.op_id)?
                    .ok_or_else(|| Error::NotFound(format!("replacement push {}", a.op_id)))
            };
            let after = match input {
                RoundInput::JoinPassed(policy) => {
                    let binding = EvidenceBinding::current(view.change)
                        .ok_or_else(|| refused(attempt, &RoundRefusal::StaleCandidate))?;
                    let ci = ci_projection(&store.conn, &binding, policy, view.change)?;
                    let review = store.joined_review(attempt,&round,view.change,Some(&ci))?.0
                        .ok_or_else(|| refused(attempt, &RoundRefusal::NotReady))?;
                    round.apply(
                        &RoundEvent::JoinPassed {
                            ci: &ci,
                            review: &review,
                        },
                        view.change,
                        view.intents,
                        permits,
                    )
                }
                RoundInput::LaneEndedWithoutOutput(role) => {
                    use tomte_core::evidence::{EvidenceVerdict, ReviewRole, ReviewVerdict};
                    let generation = crate::lanes::generation(&round, role)?;
                    let ended = view.launches.iter().any(|l| {
                        l.generation() == generation && crate::lanes::reaped(l)
                    });
                    let missing = match role {
                        ReviewRole::Builder => matches!(round.state(), ReviewRoundState::ReplacementAdmitted(a) if store.intent(&a.op_id)?.is_none()),
                        ReviewRole::Reviewer => {
                            let review = current_review(&store.conn, round.binding(), view.change)?;
                            !matches!(review.map(|r| r.verdict()), Some(EvidenceVerdict::Review(ReviewVerdict::Pass | ReviewVerdict::Findings)))
                        }
                    };
                    let fault=role==ReviewRole::Reviewer && store.seats(attempt,&round)?.iter().any(|s|s.result==Some(tomte_core::seat_review::SeatResult::InfraFault));
                    if !fault && (!ended || !missing) { return Ok(round); }
                    round.apply(&RoundEvent::LaneEndedWithoutOutput(role), view.change, view.intents, permits)
                }
                RoundInput::ReplacementSuperseded { tip, original, op, now } => {
                    let push = admitted_push()?;
                    if push.op_id() != op || !report.submissions.iter().any(|s| &s.submission.push_op == original && s.change.as_ref() == Some(view.change)) {
                        return Err(refused(attempt, &RoundRefusal::WrongOperation));
                    }
                    if let tomte_core::ids::RefValue::At(head) = tip {
                        let event = tomte_core::change::ChangeEvent::ForgeObservedHeadMoved(head.clone());
                        if view.change.apply(&event).as_ref() != Ok(view.change) {
                            Self::append_change(&store.conn, original, &event, now)?;
                        }
                    }
                    round.apply(&RoundEvent::ReplacementSuperseded { push: &push, tip }, view.change, view.intents, permits)
                }
                RoundInput::ReplacementRejected => {
                    let push = admitted_push()?;
                    round.apply(
                        &RoundEvent::ReplacementRejected { push: &push },
                        view.change,
                        view.intents,
                        permits,
                    )
                }
                RoundInput::ReplacementOwnerResolved => {
                    let push = admitted_push()?;
                    round.apply(
                        &RoundEvent::ReplacementOwnerResolved { push: &push },
                        view.change,
                        view.intents,
                        permits,
                    )
                }
                RoundInput::BaseMoved => {
                    round.apply(&RoundEvent::BaseMoved, view.change, view.intents, permits)
                }
            }
            .map_err(|r| refused(attempt, &r))?;
            persist(&store.conn, attempt, &round, &record, &after)?;
            Ok(after)
        })
    }

    /// Admits rework `op_id` for the stored current round through
    /// `ReviewRound::admit_rework` and commits the successor round and its
    /// rework charge together, in one transaction that also reads the
    /// journaled Attempt, its Launches, intents and Change, the CI
    /// projection under `ci_policy` and the latest review on the current
    /// binding. At most one rework is admitted per Attempt and epoch; a
    /// competing op is refused and writes nothing, and the admitted op again
    /// is a replay that writes nothing. Read occupancy under the same lock.
    /// `fences` is the live table in which the core
    /// fences the obsolete Launches, also on replay.
    pub fn admit_rework(
        &mut self,
        attempt: &AttemptId,
        op_id: &OpId,
        ci_policy: &DraftCiPolicy,
        fences: &mut FenceTable,
        now: u64,
    ) -> Result<ReviewRound> {
        // The exclusive borrow covers both the commit and publication.
        let mut staged = fences.clone();
        let round = self.immediate(|store| {
            let permits = &store.permits(super::permits::NO_NEW_RESERVATIONS)?;
            let Facts {
                report,
                round,
                record,
            } = facts(store, attempt)?;
            let journaled = load_v6(&store.conn, attempt)?;
            let view = report.view();
            let binding = EvidenceBinding::current(view.change);
            let ci = binding
                .as_ref()
                .map(|b| ci_projection(&store.conn, b, ci_policy, view.change))
                .transpose()?;
            let (review, cause_op) =
                store.joined_review(attempt, &round, view.change, ci.as_ref())?;
            if cause_op.as_ref().is_some_and(|op| op != op_id) {
                return Err(refused(attempt, &RoundRefusal::WrongOperation));
            }
            let (after, charged) = round
                .admit_rework(
                    ReworkView {
                        change: view.change,
                        attempt: &journaled.attempt,
                        intents: view.intents,
                        permits,
                        launches: view.launches,
                        ci: ci.as_ref(),
                        review: review.as_ref(),
                    },
                    op_id.clone(),
                    &mut staged,
                )
                .map_err(|r| refused(attempt, &r))?;
            persist(&store.conn, attempt, &round, &record, &after)?;
            if let ReviewRoundState::ReplacementAdmitted(a) = after.state() {
                let event = BudgetEvent::ReworkAccepted(after.binding().epoch, a.op_id.clone());
                if !journaled.attempt.budget().accepted(&event) {
                    let cause = compile_join(
                        view.change,
                        &round,
                        ci.as_ref(),
                        review.as_ref(),
                        view.intents,
                        permits,
                    )
                    .rework()
                    .ok_or_else(|| refused(attempt, &RoundRefusal::NotFailed))?;
                    let code = match cause {
                        ReworkCause::RequiredLeaf => "required_leaf",
                        ReworkCause::WorkflowGate => "workflow_gate",
                        ReworkCause::ReviewFindings => "review_findings",
                    };
                    store.conn.execute(
                        "UPDATE review_rounds SET rework_cause=?3 WHERE attempt_id=?1 AND epoch=?2",
                        params![
                            attempt.as_str(),
                            sql_int("epoch", round.binding().epoch.0)?,
                            code
                        ],
                    )?;
                    if !charged.budget().accepted(&event) {
                        return Err(refusal(attempt, BudgetAcceptanceRefusal::Inactive));
                    }
                    append(
                        &store.conn,
                        attempt,
                        journaled.seq,
                        &AttemptRecord::Budget(event),
                        now,
                    )?;
                }
            }
            Ok(after)
        })?;
        *fences = staged;
        Ok(round)
    }
}

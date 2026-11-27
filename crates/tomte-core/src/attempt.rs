//! `Attempt`: bounded effort on one task, S1 subset
//! (`docs/spec/state-machines.md` §3).
//!
//! Guards read the owned Launches, Intents and Change through
//! [`AttemptView`], never caller-supplied counts or flags. Invariant: an
//! Attempt never enters `Succeeded`, `Exhausted` or `Parked` while an owned
//! Launch is non-terminal, and never enters `Exhausted` with an unresolved
//! intent.

use crate::change::{Change, ChangeState};
use crate::ids::{AttemptId, LaunchId};
use crate::intent::{Intent, IntentState, IntentTarget, OwnerDecision};
use crate::launch::Launch;

/// Why an Attempt is parked. Resuming requires acknowledging the reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParkReason {
    /// The owner parked it.
    OwnerParked,
    /// An incident was raised.
    Incident,
    /// Reconciliation settled with the candidate not fully applied.
    ReconciledNotApplied,
    /// A different head than the evaluated candidate landed.
    LandedDifferentHead,
    /// The PR was closed without merge.
    PrClosedUnmerged,
    /// The PR head moved away from the evaluated candidate.
    HeadMovedExternally,
    /// The owner asked for rework (automated rework is S2+).
    OwnerRequestedRework,
}

/// Where a draining Attempt goes once its Launches are terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrainTarget {
    /// `Exhausted`, which also waits for every owned intent to settle.
    Exhausted,
    /// `Parked` with this reason.
    Parked(ParkReason),
}

/// The `Attempt` lifecycle states.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttemptState {
    /// Working.
    Active,
    /// Stopping owned Launches before reaching the target.
    DrainingLaunch(DrainTarget),
    /// Waiting for unresolved intents to settle; blind retry is blocked.
    AwaitingReconciliation,
    /// The candidate PR is prepared for a human to land.
    PreparedForHuman,
    /// Waiting for the owner.
    Parked(ParkReason),
    /// Terminal: the evaluated candidate landed.
    Succeeded,
    /// Terminal: budget exhausted.
    Exhausted,
}

impl AttemptState {
    /// Terminal states refuse every event.
    pub fn is_terminal(&self) -> bool {
        match self {
            Self::Succeeded | Self::Exhausted => true,
            Self::Active
            | Self::DrainingLaunch(_)
            | Self::AwaitingReconciliation
            | Self::PreparedForHuman
            | Self::Parked(_) => false,
        }
    }
}

/// Events the `Attempt` machine accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttemptEvent {
    /// The builder submitted a candidate and the broker settled push and PR.
    CandidateSubmitted,
    /// An owned intent became `OutcomeUnknown`.
    IntentAmbiguous,
    /// The budget ran out.
    BudgetExhausted,
    /// The owner parked the Attempt.
    OwnerParked,
    /// An incident was raised.
    IncidentRaised,
    /// Every owned Launch reached a terminal state.
    AllLaunchesTerminal,
    /// Every owned intent settled (`IntentsSettledPrepared` or
    /// `IntentsSettledNotApplied`, decided here from the intents).
    IntentsSettled,
    /// The Change reached a state the Attempt reacts to (landing, close or
    /// head move, decided here from the Change).
    ChangeObserved,
    /// The owner asked for rework.
    OwnerRequestedRework,
    /// The owner resumed, acknowledging this park reason.
    OwnerResumed(ParkReason),
}

/// Side effects for the scheduler.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttemptEffect {
    /// Send `StopRequested` to this owned Launch.
    StopLaunch(LaunchId),
}

/// Why the `Attempt` machine refused an event. A refused event changes nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttemptRefusal {
    /// The Attempt is terminal.
    Terminal,
    /// The event has no transition from the current state.
    NotValidInState,
    /// An owned Launch is not terminal yet.
    LaunchesNotTerminal,
    /// An owned intent is `Pending`, `Executing` or `OutcomeUnknown`.
    IntentsUnresolved,
    /// No owned intent is `OutcomeUnknown`.
    NoAmbiguousIntent,
    /// The current push and PR intents are not both applied.
    CandidateNotApplied,
    /// The Change is not in a state this event reacts to.
    ChangeNotDecided,
    /// The acknowledged reason is not the current park reason.
    ParkReasonNotAcknowledged,
}

/// The owned entities an Attempt's guards read.
#[derive(Debug, Clone, Copy)]
pub struct AttemptView<'a> {
    /// Every Launch the Attempt owns.
    pub launches: &'a [Launch],
    /// Every intent the Attempt owns, including superseded ones.
    pub intents: &'a [Intent],
    /// The Attempt's Change.
    pub change: &'a Change,
}

/// Which kind of candidate intent to look up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CandidateIntent {
    Push,
    Pr,
}

impl AttemptView<'_> {
    /// Owned Launches not yet terminal, in id order.
    pub fn live_launches(&self) -> Vec<&Launch> {
        let mut live: Vec<&Launch> = self
            .launches
            .iter()
            .filter(|l| !l.state().is_terminal())
            .collect();
        live.sort_by(|a, b| a.id().cmp(b.id()));
        live
    }

    /// Owned intents not yet settled, in op id order.
    pub fn unresolved_intents(&self) -> Vec<&Intent> {
        let mut open: Vec<&Intent> = self
            .intents
            .iter()
            .filter(|i| !i.state().is_terminal())
            .collect();
        open.sort_by(|a, b| a.op_id().cmp(b.op_id()));
        open
    }

    fn any_outcome_unknown(&self) -> bool {
        self.intents
            .iter()
            .any(|i| matches!(i.state(), IntentState::OutcomeUnknown(_)))
    }

    /// The latest intent of a kind: the one no other owned intent supersedes.
    fn current(&self, kind: CandidateIntent) -> Option<&Intent> {
        self.intents
            .iter()
            .filter(|i| match i.target() {
                IntentTarget::RemotePush { .. } => kind == CandidateIntent::Push,
                IntentTarget::PrCreate { .. } => kind == CandidateIntent::Pr,
                IntentTarget::GitRef { .. } => false,
            })
            .find(|i| {
                !self
                    .intents
                    .iter()
                    .any(|other| other.supersedes() == Some(i.op_id()))
            })
    }

    /// Both the current push and the current PR intent settled as applied.
    pub fn candidate_applied(&self) -> bool {
        [CandidateIntent::Push, CandidateIntent::Pr]
            .iter()
            .all(|kind| {
                self.current(*kind)
                    .is_some_and(|i| i.state().outcome() == Some(OwnerDecision::Applied))
            })
    }
}

/// The result of an accepted event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttemptStep {
    /// The Attempt after the event.
    pub attempt: Attempt,
    /// Effects to carry out.
    pub effects: Vec<AttemptEffect>,
}

/// One Attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attempt {
    id: AttemptId,
    state: AttemptState,
}

impl Attempt {
    /// A new `Active` Attempt.
    pub fn new(id: AttemptId) -> Self {
        Self {
            id,
            state: AttemptState::Active,
        }
    }

    /// The Attempt id.
    pub fn id(&self) -> &AttemptId {
        &self.id
    }

    /// The current state.
    pub fn state(&self) -> AttemptState {
        self.state
    }

    /// Applies `event`, reading guards from `view`. The transition table is
    /// `docs/spec/state-machines.md` §3.
    pub fn apply(
        &self,
        event: AttemptEvent,
        view: &AttemptView<'_>,
    ) -> Result<AttemptStep, AttemptRefusal> {
        let launches_terminal = view.live_launches().is_empty();
        let intents_settled = view.unresolved_intents().is_empty();
        let mut effects = Vec::new();
        let next = match self.state {
            AttemptState::Active => match event {
                AttemptEvent::CandidateSubmitted => {
                    if !view.candidate_applied() {
                        return Err(AttemptRefusal::CandidateNotApplied);
                    }
                    if !launches_terminal {
                        return Err(AttemptRefusal::LaunchesNotTerminal);
                    }
                    AttemptState::PreparedForHuman
                }
                AttemptEvent::IntentAmbiguous => {
                    if !view.any_outcome_unknown() {
                        return Err(AttemptRefusal::NoAmbiguousIntent);
                    }
                    AttemptState::AwaitingReconciliation
                }
                AttemptEvent::BudgetExhausted => {
                    if launches_terminal && intents_settled {
                        AttemptState::Exhausted
                    } else {
                        effects = stop_live(view);
                        AttemptState::DrainingLaunch(DrainTarget::Exhausted)
                    }
                }
                AttemptEvent::OwnerParked => {
                    park_or_drain(view, ParkReason::OwnerParked, &mut effects)
                }
                AttemptEvent::IncidentRaised => {
                    park_or_drain(view, ParkReason::Incident, &mut effects)
                }
                AttemptEvent::AllLaunchesTerminal
                | AttemptEvent::IntentsSettled
                | AttemptEvent::ChangeObserved
                | AttemptEvent::OwnerRequestedRework
                | AttemptEvent::OwnerResumed(_) => return Err(AttemptRefusal::NotValidInState),
            },
            AttemptState::DrainingLaunch(target) => match event {
                AttemptEvent::AllLaunchesTerminal => {
                    if !launches_terminal {
                        return Err(AttemptRefusal::LaunchesNotTerminal);
                    }
                    match target {
                        DrainTarget::Exhausted if !intents_settled => {
                            return Err(AttemptRefusal::IntentsUnresolved);
                        }
                        DrainTarget::Exhausted => AttemptState::Exhausted,
                        DrainTarget::Parked(reason) => AttemptState::Parked(reason),
                    }
                }
                // An incident outranks exhaustion: it must reach the owner.
                AttemptEvent::IncidentRaised => {
                    effects = stop_live(view);
                    AttemptState::DrainingLaunch(DrainTarget::Parked(ParkReason::Incident))
                }
                AttemptEvent::CandidateSubmitted
                | AttemptEvent::IntentAmbiguous
                | AttemptEvent::BudgetExhausted
                | AttemptEvent::OwnerParked
                | AttemptEvent::IntentsSettled
                | AttemptEvent::ChangeObserved
                | AttemptEvent::OwnerRequestedRework
                | AttemptEvent::OwnerResumed(_) => return Err(AttemptRefusal::NotValidInState),
            },
            AttemptState::AwaitingReconciliation => match event {
                AttemptEvent::IntentsSettled => {
                    if !intents_settled {
                        return Err(AttemptRefusal::IntentsUnresolved);
                    }
                    if !launches_terminal {
                        return Err(AttemptRefusal::LaunchesNotTerminal);
                    }
                    if view.candidate_applied() {
                        AttemptState::PreparedForHuman
                    } else {
                        AttemptState::Parked(ParkReason::ReconciledNotApplied)
                    }
                }
                AttemptEvent::CandidateSubmitted
                | AttemptEvent::IntentAmbiguous
                | AttemptEvent::BudgetExhausted
                | AttemptEvent::OwnerParked
                | AttemptEvent::IncidentRaised
                | AttemptEvent::AllLaunchesTerminal
                | AttemptEvent::ChangeObserved
                | AttemptEvent::OwnerRequestedRework
                | AttemptEvent::OwnerResumed(_) => return Err(AttemptRefusal::NotValidInState),
            },
            AttemptState::PreparedForHuman => match event {
                AttemptEvent::ChangeObserved => {
                    let next = match view.change.state() {
                        ChangeState::LandedMatchingCandidate { .. } => AttemptState::Succeeded,
                        ChangeState::LandedModifiedExternally { .. } => {
                            AttemptState::Parked(ParkReason::LandedDifferentHead)
                        }
                        ChangeState::ClosedUnmerged(_) => {
                            AttemptState::Parked(ParkReason::PrClosedUnmerged)
                        }
                        ChangeState::StaleSuperseded { .. } => {
                            AttemptState::Parked(ParkReason::HeadMovedExternally)
                        }
                        ChangeState::Drafting | ChangeState::OpenPrepared(_) => {
                            return Err(AttemptRefusal::ChangeNotDecided);
                        }
                    };
                    if !launches_terminal {
                        return Err(AttemptRefusal::LaunchesNotTerminal);
                    }
                    next
                }
                AttemptEvent::OwnerRequestedRework => {
                    if !launches_terminal {
                        return Err(AttemptRefusal::LaunchesNotTerminal);
                    }
                    AttemptState::Parked(ParkReason::OwnerRequestedRework)
                }
                AttemptEvent::CandidateSubmitted
                | AttemptEvent::IntentAmbiguous
                | AttemptEvent::BudgetExhausted
                | AttemptEvent::OwnerParked
                | AttemptEvent::IncidentRaised
                | AttemptEvent::AllLaunchesTerminal
                | AttemptEvent::IntentsSettled
                | AttemptEvent::OwnerResumed(_) => return Err(AttemptRefusal::NotValidInState),
            },
            AttemptState::Parked(reason) => match event {
                AttemptEvent::OwnerResumed(acknowledged) => {
                    if acknowledged != reason {
                        return Err(AttemptRefusal::ParkReasonNotAcknowledged);
                    }
                    if view.any_outcome_unknown() {
                        return Err(AttemptRefusal::IntentsUnresolved);
                    }
                    if !launches_terminal {
                        return Err(AttemptRefusal::LaunchesNotTerminal);
                    }
                    AttemptState::Active
                }
                AttemptEvent::CandidateSubmitted
                | AttemptEvent::IntentAmbiguous
                | AttemptEvent::BudgetExhausted
                | AttemptEvent::OwnerParked
                | AttemptEvent::IncidentRaised
                | AttemptEvent::AllLaunchesTerminal
                | AttemptEvent::IntentsSettled
                | AttemptEvent::ChangeObserved
                | AttemptEvent::OwnerRequestedRework => {
                    return Err(AttemptRefusal::NotValidInState);
                }
            },
            AttemptState::Succeeded | AttemptState::Exhausted => {
                return Err(AttemptRefusal::Terminal);
            }
        };
        Ok(AttemptStep {
            attempt: Self {
                state: next,
                ..self.clone()
            },
            effects,
        })
    }
}

fn stop_live(view: &AttemptView<'_>) -> Vec<AttemptEffect> {
    view.live_launches()
        .into_iter()
        .map(|l| AttemptEffect::StopLaunch(l.id().clone()))
        .collect()
}

fn park_or_drain(
    view: &AttemptView<'_>,
    reason: ParkReason,
    effects: &mut Vec<AttemptEffect>,
) -> AttemptState {
    if view.live_launches().is_empty() {
        AttemptState::Parked(reason)
    } else {
        *effects = stop_live(view);
        AttemptState::DrainingLaunch(DrainTarget::Parked(reason))
    }
}

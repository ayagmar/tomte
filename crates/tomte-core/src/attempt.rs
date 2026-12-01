//! `Attempt`: bounded effort on one task
//! (`docs/spec/state-machines.md` §3).
//!
//! Guards read the owned Launches, Intents and Change through
//! [`AttemptView`], never caller-supplied counts or flags. Invariant: an
//! Attempt never enters `Succeeded`, `Exhausted` or `Parked` while an owned
//! Launch is non-terminal, and never enters `Exhausted` with an unresolved
//! intent.
//!
//! An Attempt first prepares one candidate. [`AttemptView::prepared_candidate`]
//! binds it across the current push intent, the current PR intent and the
//! Change: one candidate OID, one branch, one repository and one PR. The bound
//! candidate is stored in `PreparedForHuman`, and the landing is judged
//! against it, never against an arbitrary later view. An S2 replacement
//! rebinds the candidate only on an authoritatively applied, budgeted CAS.

use crate::change::{CandidateEvaluated, Change, ChangeState};
use crate::ids::{AttemptId, BranchName, LaunchId, Oid, PrNumber, RefValue, Repo};
use crate::intent::{AppliedBasis, Intent, IntentState, IntentTarget, OwnerDecision};
use crate::launch::Launch;
use crate::review::{ReviewRound, ReviewRoundState, RoundParkReason};
use crate::schedule::{AttemptBudget, BudgetEvent, BudgetRefusal};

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
    /// Push, PR and Change do not name one candidate.
    CandidateUnbound,
    /// Review cannot safely continue within the remaining rounds.
    ReviewRound(RoundParkReason),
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
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttemptState {
    /// Working.
    Active,
    /// Stopping owned Launches before reaching the target.
    DrainingLaunch(DrainTarget),
    /// Waiting for unresolved intents to settle; blind retry is blocked.
    AwaitingReconciliation,
    /// The candidate PR is prepared for a human to land. The bound candidate
    /// is fixed here; a landing is credited only against it.
    PreparedForHuman(PreparedCandidate),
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
            | Self::PreparedForHuman(_)
            | Self::Parked(_) => false,
        }
    }
}

/// Events the `Attempt` machine accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttemptEvent {
    /// The builder submitted a candidate and the broker settled push and PR.
    CandidateSubmitted,
    /// A confirmed S2 replacement changed the prepared candidate.
    CandidateReplaced,
    /// An owned intent became `OutcomeUnknown`.
    IntentAmbiguous,
    /// The budget ran out.
    BudgetExhausted,
    /// The owner parked the Attempt.
    OwnerParked,
    /// The authoritative review round parked for the owner.
    ReviewRoundParked(RoundParkReason),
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
    /// An owned intent is `Pending`, `Crossing`, `Executing` or `OutcomeUnknown`.
    IntentsUnresolved,
    /// No owned intent is `OutcomeUnknown`.
    NoAmbiguousIntent,
    /// No single prepared candidate binds push, PR and Change.
    CandidateNotBound(BindingError),
    /// The Change is not in a state this event reacts to.
    ChangeNotDecided,
    /// The acknowledged reason is not the current park reason.
    ParkReasonNotAcknowledged,
    /// No authoritative push binds the old prepared head to the new one.
    ReplacementNotBound,
    ReviewRoundNotParked,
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
    /// Authoritative owned review round, if one exists.
    pub review_round: Option<&'a ReviewRound>,
}

/// Which kind of candidate intent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandidateIntent {
    /// The remote branch push.
    Push,
    /// The PR creation.
    Pr,
}

/// The one candidate an Attempt prepared, bound across push intent, PR
/// intent and Change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedCandidate {
    /// The exact object pushed, set as PR head, and evaluated.
    pub candidate: Oid,
    /// The pushed branch, which is the PR head branch.
    pub branch: BranchName,
    /// The forge repository.
    pub repo: Repo,
    /// The PR the PR intent created and the Change tracks.
    pub pr: PrNumber,
}

impl PreparedCandidate {
    /// Whether the Change's evaluated candidate is this one: same object as
    /// PR head, same repository, same PR.
    pub fn describes(&self, evaluated: &CandidateEvaluated) -> bool {
        evaluated.pr_head_oid == self.candidate
            && evaluated.repo == self.repo
            && evaluated.pr_number == self.pr
    }
}

/// Why no single prepared candidate exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindingError {
    /// No intent of this kind is owned.
    Missing(CandidateIntent),
    /// Several owned intents of this kind are not superseded.
    Ambiguous(CandidateIntent),
    /// The current intent of this kind is not settled.
    Unsettled(CandidateIntent),
    /// The current intent of this kind settled as not applied.
    NotApplied(CandidateIntent),
    /// The applied PR intent names no PR.
    PrUnknown,
    /// Push and PR name different candidate objects, branches or repositories.
    IntentsDisagree,
    /// The Change has no PR yet.
    ChangeDrafting,
    /// The Change's candidate is not the pushed object, or not the created PR.
    ChangeDisagrees,
}

impl BindingError {
    /// The candidate was simply not (fully) applied, as opposed to
    /// inconsistent evidence.
    fn is_not_applied(self) -> bool {
        match self {
            Self::Missing(_) | Self::NotApplied(_) => true,
            Self::Ambiguous(_)
            | Self::Unsettled(_)
            | Self::PrUnknown
            | Self::IntentsDisagree
            | Self::ChangeDrafting
            | Self::ChangeDisagrees => false,
        }
    }
}

impl AttemptView<'_> {
    fn review_round_parked(&self, reason: RoundParkReason) -> bool {
        self.review_round.is_some_and(|round| {
            round.state() == &ReviewRoundState::Parked(reason)
                && self.change.state().candidate().is_some_and(|candidate| {
                    candidate.repo == round.binding().repo
                        && candidate.pr_number == round.binding().pr_number
                        && candidate.pr_head_oid == round.binding().head_oid
                        && match reason {
                            RoundParkReason::StaleAdmission => {
                                self.change.epoch() > round.binding().epoch
                            }
                            RoundParkReason::ReplacementSuperseded => {
                                self.change.epoch() >= round.binding().epoch
                            }
                            RoundParkReason::BuilderWithoutPush
                            | RoundParkReason::ReviewerWithoutVerdict
                            | RoundParkReason::RoundBudgetExhausted
                            | RoundParkReason::ScopeExpanded
                            | RoundParkReason::VetoedPathTouched
                            | RoundParkReason::ReplacementRejected
                            | RoundParkReason::ReplacementOwnerResolved => {
                                self.change.epoch() == round.binding().epoch
                                    && candidate.target_base_oid == round.binding().base_oid
                            }
                        }
                })
        })
    }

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

    /// The current intent of a kind: the one no other owned intent
    /// supersedes. Exactly one must exist.
    fn current(&self, kind: CandidateIntent) -> Result<&Intent, BindingError> {
        let mut current = self.intents.iter().filter(|i| {
            let of_kind = match i.target() {
                IntentTarget::RemotePush { .. } => kind == CandidateIntent::Push,
                IntentTarget::PrCreate { .. } => kind == CandidateIntent::Pr,
                IntentTarget::GitRef { .. } => false,
            };
            of_kind
                && !self
                    .intents
                    .iter()
                    .any(|other| other.supersedes() == Some(i.op_id()))
        });
        let first = current.next().ok_or(BindingError::Missing(kind))?;
        if current.next().is_some() {
            return Err(BindingError::Ambiguous(kind));
        }
        match first.state().outcome() {
            Some(OwnerDecision::Applied) => Ok(first),
            Some(OwnerDecision::NotApplied) => Err(BindingError::NotApplied(kind)),
            None => Err(BindingError::Unsettled(kind)),
        }
    }

    /// The single candidate bound across the current push intent, the current
    /// PR intent and the Change.
    pub fn prepared_candidate(&self) -> Result<PreparedCandidate, BindingError> {
        let push = self.current(CandidateIntent::Push)?;
        let pr = self.current(CandidateIntent::Pr)?;
        let (
            IntentTarget::RemotePush {
                repo: push_repo,
                branch,
                candidate,
                ..
            },
            IntentTarget::PrCreate {
                repo,
                head_branch,
                candidate: pr_candidate,
                ..
            },
        ) = (push.target(), pr.target())
        else {
            return Err(BindingError::IntentsDisagree);
        };
        if candidate != pr_candidate || branch != head_branch || push_repo != repo {
            return Err(BindingError::IntentsDisagree);
        }
        let pr_number = pr.applied_pr().ok_or(BindingError::PrUnknown)?;
        let bound = PreparedCandidate {
            candidate: candidate.clone(),
            branch: branch.clone(),
            repo: repo.clone(),
            pr: pr_number,
        };
        let evaluated = self
            .change
            .state()
            .candidate()
            .ok_or(BindingError::ChangeDrafting)?;
        if !bound.describes(evaluated) {
            return Err(BindingError::ChangeDisagrees);
        }
        Ok(bound)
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetAcceptanceRefusal {
    Inactive,
    Budget(BudgetRefusal),
}

/// One Attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attempt {
    id: AttemptId,
    state: AttemptState,
    budget: AttemptBudget,
}

impl Attempt {
    /// A new `Active` Attempt.
    pub fn new(id: AttemptId) -> Self {
        Self::with_budget(id, AttemptBudget::new(usize::MAX, 0))
    }

    /// Start an S2 Attempt with explicit durable budget limits.
    pub fn with_budget(id: AttemptId, budget: AttemptBudget) -> Self {
        Self {
            id,
            state: AttemptState::Active,
            budget,
        }
    }

    /// Rebuilds an Attempt the store journaled: the state its last accepted
    /// lifecycle event reached and its replayed budget. Every live
    /// transition goes through [`Self::apply`].
    pub fn restore(id: AttemptId, state: AttemptState, budget: AttemptBudget) -> Self {
        Self { id, state, budget }
    }

    pub fn budget(&self) -> &AttemptBudget {
        &self.budget
    }

    /// Journal a budget acceptance before performing the corresponding work.
    /// Replays are accepted even if the Attempt has since parked.
    pub fn accept_budget(&self, event: &BudgetEvent) -> Result<Self, BudgetAcceptanceRefusal> {
        if !self.budget.accepted(event)
            && !matches!(
                self.state,
                AttemptState::Active | AttemptState::PreparedForHuman(_)
            )
        {
            return Err(BudgetAcceptanceRefusal::Inactive);
        }
        let budget = self
            .budget
            .apply(event)
            .map_err(BudgetAcceptanceRefusal::Budget)?;
        Ok(Self {
            budget,
            ..self.clone()
        })
    }

    /// The Attempt id.
    pub fn id(&self) -> &AttemptId {
        &self.id
    }

    /// The current state.
    pub fn state(&self) -> &AttemptState {
        &self.state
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
        let next = match &self.state {
            AttemptState::Active => match event {
                AttemptEvent::CandidateSubmitted => {
                    let bound = view
                        .prepared_candidate()
                        .map_err(AttemptRefusal::CandidateNotBound)?;
                    if !launches_terminal {
                        return Err(AttemptRefusal::LaunchesNotTerminal);
                    }
                    AttemptState::PreparedForHuman(bound)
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
                AttemptEvent::ReviewRoundParked(reason) => {
                    if !view.review_round_parked(reason) {
                        return Err(AttemptRefusal::ReviewRoundNotParked);
                    }
                    park_or_drain(view, ParkReason::ReviewRound(reason), &mut effects)
                }
                AttemptEvent::IncidentRaised => {
                    park_or_drain(view, ParkReason::Incident, &mut effects)
                }
                AttemptEvent::CandidateReplaced
                | AttemptEvent::AllLaunchesTerminal
                | AttemptEvent::IntentsSettled
                | AttemptEvent::ChangeObserved
                | AttemptEvent::OwnerRequestedRework
                | AttemptEvent::OwnerResumed(_) => return Err(AttemptRefusal::NotValidInState),
            },
            AttemptState::DrainingLaunch(target) => match event {
                AttemptEvent::OwnerParked => {
                    park_or_drain(view, ParkReason::OwnerParked, &mut effects)
                }
                // Either dependency arriving re-evaluates the joint guard, so
                // the arrival order cannot strand the Attempt.
                AttemptEvent::AllLaunchesTerminal | AttemptEvent::IntentsSettled => {
                    if !launches_terminal {
                        return Err(AttemptRefusal::LaunchesNotTerminal);
                    }
                    match target {
                        DrainTarget::Exhausted if !intents_settled => {
                            return Err(AttemptRefusal::IntentsUnresolved);
                        }
                        DrainTarget::Exhausted => AttemptState::Exhausted,
                        DrainTarget::Parked(reason) => AttemptState::Parked(*reason),
                    }
                }
                // An incident outranks exhaustion: it must reach the owner.
                AttemptEvent::IncidentRaised => {
                    effects = stop_live(view);
                    AttemptState::DrainingLaunch(DrainTarget::Parked(ParkReason::Incident))
                }
                AttemptEvent::CandidateSubmitted
                | AttemptEvent::CandidateReplaced
                | AttemptEvent::IntentAmbiguous
                | AttemptEvent::BudgetExhausted
                | AttemptEvent::ReviewRoundParked(_)
                | AttemptEvent::ChangeObserved
                | AttemptEvent::OwnerRequestedRework
                | AttemptEvent::OwnerResumed(_) => return Err(AttemptRefusal::NotValidInState),
            },
            AttemptState::AwaitingReconciliation => match event {
                AttemptEvent::OwnerParked => {
                    park_or_drain(view, ParkReason::OwnerParked, &mut effects)
                }
                // Any dependency arriving re-evaluates the joint guard,
                // including the Change recording the created PR last.
                AttemptEvent::IntentsSettled
                | AttemptEvent::AllLaunchesTerminal
                | AttemptEvent::ChangeObserved => {
                    if !intents_settled {
                        return Err(AttemptRefusal::IntentsUnresolved);
                    }
                    if !launches_terminal {
                        return Err(AttemptRefusal::LaunchesNotTerminal);
                    }
                    match view.prepared_candidate() {
                        Ok(bound) => AttemptState::PreparedForHuman(bound),
                        // Wait for the Change to record the created PR.
                        Err(BindingError::ChangeDrafting) => {
                            return Err(AttemptRefusal::CandidateNotBound(
                                BindingError::ChangeDrafting,
                            ));
                        }
                        Err(e) if e.is_not_applied() => {
                            AttemptState::Parked(ParkReason::ReconciledNotApplied)
                        }
                        Err(_) => AttemptState::Parked(ParkReason::CandidateUnbound),
                    }
                }
                AttemptEvent::CandidateSubmitted
                | AttemptEvent::CandidateReplaced
                | AttemptEvent::IntentAmbiguous
                | AttemptEvent::BudgetExhausted
                | AttemptEvent::ReviewRoundParked(_)
                | AttemptEvent::IncidentRaised
                | AttemptEvent::OwnerRequestedRework
                | AttemptEvent::OwnerResumed(_) => return Err(AttemptRefusal::NotValidInState),
            },
            AttemptState::PreparedForHuman(bound) => match event {
                AttemptEvent::OwnerParked => {
                    park_or_drain(view, ParkReason::OwnerParked, &mut effects)
                }
                AttemptEvent::CandidateReplaced => {
                    if !launches_terminal {
                        return Err(AttemptRefusal::LaunchesNotTerminal);
                    }
                    if !intents_settled {
                        return Err(AttemptRefusal::IntentsUnresolved);
                    }
                    let ChangeState::OpenPrepared(candidate) = view.change.state() else {
                        return Err(AttemptRefusal::ReplacementNotBound);
                    };
                    if bound.describes(candidate) {
                        self.state.clone()
                    } else {
                        let push = view
                            .current(CandidateIntent::Push)
                            .map_err(AttemptRefusal::CandidateNotBound)?;
                        if candidate.repo != bound.repo
                            || candidate.pr_number != bound.pr
                            || !self.budget.rework_accepted(push.op_id())
                            || !matches!(
                                push.state(),
                                IntentState::ObservedApplied(
                                    AppliedBasis::PushReportedOk
                                        | AppliedBasis::RemoteObservedAtCandidate
                                )
                            )
                            || !matches!(push.target(), IntentTarget::RemotePush { repo, branch, candidate: new, expected_remote_old: RefValue::At(old), .. } if repo == &bound.repo && branch == &bound.branch && new == &candidate.pr_head_oid && old == &bound.candidate)
                        {
                            return Err(AttemptRefusal::ReplacementNotBound);
                        }
                        AttemptState::PreparedForHuman(PreparedCandidate {
                            candidate: candidate.pr_head_oid.clone(),
                            ..bound.clone()
                        })
                    }
                }

                AttemptEvent::ChangeObserved => {
                    let change = view.change.state();
                    let next = match change {
                        // Judge only the candidate fixed when this Attempt was
                        // prepared: a view whose Change names another candidate
                        // is never credited.
                        _ if !change.candidate().is_some_and(|c| bound.describes(c)) => {
                            AttemptState::Parked(ParkReason::CandidateUnbound)
                        }
                        // The Change proved the merged head is its candidate's
                        // head, which is the bound candidate.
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
                AttemptEvent::ReviewRoundParked(reason) => {
                    if !view.review_round_parked(reason) {
                        return Err(AttemptRefusal::ReviewRoundNotParked);
                    }
                    park_or_drain(view, ParkReason::ReviewRound(reason), &mut effects)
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
                | AttemptEvent::IncidentRaised
                | AttemptEvent::AllLaunchesTerminal
                | AttemptEvent::IntentsSettled
                | AttemptEvent::OwnerResumed(_) => return Err(AttemptRefusal::NotValidInState),
            },
            AttemptState::Parked(reason) => match event {
                AttemptEvent::OwnerResumed(acknowledged) => {
                    if acknowledged != *reason {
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
                | AttemptEvent::CandidateReplaced
                | AttemptEvent::IntentAmbiguous
                | AttemptEvent::BudgetExhausted
                | AttemptEvent::OwnerParked
                | AttemptEvent::ReviewRoundParked(_)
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

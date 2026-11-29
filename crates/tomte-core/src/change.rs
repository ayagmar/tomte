//! `Change`: candidate versus landing, kept strictly separate
//! (`docs/spec/state-machines.md` §4).
//!
//! A landing is credited only when `merged_pr_head_oid` is the evaluated
//! candidate's `pr_head_oid` and it landed on the evaluated `target_ref`, so
//! neither a stale candidate nor a retargeted PR is ever credited.

use crate::ids::{ObservedAt, Oid, PrNumber, RefName, Repo};

/// The immutable evaluated candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateEvaluated {
    /// The forge repository.
    pub repo: Repo,
    /// The PR.
    pub pr_number: PrNumber,
    /// The PR head that was evaluated.
    pub pr_head_oid: Oid,
    /// Its tree.
    pub tree_oid: Oid,
    /// The ref the PR merges into (`refs/heads/<base>`).
    pub target_ref: RefName,
    /// The target base it was evaluated against.
    pub target_base_oid: Oid,
    /// Hash of the evaluated PR metadata.
    pub metadata_hash: String,
}

/// A forge-observed landing, separate from any candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LandingObserved {
    /// The forge repository.
    pub repo: Repo,
    /// The merged PR.
    pub pr_number: PrNumber,
    /// The ref it landed on.
    pub target_ref: RefName,
    /// The PR head at merge time.
    pub merged_pr_head_oid: Oid,
    /// The resulting commit (differs from the head for squash and merge commits).
    pub landed_sha: Oid,
    /// When `tomted` observed it.
    pub observed_at: ObservedAt,
}

/// The `Change` lifecycle states.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChangeState {
    /// Push and PR creation not yet settled.
    Drafting,
    /// The PR is open at the evaluated candidate head.
    OpenPrepared(CandidateEvaluated),
    /// The PR head moved away from the evaluated candidate.
    StaleSuperseded {
        /// The evaluated candidate.
        candidate: CandidateEvaluated,
        /// The latest observed head.
        observed_head: Oid,
    },
    /// Terminal: the evaluated candidate head landed.
    LandedMatchingCandidate {
        /// The evaluated candidate.
        candidate: CandidateEvaluated,
        /// The landing.
        landing: LandingObserved,
    },
    /// Terminal: a different head landed, or the head landed on another ref.
    LandedModifiedExternally {
        /// The evaluated candidate.
        candidate: CandidateEvaluated,
        /// The landing.
        landing: LandingObserved,
    },
    /// Terminal: closed without merge.
    ClosedUnmerged(CandidateEvaluated),
}

impl ChangeState {
    /// Terminal states refuse every event.
    pub fn is_terminal(&self) -> bool {
        match self {
            Self::Drafting | Self::OpenPrepared(_) | Self::StaleSuperseded { .. } => false,
            Self::LandedMatchingCandidate { .. }
            | Self::LandedModifiedExternally { .. }
            | Self::ClosedUnmerged(_) => true,
        }
    }

    /// The evaluated candidate, once the PR exists.
    pub fn candidate(&self) -> Option<&CandidateEvaluated> {
        match self {
            Self::Drafting => None,
            Self::OpenPrepared(candidate)
            | Self::ClosedUnmerged(candidate)
            | Self::StaleSuperseded { candidate, .. }
            | Self::LandedMatchingCandidate { candidate, .. }
            | Self::LandedModifiedExternally { candidate, .. } => Some(candidate),
        }
    }
}

/// Events the `Change` machine accepts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChangeEvent {
    /// The PR was created for this evaluated candidate.
    PrCreated(CandidateEvaluated),
    /// A forge poll saw this PR head.
    ForgeObservedHeadMoved(Oid),
    /// A forge poll saw the PR merged.
    LandingObserved(LandingObserved),
    /// A forge poll saw the PR closed unmerged.
    ForgeObservedClosed,
}

/// Why the `Change` machine refused an event. A refused event changes nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeRefusal {
    /// The change is terminal.
    Terminal,
    /// The event has no transition from the current state.
    NotValidInState,
    /// A different candidate was offered; the evaluated candidate is immutable.
    CandidateImmutable,
    /// The landing names a different repository or PR.
    ForeignLanding,
}

/// The `Change` of one Attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    state: ChangeState,
}

impl Default for Change {
    fn default() -> Self {
        Self::drafting()
    }
}

impl Change {
    /// A change whose PR does not exist yet.
    pub fn drafting() -> Self {
        Self {
            state: ChangeState::Drafting,
        }
    }

    /// The current state.
    pub fn state(&self) -> &ChangeState {
        &self.state
    }

    /// Applies `event`.
    pub fn apply(&self, event: &ChangeEvent) -> Result<Self, ChangeRefusal> {
        let next = match (&self.state, event) {
            (ChangeState::Drafting, ChangeEvent::PrCreated(candidate)) => {
                ChangeState::OpenPrepared(candidate.clone())
            }
            (
                ChangeState::Drafting,
                ChangeEvent::ForgeObservedHeadMoved(_)
                | ChangeEvent::LandingObserved(_)
                | ChangeEvent::ForgeObservedClosed,
            ) => return Err(ChangeRefusal::NotValidInState),
            (
                ChangeState::OpenPrepared(candidate)
                | ChangeState::StaleSuperseded { candidate, .. },
                ChangeEvent::PrCreated(offered),
            ) => {
                if offered == candidate {
                    // A duplicate delivery of the same creation.
                    self.state.clone()
                } else {
                    return Err(ChangeRefusal::CandidateImmutable);
                }
            }
            (ChangeState::OpenPrepared(candidate), ChangeEvent::ForgeObservedHeadMoved(head)) => {
                if head == &candidate.pr_head_oid {
                    self.state.clone()
                } else {
                    ChangeState::StaleSuperseded {
                        candidate: candidate.clone(),
                        observed_head: head.clone(),
                    }
                }
            }
            // S1 has no rework: a stale change stays stale, tracking the latest head.
            (
                ChangeState::StaleSuperseded { candidate, .. },
                ChangeEvent::ForgeObservedHeadMoved(head),
            ) => ChangeState::StaleSuperseded {
                candidate: candidate.clone(),
                observed_head: head.clone(),
            },
            (
                ChangeState::OpenPrepared(candidate)
                | ChangeState::StaleSuperseded { candidate, .. },
                ChangeEvent::LandingObserved(landing),
            ) => {
                if landing.repo != candidate.repo || landing.pr_number != candidate.pr_number {
                    return Err(ChangeRefusal::ForeignLanding);
                }
                if landing.merged_pr_head_oid == candidate.pr_head_oid
                    && landing.target_ref == candidate.target_ref
                {
                    ChangeState::LandedMatchingCandidate {
                        candidate: candidate.clone(),
                        landing: landing.clone(),
                    }
                } else {
                    ChangeState::LandedModifiedExternally {
                        candidate: candidate.clone(),
                        landing: landing.clone(),
                    }
                }
            }
            (
                ChangeState::OpenPrepared(candidate)
                | ChangeState::StaleSuperseded { candidate, .. },
                ChangeEvent::ForgeObservedClosed,
            ) => ChangeState::ClosedUnmerged(candidate.clone()),
            (
                ChangeState::LandedMatchingCandidate { .. }
                | ChangeState::LandedModifiedExternally { .. }
                | ChangeState::ClosedUnmerged(_),
                ChangeEvent::PrCreated(_)
                | ChangeEvent::ForgeObservedHeadMoved(_)
                | ChangeEvent::LandingObserved(_)
                | ChangeEvent::ForgeObservedClosed,
            ) => return Err(ChangeRefusal::Terminal),
        };
        Ok(Self { state: next })
    }
}

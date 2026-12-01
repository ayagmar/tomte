//! `Change`: candidate versus landing, kept strictly separate
//! (`docs/spec/state-machines.md` §4).
//!
//! A landing is credited only when `merged_pr_head_oid` is the evaluated
//! candidate's `pr_head_oid` and it landed on the evaluated `target_ref`, so
//! neither a stale candidate nor a retargeted PR is ever credited.

use crate::ids::{ObservedAt, Oid, PrNumber, RefName, Repo};

/// Monotonic candidate version; zero is reserved for Drafting.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct CandidateEpoch(pub u64);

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
    /// The forge identified the merger as a user, rather than a bot or unknown actor.
    pub human_merger: bool,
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
    /// The target base moved, invalidating the previous evidence binding.
    ForgeObservedBaseMoved {
        new_base_oid: Oid,
    },
    ForgeObservedRetarget {
        target_ref: RefName,
        base: Oid,
    },
    /// Authoritatively confirmed replacement push with the pinned old head.
    CandidateReplaced {
        new_candidate: CandidateEvaluated,
        expected_old_oid: Oid,
    },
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
    /// Replacement would overwrite a different observed head.
    ExpectedOldMismatch,
    /// Replacement names another PR or target ref.
    ForeignCandidate,
    /// Epoch cannot advance without overflow.
    EpochExhausted,
}

/// The `Change` of one Attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    state: ChangeState,
    epoch: CandidateEpoch,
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
            epoch: CandidateEpoch(0),
        }
    }

    /// The current state.
    pub fn state(&self) -> &ChangeState {
        &self.state
    }

    /// Version of the current candidate.
    pub fn epoch(&self) -> CandidateEpoch {
        self.epoch
    }

    /// Applies `event`.
    pub fn apply(&self, event: &ChangeEvent) -> Result<Self, ChangeRefusal> {
        let mut advance = false;
        let next = match (&self.state, event) {
            (state, ChangeEvent::ForgeObservedRetarget { target_ref, base }) => {
                let mut next = state.clone();
                let candidate = match &mut next {
                    ChangeState::OpenPrepared(c)
                    | ChangeState::StaleSuperseded { candidate: c, .. } => c,
                    ChangeState::Drafting
                    | ChangeState::ClosedUnmerged(_)
                    | ChangeState::LandedMatchingCandidate { .. }
                    | ChangeState::LandedModifiedExternally { .. } => {
                        return Err(ChangeRefusal::NotValidInState);
                    }
                };
                advance = candidate.target_ref != *target_ref || candidate.target_base_oid != *base;
                candidate.target_ref = target_ref.clone();
                candidate.target_base_oid = base.clone();
                next
            }
            (ChangeState::Drafting, ChangeEvent::PrCreated(candidate)) => {
                advance = true;
                ChangeState::OpenPrepared(candidate.clone())
            }
            (
                ChangeState::Drafting,
                ChangeEvent::ForgeObservedHeadMoved(_)
                | ChangeEvent::ForgeObservedBaseMoved { .. }
                | ChangeEvent::CandidateReplaced { .. }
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
                    advance = true;
                    ChangeState::StaleSuperseded {
                        candidate: candidate.clone(),
                        observed_head: head.clone(),
                    }
                }
            }
            // External head motion stays stale, tracking the latest observed head.
            (
                ChangeState::StaleSuperseded {
                    candidate,
                    observed_head,
                },
                ChangeEvent::ForgeObservedHeadMoved(head),
            ) => {
                advance = head != observed_head;
                ChangeState::StaleSuperseded {
                    candidate: candidate.clone(),
                    observed_head: head.clone(),
                }
            }
            (
                ChangeState::OpenPrepared(candidate),
                ChangeEvent::ForgeObservedBaseMoved { new_base_oid },
            ) => {
                advance = &candidate.target_base_oid != new_base_oid;
                let mut candidate = candidate.clone();
                candidate.target_base_oid = new_base_oid.clone();
                ChangeState::OpenPrepared(candidate)
            }
            (
                ChangeState::StaleSuperseded {
                    candidate,
                    observed_head,
                },
                ChangeEvent::ForgeObservedBaseMoved { new_base_oid },
            ) => {
                advance = &candidate.target_base_oid != new_base_oid;
                let mut candidate = candidate.clone();
                candidate.target_base_oid = new_base_oid.clone();
                ChangeState::StaleSuperseded {
                    candidate,
                    observed_head: observed_head.clone(),
                }
            }
            (
                ChangeState::OpenPrepared(candidate)
                | ChangeState::StaleSuperseded { candidate, .. },
                ChangeEvent::CandidateReplaced {
                    new_candidate,
                    expected_old_oid,
                },
            ) => {
                if &candidate.pr_head_oid != expected_old_oid {
                    return Err(ChangeRefusal::ExpectedOldMismatch);
                }
                if candidate.repo != new_candidate.repo
                    || candidate.pr_number != new_candidate.pr_number
                    || candidate.target_ref != new_candidate.target_ref
                    || candidate.target_base_oid != new_candidate.target_base_oid
                {
                    return Err(ChangeRefusal::ForeignCandidate);
                }
                if candidate.pr_head_oid == new_candidate.pr_head_oid {
                    return Err(ChangeRefusal::CandidateImmutable);
                }
                match &self.state {
                    ChangeState::StaleSuperseded { observed_head, .. } => {
                        if observed_head != &new_candidate.pr_head_oid {
                            return Err(ChangeRefusal::ExpectedOldMismatch);
                        }
                    }
                    ChangeState::OpenPrepared(_) => advance = true,
                    ChangeState::Drafting
                    | ChangeState::LandedMatchingCandidate { .. }
                    | ChangeState::LandedModifiedExternally { .. }
                    | ChangeState::ClosedUnmerged(_) => return Err(ChangeRefusal::NotValidInState),
                }
                ChangeState::OpenPrepared(new_candidate.clone())
            }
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
                | ChangeEvent::ForgeObservedBaseMoved { .. }
                | ChangeEvent::CandidateReplaced { .. }
                | ChangeEvent::LandingObserved(_)
                | ChangeEvent::ForgeObservedClosed,
            ) => return Err(ChangeRefusal::Terminal),
        };
        let epoch = if advance {
            CandidateEpoch(
                self.epoch
                    .0
                    .checked_add(1)
                    .ok_or(ChangeRefusal::EpochExhausted)?,
            )
        } else {
            self.epoch
        };
        Ok(Self { state: next, epoch })
    }
}

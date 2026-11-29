//! JSON encoding of journaled intent targets and events.
//!
//! The journal stores events, not states: loading an intent replays its
//! events through `tomte_core::intent::Intent::apply`, so every persisted
//! state is one the core machine reached. These DTOs mirror the core types
//! one to one; the conversions are exhaustive matches, so a new core variant
//! fails to compile here until it has an encoding.

use serde::{Deserialize, Serialize};
use tomte_core::fence::{Admission, FenceRefusal};
use tomte_core::ids::{
    BranchName, Oid, OpId, PrNumber, ProbeSeq, Quiescence, Rationale, RefName, RefValue, Remote,
    Repo,
};
use tomte_core::intent::{
    IntentEvent, IntentTarget, Observation, OwnerDecision, OwnerEvidence, PrLookup,
    RejectionEvidence, SuccessEvidence,
};

/// Why a stored value does not decode.
pub type DecodeError = String;

fn id<T>(parsed: Result<T, tomte_core::ids::InvalidId>) -> Result<T, DecodeError> {
    parsed.map_err(|e| format!("invalid identifier: {e:?}"))
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum TargetDto {
    GitRef {
        ref_name: String,
        expected_old: Option<String>,
        expected_new: String,
    },
    RemotePush {
        remote: String,
        repo: String,
        branch: String,
        expected_remote_old: Option<String>,
        candidate: String,
    },
    PrCreate {
        repo: String,
        head_branch: String,
        base_branch: String,
        candidate: String,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum FenceRefusalDto {
    NotAuthorized,
    Fenced,
    StaleGeneration,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum SuccessDto {
    LocalCasExitedOk,
    PushExitedOk,
    PrCreated {
        pr: u64,
        repo: String,
        head_branch: String,
        base_branch: String,
        head: String,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum RejectionDto {
    RemotePushRejected,
    ForgeStatus { status: u16 },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum PrLookupDto {
    NoMatch,
    One {
        pr: u64,
        repo: String,
        head_branch: String,
        base_branch: String,
        marker: String,
        head: String,
    },
    Ambiguous,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum ObservationDto {
    Ref {
        value: Option<String>,
        local_child_quiescent: bool,
    },
    Pr {
        lookup: PrLookupDto,
    },
    ProbeFailed,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum DecisionDto {
    Applied,
    NotApplied,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum EventDto {
    Dispatch {
        refused: Option<FenceRefusalDto>,
    },
    CrossingJournaled,
    AuthoritativeSuccess {
        evidence: SuccessDto,
    },
    AuthoritativeRejection {
        evidence: RejectionDto,
    },
    TimedOut,
    AmbiguousError,
    DaemonRestarted,
    ObservationTaken {
        probe: u64,
        observation: ObservationDto,
    },
    ObservationCommitted,
    OwnerResolved {
        decision: DecisionDto,
        rationale: String,
        local_child_quiescent: bool,
        pr: Option<u64>,
    },
}

/// Encodes a target.
pub fn encode_target(target: &IntentTarget) -> String {
    let dto = match target {
        IntentTarget::GitRef {
            ref_name,
            expected_old,
            expected_new,
        } => TargetDto::GitRef {
            ref_name: ref_name.to_string(),
            expected_old: ref_value_out(expected_old),
            expected_new: expected_new.to_string(),
        },
        IntentTarget::RemotePush {
            remote,
            repo,
            branch,
            expected_remote_old,
            candidate,
        } => TargetDto::RemotePush {
            remote: remote.to_string(),
            repo: repo.to_string(),
            branch: branch.to_string(),
            expected_remote_old: ref_value_out(expected_remote_old),
            candidate: candidate.to_string(),
        },
        IntentTarget::PrCreate {
            repo,
            head_branch,
            base_branch,
            candidate,
        } => TargetDto::PrCreate {
            repo: repo.to_string(),
            head_branch: head_branch.to_string(),
            base_branch: base_branch.to_string(),
            candidate: candidate.to_string(),
        },
    };
    to_json(&dto)
}

/// Decodes a target.
pub fn decode_target(json: &str) -> Result<IntentTarget, DecodeError> {
    let dto: TargetDto = serde_json::from_str(json).map_err(|e| e.to_string())?;
    Ok(match dto {
        TargetDto::GitRef {
            ref_name,
            expected_old,
            expected_new,
        } => IntentTarget::GitRef {
            ref_name: id(RefName::new(ref_name))?,
            expected_old: ref_value_in(expected_old)?,
            expected_new: oid_in(&expected_new)?,
        },
        TargetDto::RemotePush {
            remote,
            repo,
            branch,
            expected_remote_old,
            candidate,
        } => IntentTarget::RemotePush {
            remote: id(Remote::new(remote))?,
            repo: id(Repo::new(repo))?,
            branch: id(BranchName::new(branch))?,
            expected_remote_old: ref_value_in(expected_remote_old)?,
            candidate: oid_in(&candidate)?,
        },
        TargetDto::PrCreate {
            repo,
            head_branch,
            base_branch,
            candidate,
        } => IntentTarget::PrCreate {
            repo: id(Repo::new(repo))?,
            head_branch: id(BranchName::new(head_branch))?,
            base_branch: id(BranchName::new(base_branch))?,
            candidate: oid_in(&candidate)?,
        },
    })
}

/// Encodes an event.
pub fn encode_event(event: &IntentEvent) -> String {
    let dto = match event {
        IntentEvent::CrossingJournaled => EventDto::CrossingJournaled,
        IntentEvent::Dispatch(admission) => EventDto::Dispatch {
            refused: match admission {
                Admission::Admitted => None,
                Admission::Refused(refusal) => Some(match refusal {
                    FenceRefusal::NotAuthorized => FenceRefusalDto::NotAuthorized,
                    FenceRefusal::Fenced => FenceRefusalDto::Fenced,
                    FenceRefusal::StaleGeneration => FenceRefusalDto::StaleGeneration,
                }),
            },
        },
        IntentEvent::AuthoritativeSuccess(evidence) => EventDto::AuthoritativeSuccess {
            evidence: match evidence {
                SuccessEvidence::LocalCasExitedOk => SuccessDto::LocalCasExitedOk,
                SuccessEvidence::PushExitedOk => SuccessDto::PushExitedOk,
                SuccessEvidence::PrCreated {
                    pr,
                    repo,
                    head_branch,
                    base_branch,
                    head,
                } => SuccessDto::PrCreated {
                    pr: pr.0,
                    repo: repo.to_string(),
                    head_branch: head_branch.to_string(),
                    base_branch: base_branch.to_string(),
                    head: head.to_string(),
                },
            },
        },
        IntentEvent::AuthoritativeRejection(evidence) => EventDto::AuthoritativeRejection {
            evidence: match evidence {
                RejectionEvidence::RemotePushRejected => RejectionDto::RemotePushRejected,
                RejectionEvidence::ForgeStatus(status) => {
                    RejectionDto::ForgeStatus { status: *status }
                }
            },
        },
        IntentEvent::TimedOut => EventDto::TimedOut,
        IntentEvent::AmbiguousError => EventDto::AmbiguousError,
        IntentEvent::DaemonRestarted => EventDto::DaemonRestarted,
        IntentEvent::ObservationTaken { probe, observation } => EventDto::ObservationTaken {
            probe: probe.0,
            observation: observation_out(observation),
        },
        IntentEvent::ObservationCommitted => EventDto::ObservationCommitted,
        IntentEvent::OwnerResolved {
            decision,
            rationale,
            local_child,
            evidence,
        } => EventDto::OwnerResolved {
            decision: match decision {
                OwnerDecision::Applied => DecisionDto::Applied,
                OwnerDecision::NotApplied => DecisionDto::NotApplied,
            },
            rationale: rationale.as_str().to_owned(),
            local_child_quiescent: quiescent_out(*local_child),
            pr: match evidence {
                OwnerEvidence::None => None,
                OwnerEvidence::Pr(pr) => Some(pr.0),
            },
        },
    };
    to_json(&dto)
}

/// Decodes an event.
pub fn decode_event(json: &str) -> Result<IntentEvent, DecodeError> {
    let dto: EventDto = serde_json::from_str(json).map_err(|e| e.to_string())?;
    Ok(match dto {
        EventDto::CrossingJournaled => IntentEvent::CrossingJournaled,
        EventDto::Dispatch { refused } => IntentEvent::Dispatch(match refused {
            None => Admission::Admitted,
            Some(refusal) => Admission::Refused(match refusal {
                FenceRefusalDto::NotAuthorized => FenceRefusal::NotAuthorized,
                FenceRefusalDto::Fenced => FenceRefusal::Fenced,
                FenceRefusalDto::StaleGeneration => FenceRefusal::StaleGeneration,
            }),
        }),
        EventDto::AuthoritativeSuccess { evidence } => {
            IntentEvent::AuthoritativeSuccess(match evidence {
                SuccessDto::LocalCasExitedOk => SuccessEvidence::LocalCasExitedOk,
                SuccessDto::PushExitedOk => SuccessEvidence::PushExitedOk,
                SuccessDto::PrCreated {
                    pr,
                    repo,
                    head_branch,
                    base_branch,
                    head,
                } => SuccessEvidence::PrCreated {
                    pr: PrNumber(pr),
                    repo: id(Repo::new(repo))?,
                    head_branch: id(BranchName::new(head_branch))?,
                    base_branch: id(BranchName::new(base_branch))?,
                    head: oid_in(&head)?,
                },
            })
        }
        EventDto::AuthoritativeRejection { evidence } => {
            IntentEvent::AuthoritativeRejection(match evidence {
                RejectionDto::RemotePushRejected => RejectionEvidence::RemotePushRejected,
                RejectionDto::ForgeStatus { status } => RejectionEvidence::ForgeStatus(status),
            })
        }
        EventDto::TimedOut => IntentEvent::TimedOut,
        EventDto::AmbiguousError => IntentEvent::AmbiguousError,
        EventDto::DaemonRestarted => IntentEvent::DaemonRestarted,
        EventDto::ObservationTaken { probe, observation } => IntentEvent::ObservationTaken {
            probe: ProbeSeq(probe),
            observation: observation_in(observation)?,
        },
        EventDto::ObservationCommitted => IntentEvent::ObservationCommitted,
        EventDto::OwnerResolved {
            decision,
            rationale,
            local_child_quiescent,
            pr,
        } => IntentEvent::OwnerResolved {
            decision: match decision {
                DecisionDto::Applied => OwnerDecision::Applied,
                DecisionDto::NotApplied => OwnerDecision::NotApplied,
            },
            rationale: Rationale::new(rationale).map_err(|e| format!("rationale: {e:?}"))?,
            local_child: quiescent_in(local_child_quiescent),
            evidence: pr.map_or(OwnerEvidence::None, |n| OwnerEvidence::Pr(PrNumber(n))),
        },
    })
}

fn observation_out(observation: &Observation) -> ObservationDto {
    match observation {
        Observation::Ref { value, local_child } => ObservationDto::Ref {
            value: ref_value_out(value),
            local_child_quiescent: quiescent_out(*local_child),
        },
        Observation::Pr(lookup) => ObservationDto::Pr {
            lookup: match lookup {
                PrLookup::NoMatch => PrLookupDto::NoMatch,
                PrLookup::One {
                    pr,
                    repo,
                    head_branch,
                    base_branch,
                    marker,
                    head,
                } => PrLookupDto::One {
                    pr: pr.0,
                    repo: repo.to_string(),
                    head_branch: head_branch.to_string(),
                    base_branch: base_branch.to_string(),
                    marker: marker.to_string(),
                    head: head.to_string(),
                },
                PrLookup::Ambiguous => PrLookupDto::Ambiguous,
            },
        },
        Observation::ProbeFailed => ObservationDto::ProbeFailed,
    }
}

fn observation_in(dto: ObservationDto) -> Result<Observation, DecodeError> {
    Ok(match dto {
        ObservationDto::Ref {
            value,
            local_child_quiescent,
        } => Observation::Ref {
            value: ref_value_in(value)?,
            local_child: quiescent_in(local_child_quiescent),
        },
        ObservationDto::Pr { lookup } => Observation::Pr(match lookup {
            PrLookupDto::NoMatch => PrLookup::NoMatch,
            PrLookupDto::One {
                pr,
                repo,
                head_branch,
                base_branch,
                marker,
                head,
            } => PrLookup::One {
                pr: PrNumber(pr),
                repo: id(Repo::new(repo))?,
                head_branch: id(BranchName::new(head_branch))?,
                base_branch: id(BranchName::new(base_branch))?,
                marker: id(OpId::new(marker))?,
                head: oid_in(&head)?,
            },
            PrLookupDto::Ambiguous => PrLookup::Ambiguous,
        }),
        ObservationDto::ProbeFailed => Observation::ProbeFailed,
    })
}

fn quiescent_out(q: Quiescence) -> bool {
    match q {
        Quiescence::Confirmed => true,
        Quiescence::NotConfirmed => false,
    }
}

fn quiescent_in(confirmed: bool) -> Quiescence {
    if confirmed {
        Quiescence::Confirmed
    } else {
        Quiescence::NotConfirmed
    }
}

/// `None` is an absent ref.
pub fn ref_value_out(value: &RefValue) -> Option<String> {
    match value {
        RefValue::Absent => None,
        RefValue::At(oid) => Some(oid.to_string()),
    }
}

fn ref_value_in(value: Option<String>) -> Result<RefValue, DecodeError> {
    value.map_or(Ok(RefValue::Absent), |hex| oid_in(&hex).map(RefValue::At))
}

fn oid_in(hex: &str) -> Result<Oid, DecodeError> {
    Oid::parse(hex).map_err(|e| format!("invalid object id {hex:?}: {e:?}"))
}

fn to_json<T: Serialize>(value: &T) -> String {
    // These DTOs hold only strings, integers, booleans and options, which
    // always serialize.
    serde_json::to_string(value).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Catches codec drift: an event that does not survive the round trip
    /// would replay into a different intent state after a restart.
    #[test]
    fn every_event_and_target_round_trips() {
        let oid = Oid::parse(&"a".repeat(40)).unwrap();
        let events = vec![
            IntentEvent::Dispatch(Admission::Admitted),
            IntentEvent::CrossingJournaled,
            IntentEvent::Dispatch(Admission::Refused(FenceRefusal::StaleGeneration)),
            IntentEvent::AuthoritativeSuccess(SuccessEvidence::LocalCasExitedOk),
            IntentEvent::AuthoritativeSuccess(SuccessEvidence::PrCreated {
                pr: PrNumber(7),
                repo: Repo::new("acme/widgets").unwrap(),
                head_branch: BranchName::new("tomte/l").unwrap(),
                base_branch: BranchName::new("main").unwrap(),
                head: oid.clone(),
            }),
            IntentEvent::AuthoritativeRejection(RejectionEvidence::ForgeStatus(422)),
            IntentEvent::TimedOut,
            IntentEvent::AmbiguousError,
            IntentEvent::DaemonRestarted,
            IntentEvent::ObservationTaken {
                probe: ProbeSeq(3),
                observation: Observation::Ref {
                    value: RefValue::Absent,
                    local_child: Quiescence::NotConfirmed,
                },
            },
            IntentEvent::ObservationTaken {
                probe: ProbeSeq(4),
                observation: Observation::Pr(PrLookup::One {
                    pr: PrNumber(9),
                    repo: Repo::new("o/r").unwrap(),
                    head_branch: BranchName::new("h").unwrap(),
                    base_branch: BranchName::new("main").unwrap(),
                    marker: OpId::new("op-x").unwrap(),
                    head: oid.clone(),
                }),
            },
            IntentEvent::ObservationTaken {
                probe: ProbeSeq(5),
                observation: Observation::ProbeFailed,
            },
            IntentEvent::ObservationCommitted,
            IntentEvent::OwnerResolved {
                decision: OwnerDecision::Applied,
                rationale: Rationale::new("checked by hand").unwrap(),
                local_child: Quiescence::Confirmed,
                evidence: OwnerEvidence::Pr(PrNumber(9)),
            },
        ];
        for event in events {
            assert_eq!(decode_event(&encode_event(&event)).unwrap(), event);
        }
        let targets = vec![
            IntentTarget::GitRef {
                ref_name: RefName::new("refs/tomte/tasks/tm-1").unwrap(),
                expected_old: RefValue::Absent,
                expected_new: oid.clone(),
            },
            IntentTarget::RemotePush {
                remote: Remote::new("origin").unwrap(),
                repo: Repo::new("o/r").unwrap(),
                branch: BranchName::new("b").unwrap(),
                expected_remote_old: RefValue::At(oid.clone()),
                candidate: Oid::parse(&"b".repeat(40)).unwrap(),
            },
            IntentTarget::PrCreate {
                repo: Repo::new("o/r").unwrap(),
                head_branch: BranchName::new("b").unwrap(),
                base_branch: BranchName::new("main").unwrap(),
                candidate: oid,
            },
        ];
        for target in targets {
            assert_eq!(decode_target(&encode_target(&target)).unwrap(), target);
        }
    }
}

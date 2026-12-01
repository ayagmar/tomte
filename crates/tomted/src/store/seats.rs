use super::{Store, attempt_events::sql_int};
use crate::{Error, Result};
use rusqlite::{Connection, params};
use std::num::NonZeroU64;
use tomte_core::{
    change::Change,
    evidence::{
        CiLane, EvidenceRecord, EvidenceSource, EvidenceVerdict, ReviewAssignment, ReviewRole,
        ReviewVerdict,
    },
    ids::{AttemptId, LaunchId, OpId},
    review::ReviewRound,
    schedule::ScopeId,
    seat_review::{DualSeatReview, ReviewSeatPolicy, RoundStatus, SeatId, SeatResult},
};

pub(super) fn freeze(conn: &Connection, id: &AttemptId, round: &ReviewRound) -> Result<()> {
    let dual: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM attempt_specs WHERE attempt_id=?1 AND dual_review)",
        [id.as_str()],
        |r| r.get(0),
    )?;
    if dual {
        for seat in [1, 2] {
            let launch = LaunchId::new(format!("r-{}", crate::ids::new_launch_id()?))?;
            let home = conn
                .path()
                .and_then(|p| std::path::Path::new(p).parent())
                .ok_or_else(|| Error::Invalid("database has no state home".into()))?;
            let dirs = crate::manifest::LaunchDirs::new(
                &home.join(crate::supervisor::LAUNCHES_DIR),
                &launch,
            );
            conn.execute("INSERT INTO review_seats(attempt_id,epoch,seat,launch_id,op_id,workspace) VALUES(?1,?2,?3,?4,?5,?6)",params![id.as_str(),sql_int("epoch",round.binding().epoch.0)?,seat,launch.as_str(),crate::ids::new_op_id()?.as_str(),dirs.work.to_string_lossy()])?;
        }
    }
    Ok(())
}
#[derive(Clone)]
pub(crate) struct FrozenSeat {
    pub assignment: ReviewAssignment,
    pub op: OpId,
    pub result: Option<SeatResult>,
}
impl Store {
    pub(crate) fn seats(&self, id: &AttemptId, round: &ReviewRound) -> Result<Vec<FrozenSeat>> {
        let mut stmt=self.conn.prepare("SELECT seat,launch_id,op_id,result,workspace FROM review_seats WHERE attempt_id=?1 AND epoch=?2 ORDER BY seat")?;
        stmt.query_map(
            params![id.as_str(), sql_int("epoch", round.binding().epoch.0)?],
            |r| {
                Ok((
                    u64::from(r.get::<_, u32>(0)?),
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get(4)?,
                ))
            },
        )?
        .map(|row| {
            let (seat, launch, op, result, isolated_workspace) = row?;
            let launch_id = LaunchId::new(launch)?;
            let result = match result.as_deref() {
                None => None,
                Some("pass") => Some(SeatResult::Pass),
                Some("changes") => Some(SeatResult::Changes),
                Some("infra") => Some(SeatResult::InfraFault),
                Some(_) => return Err(Error::Invalid("invalid stored seat result".into())),
            };
            Ok(FrozenSeat {
                op: OpId::new(op)?,
                result,
                assignment: ReviewAssignment {
                    binding: round.binding().clone(),
                    generation: crate::lanes::generation(round, ReviewRole::Reviewer)?,
                    seat: tomte_core::evidence::SeatId(
                        NonZeroU64::new(seat)
                            .ok_or_else(|| Error::Invalid("invalid seat".into()))?,
                    ),
                    role: ReviewRole::Reviewer,
                    isolated_workspace,
                    launch_id,
                },
            })
        })
        .collect()
    }
    pub(crate) fn seat_fault(&self, launch: &LaunchId) -> Result<()> {
        self.conn.execute(
            "UPDATE review_seats SET result='infra' WHERE launch_id=?1 AND result IS NULL",
            [launch.as_str()],
        )?;
        Ok(())
    }
    /// Project the exhaustive join into the S2 round machine. Only a verified join
    /// supplies its representative pass. Findings carry their original debit key.
    pub(crate) fn joined_review(
        &self,
        id: &AttemptId,
        round: &ReviewRound,
        change: &Change,
        ci: Option<&CiLane>,
    ) -> Result<(Option<EvidenceRecord>, Option<OpId>)> {
        let seats = self.seats(id, round)?;
        let reviews = self.review_evidence(id, round.binding())?;
        if seats.is_empty() {
            return Ok((reviews.into_iter().last(), None));
        }
        let [primary, secondary] = seats.as_slice() else {
            return Err(Error::Admission("incomplete frozen review seats".into()));
        };
        let Some(ci) = ci else {
            return Ok((None, None));
        };
        let Ok(mut dual) = DualSeatReview::admit(
            change,
            ReviewSeatPolicy::Dual,
            primary.assignment.clone(),
            Some(secondary.assignment.clone()),
        ) else {
            return Ok((None, None));
        };
        let mut pass = None;
        let mut finding = None;
        for (key, s) in [(SeatId::Primary, primary), (SeatId::Secondary, secondary)] {
            let scope = ScopeId {
                launch: s.assignment.launch_id.clone(),
                generation: s.assignment.generation,
            };
            if s.result == Some(SeatResult::InfraFault) {
                dual.infra_fault(key, s.op.clone(), &scope)
                    .map_err(|e| Error::Admission(format!("seat: {e:?}")))?;
                continue;
            }
            if s.result.is_none() {
                continue;
            }
            for r in &reviews {
                if matches!(r.source(),EvidenceSource::Review{launch_id,..} if launch_id==&scope.launch)
                {
                    dual.report(key, s.op.clone(), r)
                        .map_err(|e| Error::Admission(format!("seat: {e:?}")))?;
                    if r.verdict() == EvidenceVerdict::Review(ReviewVerdict::Findings) {
                        finding = Some((Some(r.clone()), Some(s.op.clone())));
                    } else {
                        pass = Some(r.clone());
                    }
                }
            }
        }
        Ok(match dual.compile_join(change, ci) {
            RoundStatus::Passed => (pass, None),
            RoundStatus::Changes(_) | RoundStatus::Disagreement => finding.unwrap_or_default(),
            _ => (None, None),
        })
    }
}

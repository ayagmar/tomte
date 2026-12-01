//! Attempts and Changes (S1-10). An Attempt row binds the Attempt to its
//! task; the Attempt's state is derived on read from its Launches, intents
//! and Change (`crate::status`). A Change belongs to one submission (its
//! push intent) and, like an intent, is stored as events replayed through
//! `tomte_core::change::Change::apply`; `state` and `terminal` are labels.

use rusqlite::{Connection, OptionalExtension as _, params};
use serde::{Deserialize, Serialize};
use tomte_core::change::{CandidateEvaluated, Change, ChangeEvent, ChangeState, LandingObserved};
use tomte_core::ids::{AttemptId, LaunchId, ObservedAt, Oid, OpId, PrNumber, RefName, Repo};

use super::recording::{guard_structured, guard_text};
use super::{Store, int, uint};
use crate::error::{Error, Result};

impl Store {
    /// Records that `attempt` works on `task_id`.
    pub fn insert_attempt(&mut self, attempt: &AttemptId, task_id: &str, now: u64) -> Result<()> {
        self.conn.execute(
            "INSERT INTO attempts (attempt_id, task_id, created_at) VALUES (?1, ?2, ?3)",
            params![attempt.as_str(), task_id, int(now)],
        )?;
        Ok(())
    }

    pub(crate) fn outside_grant(&self, launch: &LaunchId, op: &OpId) -> Result<()> {
        self.conn.execute("INSERT INTO incidents(incident_id,severity,kind,entity,status) VALUES(?1,'warning','other',?2,'open')",params![format!("outside-grant:{op}"),launch.as_str()])?;
        Ok(())
    }

    pub(crate) fn admitted_paths(
        &self,
        launch: &LaunchId,
    ) -> Result<crate::gitbroker::BuilderScope> {
        let (paths,base):(String,Option<String>) = self.conn.query_row("SELECT s.write_paths,d.base_oid FROM builder_grants g JOIN lane_leases l USING(worker_id) JOIN attempt_specs s USING(attempt_id) LEFT JOIN dag_snapshots d ON d.launch_id=g.launch_id WHERE g.launch_id=?1", [launch.as_str()], |r| Ok((r.get(0)?,r.get(1)?))).optional()?.ok_or_else(|| Error::Admission(format!("{launch}: missing admitted task specification")))?;
        Ok(crate::gitbroker::BuilderScope {
            paths: serde_json::from_str(&paths).map_err(|e| Error::Invalid(e.to_string()))?,
            base: base
                .as_deref()
                .map(Oid::parse)
                .transpose()
                .map_err(|_| Error::Invalid("invalid admitted base".into()))?,
        })
    }

    pub(crate) fn is_latest_attempt(&self, id: &AttemptId) -> Result<bool> {
        Ok(self.conn.query_row("SELECT attempt_id=?1 FROM attempts WHERE task_id=(SELECT task_id FROM attempts WHERE attempt_id=?1) ORDER BY rowid DESC LIMIT 1",[id.as_str()],|r|r.get(0))?)
    }

    pub(crate) fn scheduler_owned(&self, id: &AttemptId) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM attempts WHERE attempt_id=?1 AND admission='scheduler')",
            [id.as_str()],
            |r| r.get(0),
        )?)
    }

    pub(crate) fn scope_absent(&self, id: &LaunchId) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM confirmed_launch_absence WHERE launch_id=?1)",
            [id.as_str()],
            |r| r.get(0),
        )?)
    }

    /// `task_id`'s Attempts in reverse insertion order, independent of clock rollback.
    pub fn attempts(&self, task_id: &str) -> Result<Vec<AttemptId>> {
        let mut stmt = self.conn.prepare(
            "SELECT attempt_id FROM attempts WHERE task_id = ?1
             ORDER BY rowid DESC",
        )?;
        let ids = stmt
            .query_map([task_id], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        ids.into_iter().map(|id| Ok(AttemptId::new(id)?)).collect()
    }

    /// Records why `attempt` ended before its Launch was registered.
    /// A reason the structured-record guard refuses is stored as a generic
    /// one; the detail stays in the daemon log.
    pub fn mark_setup_failed(&mut self, attempt: &AttemptId, why: &str, now: u64) -> Result<()> {
        let why = if guard_text("setup failure", why).is_ok() {
            why
        } else {
            "launch setup failed (detail in the daemon log)"
        };
        self.immediate(|store| {
            store.conn.execute(
                "UPDATE attempts SET setup_failed = ?2 WHERE attempt_id = ?1",
                params![attempt.as_str(), why],
            )?;
            store.settle_lane_attempt(attempt, now)
        })
    }

    /// Why `attempt` ended before its Launch was registered, if it did.
    pub fn setup_failed(&self, attempt: &AttemptId) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT setup_failed FROM attempts WHERE attempt_id = ?1",
                [attempt.as_str()],
                |r| r.get(0),
            )
            .optional()?
            .flatten())
    }

    /// At daemon start no `try` is running, so an Attempt with no Launch
    /// and no recorded setup failure was cut off by a crash before its
    /// Launch was registered: mark it. Returns how many were marked.
    pub fn close_orphan_attempts(&mut self, why: &str, now: u64) -> Result<usize> {
        self.immediate(|store|{let mut query=store.conn.prepare(
            "UPDATE attempts SET setup_failed = ?1
             WHERE setup_failed IS NULL AND admission='owner'
               AND NOT EXISTS (SELECT 1 FROM launches l WHERE l.attempt_id = attempts.attempt_id) RETURNING attempt_id")?;
        let ids=query.query_map([why],|r|r.get::<_,String>(0))?.collect::<std::result::Result<Vec<_>,_>>()?;drop(query);
        for id in &ids {store.settle_lane_attempt(&AttemptId::new(id.clone())?,now)?;}Ok(ids.len())})
    }

    /// What a cut-off `try` session left unsealed, each subject on its own:
    /// terminal `try` Launches without a Launch capsule, and settled push
    /// and PR intents of their submissions without an intent capsule.
    pub fn unsealed_try_subjects(&self) -> Result<(Vec<LaunchId>, Vec<OpId>)> {
        let mut stmt = self.conn.prepare(
            "SELECT l.launch_id FROM launches l JOIN attempts a ON a.attempt_id = l.attempt_id
             WHERE l.terminal = 1
               AND NOT EXISTS (SELECT 1 FROM replay_capsules c
                               WHERE c.subject = 'launch:' || l.launch_id)
             ORDER BY l.rowid",
        )?;
        let launches = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let mut stmt = self.conn.prepare(
            "SELECT i.op_id FROM launches l
             JOIN attempts a ON a.attempt_id = l.attempt_id
             JOIN submissions s ON s.launch_id = l.launch_id
             JOIN intents i ON i.op_id IN (s.push_op, s.pr_op)
             WHERE l.terminal = 1 AND i.terminal = 1
               AND NOT EXISTS (SELECT 1 FROM replay_capsules c
                               WHERE c.subject = 'intent:' || i.op_id)
             ORDER BY i.rowid",
        )?;
        let ops = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok((
            launches
                .into_iter()
                .map(|id| Ok(LaunchId::new(id)?))
                .collect::<Result<_>>()?,
            ops.into_iter()
                .map(|id| Ok(OpId::new(id)?))
                .collect::<Result<_>>()?,
        ))
    }

    /// Whether `launch` belongs to a recorded Attempt (a `try` Launch).
    pub fn launch_has_attempt(&self, launch: &LaunchId) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM launches l JOIN attempts a ON a.attempt_id = l.attempt_id
                            WHERE l.launch_id = ?1)",
            [launch.as_str()],
            |r| r.get(0),
        )?)
    }

    /// The Launches of `attempt`, oldest first.
    pub fn attempt_launches(&self, attempt: &AttemptId) -> Result<Vec<LaunchId>> {
        let mut stmt = self
            .conn
            .prepare("SELECT launch_id FROM launches WHERE attempt_id = ?1 ORDER BY rowid")?;
        let ids = stmt
            .query_map([attempt.as_str()], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        ids.into_iter().map(|id| Ok(LaunchId::new(id)?)).collect()
    }

    /// Applies `event` to the Change of the submission `push_op` (a new
    /// Change starts `Drafting`) and appends it. A refused event writes
    /// nothing and is returned as `Admission`.
    pub fn record_change(
        &mut self,
        push_op: &OpId,
        event: &ChangeEvent,
        now: u64,
    ) -> Result<Change> {
        if matches!(event, ChangeEvent::CandidateReplaced { .. }) {
            return Err(Error::Admission(
                "candidate replacement requires the admitted push and round".into(),
            ));
        }
        self.immediate(|store| {
            let next = Self::append_change(&store.conn, push_op, event, now)?;
            if next.state().is_terminal()
                && let Some(sub) = store.submission(push_op)?
                && let Some(l) = store.launch(&sub.launch)?
            {
                store.settle_lane_attempt(l.attempt(), now)?;
            }
            Ok(next)
        })
    }

    pub(super) fn append_change(
        tx: &Connection,
        push_op: &OpId,
        event: &ChangeEvent,
        now: u64,
    ) -> Result<Change> {
        let json = encode(event);
        guard_structured("change event", &json)?;
        let (current, seq) = load_change(tx, push_op)?.unwrap_or((Change::drafting(), 0));
        let next = current
            .apply(event)
            .map_err(|refusal| Error::Admission(format!("change of {push_op}: {refusal:?}")))?;
        if seq == 0 {
            tx.execute(
                "INSERT INTO changes (push_op, state, terminal) VALUES (?1, ?2, ?3)",
                params![
                    push_op.as_str(),
                    label(next.state()),
                    next.state().is_terminal()
                ],
            )?;
        } else {
            tx.execute(
                "UPDATE changes SET state = ?2, terminal = ?3 WHERE push_op = ?1",
                params![
                    push_op.as_str(),
                    label(next.state()),
                    next.state().is_terminal()
                ],
            )?;
        }
        tx.execute(
            "INSERT INTO change_events (push_op, seq, event, recorded_at) VALUES (?1, ?2, ?3, ?4)",
            params![push_op.as_str(), int(seq.saturating_add(1)), json, int(now)],
        )?;
        Ok(next)
    }

    /// The Change of the submission `push_op`, replayed.
    pub fn change(&self, push_op: &OpId) -> Result<Option<Change>> {
        Ok(load_change(&self.conn, push_op)?.map(|(change, _)| change))
    }

    /// Submissions whose Change is open (not terminal), oldest first.
    pub fn open_changes(&self) -> Result<Vec<(OpId, Change)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT push_op FROM changes WHERE terminal = 0 ORDER BY rowid")?;
        let ops = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let mut out = Vec::with_capacity(ops.len());
        for op in ops {
            let op = OpId::new(op)?;
            if let Some(change) = self.change(&op)? {
                out.push((op, change));
            }
        }
        Ok(out)
    }
}

/// The display label of a Change state, as stored in `changes.state`.
pub fn label(state: &ChangeState) -> &'static str {
    match state {
        ChangeState::Drafting => "Drafting",
        ChangeState::OpenPrepared(_) => "OpenPrepared",
        ChangeState::StaleSuperseded { .. } => "StaleSuperseded",
        ChangeState::LandedMatchingCandidate { .. } => "LandedMatchingCandidate",
        ChangeState::LandedModifiedExternally { .. } => "LandedModifiedExternally",
        ChangeState::ClosedUnmerged(_) => "ClosedUnmerged",
    }
}

fn load_change(conn: &Connection, push_op: &OpId) -> Result<Option<(Change, u64)>> {
    let corrupt = |detail: String| Error::Invalid(format!("change of {push_op}: {detail}"));
    let mut stmt =
        conn.prepare("SELECT seq, event FROM change_events WHERE push_op = ?1 ORDER BY seq")?;
    let rows = stmt.query_map([push_op.as_str()], |r| {
        Ok((uint(r.get::<_, i64>(0)?), r.get::<_, String>(1)?))
    })?;
    let mut change = Change::drafting();
    let mut count = 0u64;
    for row in rows {
        let (seq, text) = row?;
        let expected = count.saturating_add(1);
        if seq != expected {
            return Err(corrupt(format!(
                "event {seq} where {expected} was expected"
            )));
        }
        let event = decode(&text).map_err(|e| corrupt(format!("event {seq}: {e}")))?;
        change = change
            .apply(&event)
            .map_err(|r| corrupt(format!("event {seq} refused on replay: {r:?}")))?;
        count = seq;
    }
    Ok((count > 0).then_some((change, count)))
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CandidateDto {
    repo: String,
    pr_number: u64,
    pr_head_oid: String,
    tree_oid: String,
    target_ref: String,
    target_base_oid: String,
    metadata_hash: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LandingDto {
    repo: String,
    pr_number: u64,
    target_ref: String,
    merged_pr_head_oid: String,
    landed_sha: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    human_merger: bool,
    observed_at: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum EventDto {
    PrCreated {
        candidate: CandidateDto,
    },
    HeadMoved {
        head: String,
    },
    BaseMoved {
        new_base_oid: String,
    },
    Retargeted {
        target_ref: String,
        base: String,
    },
    CandidateReplaced {
        new_candidate: CandidateDto,
        expected_old_oid: String,
    },
    LandingObserved {
        landing: LandingDto,
    },
    Closed,
}

fn candidate_dto(c: &CandidateEvaluated) -> CandidateDto {
    CandidateDto {
        repo: c.repo.to_string(),
        pr_number: c.pr_number.0,
        pr_head_oid: c.pr_head_oid.to_string(),
        tree_oid: c.tree_oid.to_string(),
        target_ref: c.target_ref.to_string(),
        target_base_oid: c.target_base_oid.to_string(),
        metadata_hash: c.metadata_hash.clone(),
    }
}

/// The canonical JSON of a Change event.
pub fn encode(event: &ChangeEvent) -> String {
    let dto = match event {
        ChangeEvent::PrCreated(c) => EventDto::PrCreated {
            candidate: candidate_dto(c),
        },
        ChangeEvent::ForgeObservedHeadMoved(head) => EventDto::HeadMoved {
            head: head.to_string(),
        },
        ChangeEvent::ForgeObservedRetarget { target_ref, base } => EventDto::Retargeted {
            target_ref: target_ref.to_string(),
            base: base.to_string(),
        },
        ChangeEvent::ForgeObservedBaseMoved { new_base_oid } => EventDto::BaseMoved {
            new_base_oid: new_base_oid.to_string(),
        },
        ChangeEvent::CandidateReplaced {
            new_candidate,
            expected_old_oid,
        } => EventDto::CandidateReplaced {
            new_candidate: candidate_dto(new_candidate),
            expected_old_oid: expected_old_oid.to_string(),
        },
        ChangeEvent::LandingObserved(l) => EventDto::LandingObserved {
            landing: LandingDto {
                repo: l.repo.to_string(),
                pr_number: l.pr_number.0,
                target_ref: l.target_ref.to_string(),
                merged_pr_head_oid: l.merged_pr_head_oid.to_string(),
                landed_sha: l.landed_sha.to_string(),
                human_merger: l.human_merger,
                observed_at: l.observed_at.0,
            },
        },
        ChangeEvent::ForgeObservedClosed => EventDto::Closed,
    };
    serde_json::to_string(&dto).unwrap_or_default()
}

fn decode(json: &str) -> std::result::Result<ChangeEvent, String> {
    let dto: EventDto = serde_json::from_str(json).map_err(|e| e.to_string())?;
    let oid = |t: &str| Oid::parse(t).map_err(|e| format!("{e:?}"));
    let id = |e: tomte_core::ids::InvalidId| format!("{e:?}");
    Ok(match dto {
        EventDto::PrCreated { candidate: c } => ChangeEvent::PrCreated(decode_candidate(c)?),
        EventDto::HeadMoved { head } => ChangeEvent::ForgeObservedHeadMoved(oid(&head)?),
        EventDto::Retargeted { target_ref, base } => ChangeEvent::ForgeObservedRetarget {
            target_ref: RefName::new(target_ref).map_err(id)?,
            base: oid(&base)?,
        },
        EventDto::BaseMoved { new_base_oid } => ChangeEvent::ForgeObservedBaseMoved {
            new_base_oid: oid(&new_base_oid)?,
        },
        EventDto::CandidateReplaced {
            new_candidate,
            expected_old_oid,
        } => ChangeEvent::CandidateReplaced {
            new_candidate: decode_candidate(new_candidate)?,
            expected_old_oid: oid(&expected_old_oid)?,
        },
        EventDto::LandingObserved { landing: l } => ChangeEvent::LandingObserved(LandingObserved {
            repo: Repo::new(l.repo).map_err(id)?,
            pr_number: PrNumber(l.pr_number),
            target_ref: RefName::new(l.target_ref).map_err(id)?,
            merged_pr_head_oid: oid(&l.merged_pr_head_oid)?,
            landed_sha: oid(&l.landed_sha)?,
            human_merger: l.human_merger,
            observed_at: ObservedAt(l.observed_at),
        }),
        EventDto::Closed => ChangeEvent::ForgeObservedClosed,
    })
}

fn decode_candidate(c: CandidateDto) -> std::result::Result<CandidateEvaluated, String> {
    let oid = |t: &str| Oid::parse(t).map_err(|e| format!("{e:?}"));
    let id = |e: tomte_core::ids::InvalidId| format!("{e:?}");
    Ok(CandidateEvaluated {
        repo: Repo::new(c.repo).map_err(id)?,
        pr_number: PrNumber(c.pr_number),
        pr_head_oid: oid(&c.pr_head_oid)?,
        tree_oid: oid(&c.tree_oid)?,
        target_ref: RefName::new(c.target_ref).map_err(id)?,
        target_base_oid: oid(&c.target_base_oid)?,
        metadata_hash: c.metadata_hash,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frozen_s1_event_rows_decode() {
        let rows = [
            r#"{"kind":"pr_created","candidate":{"repo":"owner/repo","pr_number":7,"pr_head_oid":"1111111111111111111111111111111111111111","tree_oid":"2222222222222222222222222222222222222222","target_ref":"refs/heads/main","target_base_oid":"3333333333333333333333333333333333333333","metadata_hash":"m1"}}"#,
            r#"{"kind":"head_moved","head":"4444444444444444444444444444444444444444"}"#,
            r#"{"kind":"landing_observed","landing":{"repo":"owner/repo","pr_number":7,"target_ref":"refs/heads/main","merged_pr_head_oid":"4444444444444444444444444444444444444444","landed_sha":"5555555555555555555555555555555555555555","observed_at":42}}"#,
            r#"{"kind":"closed"}"#,
        ];
        for row in rows {
            assert_eq!(encode(&decode(row).unwrap()), row);
        }
    }

    #[test]
    fn s2_events_round_trip_without_changing_the_s1_creation_encoding() {
        let candidate = CandidateEvaluated {
            repo: Repo::new("owner/repo").unwrap(),
            pr_number: PrNumber(7),
            pr_head_oid: Oid::parse(&"1".repeat(40)).unwrap(),
            tree_oid: Oid::parse(&"2".repeat(40)).unwrap(),
            target_ref: RefName::new("refs/heads/main").unwrap(),
            target_base_oid: Oid::parse(&"3".repeat(40)).unwrap(),
            metadata_hash: "m1".into(),
        };
        let old = candidate.pr_head_oid.clone();
        let base = Oid::parse(&"4".repeat(40)).unwrap();
        let new_candidate = CandidateEvaluated {
            pr_head_oid: Oid::parse(&"5".repeat(40)).unwrap(),
            target_base_oid: base.clone(),
            ..candidate.clone()
        };
        let creation = ChangeEvent::PrCreated(candidate);
        let creation_json = encode(&creation);
        assert!(creation_json.starts_with("{\"kind\":\"pr_created\",\"candidate\":"));
        let events = [
            creation,
            ChangeEvent::ForgeObservedBaseMoved { new_base_oid: base },
            ChangeEvent::CandidateReplaced {
                new_candidate,
                expected_old_oid: old,
            },
        ];
        let mut change = Change::drafting();
        for event in events {
            let decoded = decode(&encode(&event)).unwrap();
            assert_eq!(decoded, event);
            change = change.apply(&decoded).unwrap();
        }
        assert_eq!(change.epoch().0, 3);
    }
}

//! Shift membership outlives the daemon. Ending a shift and requesting its
//! member parks is one write: a crash cannot close the shift but lose a park.
use super::{
    Store,
    attempt_events::{load_v6, sql_int},
};
use crate::{Error, Result, control::ShiftBounds};
use rusqlite::{OptionalExtension, params};
use tomte_core::{
    attempt::{AttemptEvent, AttemptState, DrainTarget},
    ids::AttemptId,
    shift::BootInstant,
};

impl Store {
    pub(crate) fn start_shift(&mut self, bounds: ShiftBounds, now: &BootInstant) -> Result<i64> {
        let deadline = bounds
            .max_duration_secs
            .and_then(|s| s.checked_mul(1000))
            .filter(|n| *n > 0)
            .and_then(|n| now.elapsed_ms.checked_add(n))
            .ok_or_else(|| Error::Admission("invalid shift duration".into()))?;
        let max = bounds
            .max_launches
            .filter(|n| *n > 0)
            .ok_or_else(|| Error::Admission("invalid shift launch limit".into()))?;
        self.immediate(|s| {
            let id: i64 = s.conn.query_row(
                "INSERT INTO shifts(state,boot_id,deadline,max_launches) VALUES('running',?1,?2,?3) RETURNING id",
                params![now.boot_id.as_str(), sql_int("deadline",deadline)?, sql_int("launch limit", max)?], |r| r.get(0),
            )?;
            s.conn.execute("DELETE FROM conflict_tickets", [])?;
            let prior = s.conn.prepare("SELECT attempt_id,admission FROM attempts ORDER BY rowid")?
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for (attempt, source) in prior {
                let attempt = AttemptId::new(attempt)?;
                let report = crate::status::attempt_report(s, attempt.clone())?;
                if report.attempt.state().is_terminal() || matches!(report.attempt.state(), AttemptState::Parked(_)) { continue; }
                if source != "scheduler" || !report.journaled || !report.launches.is_empty() {
                    return Err(Error::Admission(format!("finish or park existing attempt {attempt} before starting a shift")));
                }
                s.conn.execute("INSERT INTO shift_attempts VALUES(?1,?2)", params![id,attempt.as_str()])?;
            }
            Ok(id)
        })
    }

    /// Drain and observe after a shift ends, but do not dispatch a new builder.
    pub(crate) fn shift_dispatch(&self) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT coalesce((SELECT state='running' FROM shifts ORDER BY id DESC LIMIT 1),1)",
            [],
            |r| r.get(0),
        )?)
    }

    pub fn sweep_shift(&mut self, clock: impl FnOnce() -> Option<BootInstant>) -> Result<bool> {
        self.immediate(|s| {
            let now = clock();
            let boot = now.as_ref().map(|n| n.boot_id.as_str());
            let ms = now.as_ref().map(|n| sql_int("elapsed", n.elapsed_ms)).transpose()?;
            let expired = s.conn.query_row(
                "UPDATE shifts SET state='ended' WHERE state='running' AND (boot_id IS NOT ?1 OR deadline<=?2 OR spent>=max_launches) RETURNING id",
                params![boot, ms], |r| r.get::<_,i64>(0),
            ).optional()?;
            let Some(shift) = expired else { return Ok(false); };
            let members = s.conn.prepare("SELECT attempt_id FROM shift_attempts WHERE shift_id=?1 ORDER BY attempt_id")?
                .query_map([shift], |r| r.get::<_,String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
            for member in members {
                let id = AttemptId::new(member)?;
                let member = load_v6(&s.conn,&id)?.attempt;
                match member.state() {
                    AttemptState::Active | AttemptState::PreparedForHuman(_) | AttemptState::AwaitingReconciliation | AttemptState::DrainingLaunch(DrainTarget::Exhausted) => {
                        s.transition_attempt(&id, AttemptEvent::OwnerParked, Some("shift ended".into()),crate::ids::now_ms())?;
                    }
                    AttemptState::Succeeded | AttemptState::Exhausted | AttemptState::Parked(_) | AttemptState::DrainingLaunch(DrainTarget::Parked(_)) => (),
                }
            }
            Ok(true)
        })
    }

    pub(crate) fn default_drains(&self) -> Result<Vec<AttemptId>> {
        let mut ids = Vec::new();
        let mut stmt=self.conn.prepare("SELECT attempt_id FROM shift_attempts JOIN shifts ON shifts.id=shift_id WHERE state='ended' UNION SELECT attempt_id FROM decisions WHERE status='expired_defaulted'")?;
        for row in stmt.query_map([], |r| r.get::<_, String>(0))? {
            let id = AttemptId::new(row?)?;
            if self.journaled_attempt(&id)?.is_some_and(|a| {
                matches!(
                    a.state(),
                    AttemptState::DrainingLaunch(DrainTarget::Parked(_))
                )
            }) {
                ids.push(id);
            }
        }
        Ok(ids)
    }
}

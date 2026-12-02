//! Reconcile individual causes under the writer lock. Absence of a fault is not reap proof.
use super::{
    Store,
    attempt_events::{sql_int, sql_uint},
};
use crate::{
    Error, Result,
    telemetry::{COOLDOWN_MS, Checkpoint, MAX_AGE_MS},
};
use rusqlite::{OptionalExtension, params};
use serde::Serialize;
use tomte_core::{
    ids::{BootId, CauseKey, HostId},
    shift::{BootInstant, Capability, Cause, HealthySample, HostCordon},
};

const REAPS:&str="
    SELECT l.launch_id AS id, l.generation FROM launches l
    WHERE (l.state='Failed(ReapUnconfirmed)' OR EXISTS (
        SELECT 1 FROM resource_permits p WHERE p.launch_id=l.launch_id AND p.state='reap_unconfirmed'))
      AND NOT EXISTS (SELECT 1 FROM confirmed_launch_absence a WHERE a.launch_id=l.launch_id)
    UNION SELECT entity,generation FROM incidents WHERE kind='reap_unconfirmed' AND status!='resolved'";
const UNKNOWNS: &str = "SELECT count(*) FROM (
    SELECT op_id FROM intents WHERE state='OutcomeUnknown'
    UNION SELECT entity FROM incidents WHERE kind='outcome_unknown' AND status!='resolved')";

#[derive(Debug, Serialize)]
pub struct ActiveCordon {
    pub host: String,
    pub capability: String,
    pub cause: String,
    pub state: String,
    pub version: i64,
}

impl Store {
    pub fn active_cordons(&self) -> Result<Vec<ActiveCordon>> {
        let mut stmt=self.conn.prepare("SELECT host_id,capability,cause_key,
            CASE WHEN cause_key GLOB 'auto:reap:*' AND state='cooling' THEN 'awaiting_reap' ELSE state END, version
            FROM host_cordons
            UNION ALL SELECT 'local','all','auto:infra','pending',0 FROM infra_streak WHERE pending=1 AND NOT EXISTS (
                SELECT 1 FROM host_cordons WHERE host_id='local' AND capability='all' AND cause_key='auto:infra')
            ORDER BY 1,2,3")?;
        let rows = stmt.query_map([], |r| {
            Ok(ActiveCordon {
                host: r.get(0)?,
                capability: r.get(1)?,
                cause: r.get(2)?,
                state: r.get(3)?,
                version: r.get(4)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }
    pub(crate) fn hazard_counts(&self) -> Result<(i64, i64)> {
        let reaps = self
            .conn
            .query_row(&format!("SELECT count(*) FROM ({REAPS})"), [], |r| r.get(0))?;
        let unknown = self.conn.query_row(UNKNOWNS, [], |r| r.get(0))?;
        Ok((reaps, unknown))
    }
    pub(crate) fn projected_ids(&self) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT task_id FROM task_specs UNION SELECT task_id FROM task_deps")?;
        Ok(stmt
            .query_map([], |r| r.get(0))?
            .collect::<Result<_, _>>()?)
    }
    pub(crate) fn invalidate_sample(&self) -> Result<()> {
        self.conn
            .execute("UPDATE host_sample_key SET visible=0 WHERE visible=1", [])?;
        Ok(())
    }
    pub(crate) fn host_checkpoint(&self) -> Result<Option<Checkpoint>> {
        let row = self
            .conn
            .query_row(
                "SELECT boot_id, accepted_ms, sample_seq FROM host_sample_key WHERE singleton=1",
                [],
                |r| Ok((r.get::<_, String>(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        row.map(|(boot, ms, seq)| {
            Ok(Checkpoint {
                accepted: BootInstant {
                    boot_id: BootId::new(boot)?,
                    elapsed_ms: sql_uint("acceptance time", ms)?,
                },
                seq: sql_uint("sample sequence", seq)?,
            })
        })
        .transpose()
    }
    pub(crate) fn update_cordons(
        &mut self,
        now: &BootInstant,
        hazards: Option<Vec<(String, bool)>>,
        at: &BootInstant,
        seq: u64,
    ) -> Result<()> {
        self.immediate(|s| {
            s.reconcile_reaps(now)?;
            if let Some(hazards) = hazards {
                let pending = s.conn.execute("UPDATE infra_streak SET pending=0 WHERE pending=1", [])? != 0;
                s.cooldown("infra", pending, at, now, seq)?;
                for (key, bad) in hazards { s.cooldown(&key, bad, at, now, seq)?; }
                s.conn.execute(
                    "INSERT OR REPLACE INTO host_sample_key(singleton,boot_id,elapsed_ms,accepted_ms,sample_seq,visible)
                     VALUES(1,?1,?2,?3,?4,1)",
                    params![at.boot_id.as_str(), sql_int("sample time",at.elapsed_ms)?, sql_int("acceptance time",now.elapsed_ms)?, sql_int("sample sequence",seq)?],
                )?;
            }
            Ok(())
        })
    }
    fn reconcile_reaps(&self, now: &BootInstant) -> Result<()> {
        self.conn.execute(
            &format!(
                "INSERT INTO host_cordons SELECT 'local','all','auto:reap:'||generation||':'||id,
            'cooling',?1,?2,?2,1 FROM ({REAPS}) WHERE true
            ON CONFLICT(host_id,capability,cause_key) DO NOTHING"
            ),
            params![now.boot_id.as_str(), sql_int("elapsed", now.elapsed_ms)?],
        )?;
        self.conn.execute("DELETE FROM host_cordons WHERE host_id='local' AND capability='all'
            AND state='cooling' AND cause_key GLOB 'auto:reap:*' AND EXISTS(
                SELECT 1 FROM launches l JOIN confirmed_launch_absence a USING(launch_id)
                WHERE cause_key='auto:reap:'||l.generation||':'||l.launch_id AND NOT EXISTS(
                    SELECT 1 FROM incidents i WHERE i.kind='reap_unconfirmed' AND i.entity=l.launch_id
                    AND i.generation=l.generation AND i.status!='resolved'))",[])?;
        Ok(())
    }
    fn cooldown(
        &self,
        name: &str,
        bad: bool,
        at: &BootInstant,
        now: &BootInstant,
        seq: u64,
    ) -> Result<()> {
        let key = CauseKey::new(format!("auto:{name}"))?;
        let old=self.conn.query_row("SELECT asserted_boot_id,asserted_elapsed_ms,not_before_elapsed_ms FROM host_cordons
            WHERE host_id='local' AND capability='all' AND cause_key=?1 AND state='cooling'",[key.as_str()],|r|Ok((r.get::<_,String>(0)?,r.get::<_,i64>(1)?,r.get::<_,i64>(2)?))).optional()?;
        if bad
            || old
                .as_ref()
                .is_some_and(|(boot, _, _)| boot != now.boot_id.as_str())
        {
            self.conn.execute("INSERT INTO host_cordons VALUES('local','all',?1,'cooling',?2,?3,?4,1)
                ON CONFLICT(host_id,capability,cause_key) DO UPDATE SET asserted_boot_id=excluded.asserted_boot_id,
                asserted_elapsed_ms=excluded.asserted_elapsed_ms,not_before_elapsed_ms=excluded.not_before_elapsed_ms,
                version=version+1 WHERE state='cooling' AND (asserted_boot_id!=excluded.asserted_boot_id
                OR asserted_elapsed_ms<excluded.asserted_elapsed_ms)",params![key.as_str(),now.boot_id.as_str(),sql_int("elapsed",now.elapsed_ms)?,sql_int("deadline",now.elapsed_ms.saturating_add(COOLDOWN_MS))?])?;
        } else if let Some((boot, start, end)) = old {
            let mut core = HostCordon::new(HostId::new("local")?);
            let instant = |ms| -> Result<BootInstant> {
                Ok(BootInstant {
                    boot_id: BootId::new(&boot)?,
                    elapsed_ms: sql_uint("elapsed", ms)?,
                })
            };
            if !core.assert(
                Capability::All,
                key.clone(),
                Cause::Cooldown {
                    asserted_at: instant(start)?,
                    not_before: instant(end)?,
                },
            ) {
                return Err(Error::Invalid("invalid stored cooldown".into()));
            }
            if core.observe(
                HealthySample {
                    at: at.clone(),
                    seq,
                },
                now,
            ) && core.clear(Capability::All, &key, now, MAX_AGE_MS)
            {
                self.conn.execute("DELETE FROM host_cordons WHERE host_id='local' AND capability='all' AND cause_key=?1 AND state='cooling'",[key.as_str()])?;
            }
        }
        Ok(())
    }
}

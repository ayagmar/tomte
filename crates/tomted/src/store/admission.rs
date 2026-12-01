//! Eligibility and registration read the same facts. Tickets survive a crash;
//! neither a ticket nor a successful preflight is a grant.
use super::{LaunchClaims, Store, attempt_events::sql_int};
use crate::{
    Engine, Error, Result,
    git::Git,
    telemetry::{LinuxReader, Reader, SampleStatus},
};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use std::collections::{BTreeMap, BTreeSet};
use tomte_core::{
    change::ChangeState,
    evidence::ReviewRole,
    ids::{AttemptId, Oid, TaskId},
    launch::Launch,
    schedule::Resource,
    task_graph::{BuilderBase, ForgeObservation, Landings, TaskGraph},
    write_paths::WritePathSet,
};

impl Engine {
    pub(crate) fn host_ready(&self, resources: &BTreeSet<Resource>) -> Result<bool> {
        let Some(runtime) = self.runtime_capability else {
            return Ok(false);
        };
        Ok(matches!(
            self.host_sample(LinuxReader::default().now().ok().as_ref()),
            SampleStatus::Healthy(_)
        ) && self.store.hazard_counts()? == (0, 0)
            && !self.store.active_cordons()?.iter().any(|c| {
                c.host == "local"
                    && (c.capability == "all"
                        || c.capability == runtime
                        || c.capability == "forge"
                        || c.capability == "heavy" && resources.contains(&Resource::Heavy)
                        || c.capability == "browser" && resources.contains(&Resource::Browser))
            }))
    }
    fn base(&self, git: &Git) -> Result<BuilderBase> {
        let (repo, target) = self
            .admission_target
            .clone()
            .ok_or_else(|| Error::Admission("no trusted target".into()))?;
        let (oid, symlinks) = git.admission_base()?;
        Ok(BuilderBase {
            repo,
            target,
            oid,
            symlinks,
            ancestors: BTreeSet::new(),
        })
    }
    fn landings(&self, git: &Git, base: &mut BuilderBase) -> Result<Landings> {
        let mut landed = Landings::new();
        base.ancestors = git.ancestors(&base.oid)?;
        for (task, rev) in self.store.task_heads()? {
            for id in self.store.attempts(&task)? {
                if !self.store.conn.query_row("SELECT EXISTS(SELECT 1 FROM attempt_specs WHERE attempt_id=?1 AND spec_oid=?2)",params![id.as_str(),rev],|r|r.get::<_,bool>(0))? {continue;}
                let report = crate::status::attempt_report(&self.store, id)?;
                if report.attempt.state() != &tomte_core::attempt::AttemptState::Succeeded {
                    continue;
                }
                let change = report.view().change;
                if let ChangeState::LandedMatchingCandidate { landing, .. } = change.state()
                    && landing.human_merger
                    && landing.repo == base.repo
                    && landing.target_ref == base.target
                    && base.ancestors.contains(&landing.landed_sha)
                {
                    landed.insert(
                        (
                            TaskId::new(&task)?,
                            Oid::parse(&rev)
                                .map_err(|_| Error::Invalid("invalid spec oid".into()))?,
                        ),
                        ForgeObservation::Human(Box::new(change.clone())),
                    );
                    break;
                }
            }
        }
        Ok(landed)
    }
    /// Refresh tickets even when a conflicting reservation prevents dispatch.
    pub(crate) fn shift_candidates(&self) -> Result<Option<BTreeSet<String>>> {
        if self.store.running_shift()?.is_none() {
            return Ok(None);
        }
        let tx = Transaction::new_unchecked(&self.store.conn, TransactionBehavior::Immediate)?;
        let ready = self.refresh_tickets(&self.reconciled_graph()?)?;
        tx.commit()?;
        Ok(Some(ready))
    }
    fn builder_eligible(&self, id: &AttemptId, revision: &str) -> Result<bool> {
        use tomte_core::{attempt::AttemptState, review::ReviewRoundState};
        let current: bool = self.store.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM attempt_specs WHERE attempt_id=?1 AND spec_oid=?2)",
            params![id.as_str(), revision],
            |r| r.get(0),
        )?;
        if !current || !self.store.scheduler_owned(id)? {
            return Ok(false);
        }
        let report = crate::status::attempt_report(&self.store, id.clone())?;
        if report.attempt.budget().remaining_launches() == 0
            || report.setup_failed.is_some()
            || !report.view().unresolved_intents().is_empty()
        {
            return Ok(false);
        }
        if report.launches.is_empty() {
            return Ok(report.attempt.state() == &AttemptState::Active);
        }
        let Some(round) = &report.review_round else {
            return Ok(false);
        };
        let ReviewRoundState::ReplacementAdmitted(admission) = round.state() else {
            return Ok(false);
        };
        let generation = crate::lanes::generation(round, ReviewRole::Builder)?;
        Ok(
            matches!(report.attempt.state(), AttemptState::PreparedForHuman(_))
                && tomte_core::evidence::EvidenceBinding::current(report.view().change).as_ref()
                    == Some(round.binding())
                && !report.launches.iter().any(|l| l.generation() == generation)
                && self
                    .store
                    .permits(self.config.permits)?
                    .drained(admission.obsolete()),
        )
    }
    fn refresh_tickets(&self, graph: &TaskGraph) -> Result<BTreeSet<String>> {
        let db = &self.store.conn;
        let mut eligible = BTreeMap::new();
        if self.host_ready(&BTreeSet::from([Resource::Heavy]))? && self.lane_slot_available(&[])? {
            let mut base = self.base(&self.git)?;
            let landings = self.landings(&self.git, &mut base)?;
            for (task, rev) in self.store.task_heads()? {
                let spec = self.show(&task)?.spec;
                if spec.tombstone.is_some()
                    || graph.ready(&TaskId::new(&task)?, &base, &landings).is_err()
                {
                    continue;
                }
                if let Some(id) = self.store.attempts(&task)?.first()
                    && !self.builder_eligible(id, &rev)?
                {
                    continue;
                }
                eligible.insert(task, (rev, spec.policy.write_paths));
            }
        }
        let old = db
            .prepare("SELECT task_id,spec_oid FROM conflict_tickets ORDER BY ticket")?
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (task, rev) in old {
            if eligible.get(&task).is_none_or(|(r, _)| r != &rev) {
                db.execute("DELETE FROM conflict_tickets WHERE task_id=?1", [task])?;
            }
        }
        for (task, (rev, _)) in &eligible {
            db.execute("INSERT INTO conflict_tickets(task_id,spec_oid) SELECT ?1,?2 WHERE NOT EXISTS(SELECT 1 FROM conflict_tickets WHERE task_id=?1)",params![task,rev])?;
        }
        let mut ahead = held_paths(db)?;
        let mut ready = BTreeSet::new();
        for row in db
            .prepare("SELECT task_id FROM conflict_tickets ORDER BY ticket")?
            .query_map([], |r| r.get::<_, String>(0))?
        {
            let task = row?;
            let (_, paths) = eligible
                .get(&task)
                .ok_or_else(|| Error::Invalid("stale conflict ticket".into()))?;
            if !ahead.iter().any(|p| paths.conflicts(p)) {
                ready.insert(task);
            }
            ahead.push(paths.clone());
        }
        Ok(ready)
    }
    /// Called inside the IMMEDIATE registration transaction, after staging and before spawn.
    pub(crate) fn guard_task_launch(&self, launch: &Launch, claims: &LaunchClaims) -> Result<()> {
        let db = &self.store.conn;
        let Some(shift) = self.store.running_shift()? else {
            if self.store.scheduler_owned(launch.attempt())? {
                return Err(Error::Admission(
                    "scheduler launch requires a running shift".into(),
                ));
            }
            return Ok(());
        };
        let role = claims
            .artifact_role
            .ok_or_else(|| Error::Admission("unassigned launch refused during shift".into()))?;
        if !self.store.scheduler_owned(launch.attempt())? {
            return Err(Error::Admission(
                "owner launch refused during unattended shift".into(),
            ));
        }
        let task:String=db.query_row("SELECT a.task_id FROM attempts a JOIN attempt_specs s USING(attempt_id) JOIN task_deps d ON a.task_id=d.task_id AND s.spec_oid=d.spec_oid WHERE a.attempt_id=?1",[launch.attempt().as_str()],|r|r.get(0)).optional()?.ok_or_else(||Error::Admission("task revision missing or superseded".into()))?;
        let graph = self.reconciled_graph()?;
        if self.show(&task)?.spec.tombstone.is_some()
            || self.store.journaled_attempt(launch.attempt())?.is_none()
        {
            return Err(Error::Admission("task removed or missing budget".into()));
        }
        if role == ReviewRole::Builder {
            if !self.refresh_tickets(&graph)?.contains(&task) {
                return Err(Error::Admission(
                    "task not eligible or waiting on earlier conflict".into(),
                ));
            }
            let dirs = crate::manifest::LaunchDirs::new(
                &self.home().join(crate::supervisor::LAUNCHES_DIR),
                launch.id(),
            );
            let git = Git::open(&dirs.work)?;
            let mut base = self.base(&git)?;
            let landed = self.landings(&git, &mut base)?;
            graph
                .ready(&TaskId::new(&task)?, &base, &landed)
                .map_err(|e| Error::Admission(format!("staged base not ready: {e:?}")))?;
            let revisions = self
                .store
                .task_heads()?
                .into_iter()
                .collect::<BTreeMap<_, _>>();
            db.execute(
                "INSERT INTO dag_snapshots VALUES(?1,?2,?3)",
                params![
                    launch.id().as_str(),
                    base.oid.as_str(),
                    serde_json::to_string(&revisions).map_err(|e| Error::Invalid(e.to_string()))?
                ],
            )?;
            db.execute("DELETE FROM conflict_tickets WHERE task_id=?1", [task])?;
        }
        if !self.host_ready(&claims.resources)? {
            return Err(Error::Admission(
                "fresh healthy telemetry and clear host required".into(),
            ));
        }
        let now = LinuxReader::default().now()?;
        if db.execute("UPDATE shifts SET spent=spent+1 WHERE id=?1 AND spent<max_launches AND boot_id=?2 AND deadline>?3",params![shift,now.boot_id.as_str(),sql_int("elapsed",now.elapsed_ms)?])?!=1{return Err(Error::Admission("shift limit reached".into()));}
        db.execute(
            "INSERT OR IGNORE INTO shift_attempts VALUES(?1,?2)",
            params![shift, launch.attempt().as_str()],
        )?;
        Ok(())
    }
}
impl Store {
    pub(crate) fn running_shift(&self) -> Result<Option<i64>> {
        Ok(self
            .conn
            .query_row("SELECT id FROM shifts WHERE state='running'", [], |r| {
                r.get(0)
            })
            .optional()?)
    }
    pub(crate) fn shift_member(&self, id: &AttemptId) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM shift_attempts WHERE attempt_id=?1)",
            [id.as_str()],
            |r| r.get(0),
        )?)
    }
}
fn parse(s: &str) -> Result<WritePathSet> {
    serde_json::from_str(s).map_err(|e| Error::Invalid(e.to_string()))
}
fn held_paths(db: &Connection) -> Result<Vec<WritePathSet>> {
    db.prepare("SELECT s.write_paths FROM builder_grants g JOIN lane_leases l USING(worker_id) JOIN attempt_specs s USING(attempt_id) WHERE NOT EXISTS(SELECT 1 FROM confirmed_launch_absence a WHERE a.launch_id=g.launch_id) UNION ALL SELECT '[]' FROM legacy_scopes l WHERE NOT EXISTS(SELECT 1 FROM confirmed_launch_absence a WHERE a.launch_id=l.launch_id)")?.query_map([],|r|r.get::<_,String>(0))?.map(|r|parse(&r?)).collect()
}
pub(super) fn reserve_paths(tx: &Connection, launch: &Launch, claims: &LaunchClaims) -> Result<()> {
    if claims.artifact_role != Some(ReviewRole::Builder) {
        return Ok(());
    }
    let spec=tx.query_row("SELECT s.write_paths,s.spec_oid=d.spec_oid AND s.spec_oid=t.head_oid FROM attempt_specs s JOIN attempts a USING(attempt_id) LEFT JOIN task_specs t USING(task_id) LEFT JOIN task_deps d USING(task_id) WHERE attempt_id=?1",[launch.attempt().as_str()],|r|Ok((r.get::<_,String>(0)?,r.get::<_,Option<bool>>(1)?))).optional()?;
    let Some((paths, current)) = spec else {
        return Err(Error::Admission(
            "builder has no pinned task specification".into(),
        ));
    };
    if current != Some(true) {
        return Err(Error::Admission("stale task revision".into()));
    }
    let requested = parse(&paths)?;
    if held_paths(tx)?.iter().any(|p| requested.conflicts(p)) {
        return Err(Error::Admission(
            "write paths reserved by another builder".into(),
        ));
    }
    let worker: i64 = tx.query_row(
        "INSERT INTO lane_leases(attempt_id) VALUES(?1) RETURNING worker_id",
        [launch.attempt().as_str()],
        |r| r.get(0),
    )?;
    tx.execute(
        "INSERT INTO builder_grants VALUES(?1,?2)",
        params![launch.id().as_str(), worker],
    )?;
    Ok(())
}

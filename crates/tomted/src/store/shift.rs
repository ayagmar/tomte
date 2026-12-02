//! Durable shift state. Each mutation also invalidates its topic in the cursor log.
use super::Store;
use crate::{Engine, Error, Result, control::ShiftCommand};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use tomte_core::{
    attempt::{AttemptEvent, AttemptState},
    ids::{AttemptId, BootId, CauseKey, Generation, HostId, LaunchId, OpId, Rationale, TaskId},
    schedule::ScopeId,
    shift::{
        BootInstant, Decision, DecisionEvent, Incident, IncidentEvent, IncidentKind,
        OutcomeReceipt, SafeDefault, Severity,
    },
};

pub(super) fn install_cursor_triggers(tx: &Connection) -> Result<()> {
    // Constant identifiers, never interpolated operator input. No raw evidence or prose in SSE.
    cursor_triggers(
        tx,
        &[
            "task_specs",
            "task_deps",
            "task_aliases",
            "decisions",
            "incidents",
            "host_cordons",
            "outcome_receipts",
            "lane_leases",
            "attempts",
            "attempt_events",
            "intents",
            "intent_events",
            "divergences",
            "launches",
            "launch_events",
            "changes",
            "change_events",
            "submissions",
            "evidence_records",
            "review_rounds",
            "resource_permits",
            "terminal_scope_absences",
            "active_launch_artifacts",
            "broker_poll_queue",
            "push_children",
            "push_boot_witnesses",
            "recording_gaps",
            "replay_capsules",
            "raw_records",
            "excerpts",
            "meta",
            "wait_ledger",
            "wait_clock",
        ],
    )
}

pub(super) fn cursor_triggers(tx: &Connection, tables: &[&str]) -> Result<()> {
    for table in tables {
        for op in ["INSERT", "UPDATE", "DELETE"] {
            tx.execute_batch(&format!("CREATE TRIGGER cursor_{table}_{op} AFTER {op} ON {table} BEGIN INSERT INTO sse_events(epoch,topic) SELECT epoch,'{table}' FROM sse_epoch; END;"))?;
        }
    }
    Ok(())
}

pub(super) fn instant() -> Option<BootInstant> {
    use crate::telemetry::{LinuxReader, Reader};
    LinuxReader::default().now().ok()
}
pub(super) fn text(value: String) -> Result<Rationale> {
    Rationale::new(value).map_err(|e| Error::Invalid(format!("invalid operator text: {e:?}")))
}
fn refused(why: impl std::fmt::Debug) -> Error {
    Error::Admission(format!("shift transition refused: {why:?}"))
}

impl Engine {
    pub fn shift_command(&mut self, command: ShiftCommand) -> Result<Value> {
        self.store.shift_command(command)
    }
}
impl Store {
    /// A restored backup forks the history even if the next cursor number matches.
    pub(crate) fn fork_cursor_epoch(&mut self) -> Result<()> {
        self.immediate(|s| {
            s.conn.execute("DELETE FROM sse_events", [])?;
            s.conn
                .execute("UPDATE sse_epoch SET epoch=lower(hex(randomblob(16)))", [])?;
            s.conn.execute(
                "INSERT INTO sse_events(epoch,topic) SELECT epoch,'restore' FROM sse_epoch",
                [],
            )?;
            Ok(())
        })
    }

    /// Reads caller-selected state and the durable high-water mark from one WAL snapshot.
    pub fn shift_snapshot<T>(
        &self,
        read: impl FnOnce(&Self) -> Result<T>,
    ) -> Result<(T, String, u64)> {
        let tx = self.conn.unchecked_transaction()?;
        let (epoch,cursor)=tx.query_row("SELECT epoch,coalesce((SELECT seq FROM sqlite_sequence WHERE name='sse_events'),0) FROM sse_epoch",[],|r|Ok((r.get(0)?,r.get(1)?)))?;
        let state = read(self)?;
        tx.commit()?;
        Ok((
            state,
            epoch,
            super::attempt_events::sql_uint("cursor", cursor)?,
        ))
    }
    pub fn allocate_worker(&mut self, attempt: &AttemptId) -> Result<u64> {
        super::attempt_events::sql_uint(
            "worker id",
            self.conn.query_row(
                "INSERT INTO lane_leases(attempt_id) VALUES(?1) RETURNING worker_id",
                [attempt.as_str()],
                |r| r.get(0),
            )?,
        )
    }
    pub fn record_receipt(&self, id: &str, receipt: &OutcomeReceipt) -> Result<()> {
        tomte_core::record::check_identifier(id)?;
        let record = serde_json::to_string(receipt).map_err(|e| Error::Invalid(e.to_string()))?;
        super::guard_structured("outcome receipt", &record)?;
        self.conn.execute(
            "INSERT INTO outcome_receipts(receipt_id,record) VALUES(?1,?2)",
            params![id, record],
        )?;
        Ok(())
    }
    /// Expire undeliverable steering and record the receipt under the transition's writer lock.
    pub(super) fn after_attempt_transition(
        &self,
        id: &AttemptId,
        state: &AttemptState,
        previous_seq: u64,
    ) -> Result<()> {
        use tomte_core::{
            change::ChangeState,
            ids::Oid,
            shift::{ReceiptEvidence, ReceiptState},
        };
        if state.is_terminal() {
            self.conn.execute("UPDATE steering SET state='expired' WHERE attempt_id=?1 AND state IN ('pending','bound')",[id.as_str()])?;
        }
        let final_state = match state {
            AttemptState::Succeeded => ReceiptState::Succeeded,
            AttemptState::Exhausted => ReceiptState::Exhausted,
            AttemptState::Parked(_) => ReceiptState::Parked,
            _ => return Ok(()),
        };
        let spec = self.conn.query_row(
            "SELECT a.rowid,a.task_id,s.spec_oid FROM attempts a JOIN attempt_specs s USING(attempt_id) WHERE attempt_id=?1",
            [id.as_str()], |r| Ok((r.get::<_,i64>(0)?,r.get::<_,String>(1)?, r.get::<_,String>(2)?)),
        ).optional()?;
        // Never attribute a pre-v14 attempt to a spec edited after it started.
        let Some((row, task, oid)) = spec else {
            return Ok(());
        };
        let report = crate::status::attempt_report(self, id.clone())?;
        let receipt_id = if report.journaled {
            format!("attempt:{row}:{}", previous_seq.saturating_add(1))
        } else {
            format!("attempt:{row}:{final_state:?}")
        };
        if !report.journaled
            && self.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM outcome_receipts WHERE receipt_id=?1)",
                [&receipt_id],
                |r| r.get::<_, bool>(0),
            )?
        {
            return Ok(());
        }
        let view = report.view();
        let candidate = view.change.state().candidate();
        let mut evidence = Vec::<ReceiptEvidence>::new();
        for row in self
            .conn
            // Parallel CI and review can arrive in either order. The same set
            // of attributed observations must serialize to the same receipt.
            .prepare("SELECT evidence FROM receipt_evidence WHERE attempt_id=?1 ORDER BY evidence")?
            .query_map([id.as_str()], |r| r.get::<_, String>(0))?
        {
            evidence.push(serde_json::from_str(&row?).map_err(|e| Error::Invalid(e.to_string()))?);
        }
        let receipt = OutcomeReceipt {
            task_id: TaskId::new(task)?,
            spec_oid: Oid::parse(&oid).map_err(|_| refused("invalid pinned spec OID"))?,
            final_state,
            pr_number: candidate.map(|c| c.pr_number.0),
            head_oid: candidate.map(|c| c.pr_head_oid.clone()).or_else(|| report.submissions.first().map(|s|s.submission.candidate.clone())),
            landed_oid: match view.change.state() {
                ChangeState::LandedMatchingCandidate {landing,..} | ChangeState::LandedModifiedExternally {landing,..} => Some(landing.landed_sha.clone()), _ => None
            },
            evidence,
            launches_spent: if report.journaled {report.attempt.budget().launches_used()} else {report.launches.len()},
            reworks_spent: report.attempt.budget().reworks_used(),
            open_decisions: self.conn.prepare("SELECT decision_id FROM decisions WHERE attempt_id=?1 AND status='open' ORDER BY decision_id")?.query_map([id.as_str()],|r|r.get(0))?.collect::<rusqlite::Result<_>>()?,
            open_incidents: self.conn.prepare("SELECT incident_id FROM incidents WHERE status!='resolved' ORDER BY incident_id")?.query_map([],|r|r.get(0))?.collect::<rusqlite::Result<_>>()?,
            why_summary: match report.park_ack(self)? {
                Some(reason)=>format!("Parked: {reason}"),None=>report.attempt.why(&view).reason.to_string()
            },
        };
        self.record_receipt(&receipt_id, &receipt)
    }
    pub fn open_decision(
        &mut self,
        id: &str,
        attempt: &AttemptId,
        deadline: &BootInstant,
    ) -> Result<()> {
        tomte_core::record::check_identifier(id)?;
        self.immediate(|s| {
            let journal = super::attempt_events::load_v6(&s.conn, attempt)?;
            if journal.attempt.state().is_terminal() {
                return Err(refused("cannot open a decision on a terminal attempt"));
            }
            let elapsed = super::attempt_events::sql_int("deadline", deadline.elapsed_ms)?;
            s.conn.execute(
                "INSERT INTO decisions(decision_id,attempt_id,boot_id,deadline_elapsed_ms,status)
                 VALUES(?1,?2,?3,?4,'open')",
                params![id, attempt.as_str(), deadline.boot_id.as_str(), elapsed],
            )?;
            Ok(())
        })
    }
    pub fn open_incident(
        &mut self,
        id: &str,
        severity: Severity,
        kind: &IncidentKind,
    ) -> Result<()> {
        tomte_core::record::check_identifier(id)?;
        let (label, entity, generation) = match kind {
            IncidentKind::ReapUnconfirmed(s) => (
                "reap_unconfirmed",
                s.launch.as_str(),
                Some(super::attempt_events::sql_int(
                    "generation",
                    s.generation.0,
                )?),
            ),
            IncidentKind::OutcomeUnknown(op) => ("outcome_unknown", op.as_str(), None),
            IncidentKind::Other(t) => ("other", t.as_str(), None),
        };
        let level = match severity {
            Severity::Critical => "critical",
            Severity::Warning => "warning",
        };
        self.conn.execute("INSERT INTO incidents(incident_id,severity,kind,entity,generation,status) VALUES(?1,?2,?3,?4,?5,'open')",params![id,level,label,entity,generation])?;
        Ok(())
    }
    pub fn answer_decision(
        &mut self,
        id: &str,
        choice: String,
        rationale: Option<String>,
        clock: impl FnOnce() -> Option<BootInstant>,
    ) -> Result<Value> {
        self.immediate(|s| s.answer_locked(id, choice, rationale, clock()))
    }
    pub(super) fn answer_locked(
        &self,
        id: &str,
        choice: String,
        rationale: Option<String>,
        now: Option<BootInstant>,
    ) -> Result<Value> {
        self.transition_decision(
            id,
            || {
                Ok(DecisionEvent::Answer {
                    choice: text(choice)?,
                    rationale: text(rationale.unwrap_or_else(|| "No rationale supplied".into()))?,
                })
            },
            now,
        )
    }

    /// Observe the clock under the write lock. Only read operator input for an open, unexpired question.
    pub fn apply_decision(
        &mut self,
        id: &str,
        event: DecisionEvent,
        clock: impl FnOnce() -> Option<BootInstant>,
    ) -> Result<Value> {
        self.immediate(|s| s.transition_decision(id, || Ok(event), clock()))
    }

    /// Sample the boot clock under the write lock. Absence of a clock is a discontinuity.
    pub fn sweep_decisions(
        &mut self,
        clock: impl FnOnce() -> Option<BootInstant>,
    ) -> Result<usize> {
        self.immediate(|s| {
            let now = clock();
            let boot = now.as_ref().map(|n| n.boot_id.as_str());
            let elapsed = now.as_ref().map(|n| super::attempt_events::sql_int("elapsed", n.elapsed_ms)).transpose()?;
            let ids = s.conn.prepare("SELECT decision_id FROM decisions WHERE status='open' AND (boot_id IS NOT ?1 OR deadline_elapsed_ms<=?2) ORDER BY decision_id")?.query_map(params![boot, elapsed], |r| r.get::<_,String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
            for id in &ids { s.transition_decision(id, || Ok(DecisionEvent::Tick), now.clone())?; }
            Ok(ids.len())
        })
    }

    fn transition_decision(
        &self,
        id: &str,
        event: impl FnOnce() -> Result<DecisionEvent>,
        now: Option<BootInstant>,
    ) -> Result<Value> {
        let (attempt,status,boot,elapsed): (String,String,String,i64) = self.conn.query_row(
                "SELECT attempt_id,status,boot_id,deadline_elapsed_ms FROM decisions WHERE decision_id=?1",
                [id], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)),
            )?;
        if status != "open" {
            return Err(refused("decision is terminal"));
        }
        let mut state = Decision::Open {
            deadline: BootInstant {
                boot_id: BootId::new(boot)?,
                elapsed_ms: super::attempt_events::sql_uint("deadline", elapsed)?,
            },
            default: SafeDefault::ParkAttempt,
        };
        let effect = match state.apply(now.as_ref(), DecisionEvent::Tick) {
            Err(tomte_core::shift::DecisionRefusal::NotDue) => state.apply(now.as_ref(), event()?),
            outcome => outcome,
        }
        .map_err(refused)?;
        let (status, choice, rationale) = match &state {
            Decision::Answered { choice, rationale } => {
                ("answered", Some(choice.as_str()), Some(rationale.as_str()))
            }
            Decision::ExpiredDefaulted(_) => ("expired_defaulted", None, None),
            Decision::Cancelled => ("cancelled", None, None),
            Decision::Open { .. } => return Err(refused("decision remained open")),
        };
        self.conn.execute("UPDATE decisions SET status=?2,choice=?3,rationale=?4,version=version+1 WHERE decision_id=?1",params![id,status,choice,rationale])?;
        if let Some(SafeDefault::ParkAttempt) = effect {
            let attempt = AttemptId::new(attempt)?;
            let already_parking = self.journaled_attempt(&attempt)?.is_some_and(|a| {
                matches!(
                    a.state(),
                    AttemptState::Parked(_)
                        | AttemptState::DrainingLaunch(tomte_core::attempt::DrainTarget::Parked(_))
                )
            });
            if !already_parking {
                // A live Launch enters the normal durable park drain. Scheduler drives stop and confirmed absence.
                self.transition_attempt(
                    &attempt,
                    AttemptEvent::OwnerParked,
                    Some("decision deadline expired".into()),
                    crate::ids::now_ms(),
                )?;
            }
        }
        Ok(json!({"decision":id,"status":status}))
    }
    pub(super) fn clear_cause(&self, host: &str, capability: &str, cause: &str) -> Result<Value> {
        if cause.starts_with("auto:") {
            return Err(refused("reserved automatic cause"));
        }
        let n=self.conn.execute("DELETE FROM host_cordons WHERE host_id=?1 AND capability=?2 AND cause_key=?3 AND state='manual'",params![host,capability,cause])?;
        if n == 0 {
            return Err(refused("no matching manual cause"));
        }
        Ok(json!({"host":host,"capability":capability,"cleared":cause}))
    }
    fn incident(&mut self, id: &str, input: IncidentInput) -> Result<Value> {
        self.immediate(|s| s.transition_incident(id, input))
    }

    pub(super) fn transition_incident(&self, id: &str, input: IncidentInput) -> Result<Value> {
        let (status,level,kind,entity,generation,note) = self.conn.query_row(
            "SELECT status,severity,kind,entity,generation,note FROM incidents WHERE incident_id=?1",
            [id], |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,String>(3)?,r.get::<_,Option<i64>>(4)?,r.get::<_,Option<String>>(5)?)),
        )?;
        let kind = match kind.as_str() {
            "reap_unconfirmed" => IncidentKind::ReapUnconfirmed(ScopeId {
                launch: LaunchId::new(entity)?,
                generation: Generation(super::attempt_events::sql_uint(
                    "generation",
                    generation.ok_or_else(|| refused("missing generation"))?,
                )?),
            }),
            "outcome_unknown" => IncidentKind::OutcomeUnknown(OpId::new(entity)?),
            "other" => IncidentKind::Other(TaskId::new(entity)?),
            _ => return Err(refused("unknown incident kind")),
        };
        let severity = match level.as_str() {
            "critical" => Severity::Critical,
            "warning" => Severity::Warning,
            _ => return Err(refused("unknown severity")),
        };
        let mut incident = match status.as_str() {
            "open" => Incident::Open {
                severity,
                kind: kind.clone(),
            },
            "acknowledged" => Incident::Acknowledged {
                severity,
                kind: kind.clone(),
                note: text(note.ok_or_else(|| refused("missing note"))?)?,
            },
            _ => return Err(refused("incident is terminal")),
        };
        match input {
            IncidentInput::Ack(note) => incident.apply(IncidentEvent::Acknowledge(note)),
            IncidentInput::Resolve(resolution) => {
                let permits = self.permits(Default::default())?;
                let intent = if let IncidentKind::OutcomeUnknown(op) = kind {
                    self.intent(&op)?
                } else {
                    None
                };
                incident.apply(IncidentEvent::Resolve {
                    resolution,
                    permits: &permits,
                    intents: intent.as_slice(),
                })
            }
        }
        .map_err(refused)?;
        let (status, note, resolution) = match incident {
            Incident::Acknowledged { note, .. } => ("acknowledged", Some(note), None),
            Incident::Resolved { resolution, .. } => ("resolved", None, Some(resolution)),
            Incident::Open { .. } => return Err(refused("incident remained open")),
        };
        self.conn.execute("UPDATE incidents SET status=?2,note=coalesce(?3,note),resolution=?4,version=version+1 WHERE incident_id=?1",params![id,status,note.as_ref().map(Rationale::as_str),resolution.as_ref().map(Rationale::as_str)])?;
        Ok(json!({"incident":id,"status":status}))
    }
    pub fn shift_command(&mut self, command: ShiftCommand) -> Result<Value> {
        match command {
            ShiftCommand::Answer {
                decision,
                choice,
                rationale,
            } => self.answer_decision(&decision, choice, rationale, instant),
            ShiftCommand::Acknowledge { incident, note } => {
                self.incident(&incident, IncidentInput::Ack(text(note)?))
            }
            ShiftCommand::ResolveIncident {
                incident,
                resolution,
            } => self.incident(&incident, IncidentInput::Resolve(text(resolution)?)),
            ShiftCommand::SetCordon {
                host,
                capability,
                cause,
            } => {
                if cause.starts_with("auto:") {
                    return Err(refused("reserved automatic cause"));
                }
                HostId::new(&host)?;
                CauseKey::new(&cause)?;
                let now = instant().ok_or_else(|| refused("boot time unavailable"))?;
                let n=self.conn.execute(
                    "INSERT INTO host_cordons VALUES(?1,?2,?3,'manual',?4,?5,NULL,
                        coalesce((SELECT seq FROM sqlite_sequence WHERE name='sse_events'),0)+1)
                     ON CONFLICT(host_id,capability,cause_key) DO UPDATE SET
                        asserted_boot_id=excluded.asserted_boot_id,asserted_elapsed_ms=excluded.asserted_elapsed_ms,
                        version=excluded.version WHERE state='manual'",
                    params![host,capability,cause,now.boot_id.as_str(),super::attempt_events::sql_int("elapsed",now.elapsed_ms)?],
                )?;
                if n == 0 {
                    return Err(refused("automatic cooldown is active"));
                }
                Ok(json!({"host":host,"capability":capability,"cause":cause,"state":"manual"}))
            }
            ShiftCommand::ClearCordon {
                host,
                capability,
                cause,
            } => self.clear_cause(&host, &capability, &cause),
            ShiftCommand::ListReceipts { task } => {
                let mut stmt=self.conn.prepare("SELECT receipt_id,record FROM outcome_receipts WHERE ?1 IS NULL OR task_id=?1 ORDER BY receipt_id")?;
                let rows = stmt
                    .query_map([task], receipt_row)?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(Value::Array(rows))
            }
            ShiftCommand::ShowReceipt { receipt } => Ok(self.conn.query_row(
                "SELECT receipt_id,record FROM outcome_receipts WHERE receipt_id=?1",
                [receipt],
                receipt_row,
            )?),
        }
    }
}
pub(super) enum IncidentInput {
    Ack(Rationale),
    Resolve(Rationale),
}
fn receipt_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    let id: String = r.get(0)?;
    let record: String = r.get(1)?;
    let receipt: OutcomeReceipt = serde_json::from_str(&record).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(1, rusqlite::types::Type::Text, Box::new(e))
    })?;
    Ok(json!({"receipt_id":id,"receipt":receipt}))
}

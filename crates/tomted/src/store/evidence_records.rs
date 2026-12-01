//! Evidence history (S2-03): `evidence_records` keeps every trusted CI
//! observation and review ingestion, keyed by its exact binding, and never
//! a compiled verdict on its own. Reads recompile through `tomte_core`:
//! the CI projection is `CiLane` replayed over the binding's observations in
//! arrival order, and a review record is `ReviewObservation::compile` over
//! the trusted inputs captured at ingestion. Supersession is computed on
//! read against the Attempt's stored Change, never a caller-held one, so a
//! binding that stopped being current never yields current evidence,
//! whatever arrived for it later. The review lane's current record is the
//! latest ingestion on the binding.

use std::collections::BTreeMap;
use std::num::NonZeroU64;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use tomte_core::change::{CandidateEpoch, Change};
use tomte_core::evidence::{
    CiGate, CiLane, DraftCiObservation, DraftCiPolicy, EvidenceBinding, EvidenceRecord,
    LeafVerdict, ReviewAssignment, ReviewObservation, ReviewRole, ReviewVerdict, SeatId,
    TestedPair,
};
use tomte_core::fence::{Admission, FenceTable};
use tomte_core::ids::{AttemptId, Generation, LaunchId, Oid, PrNumber, Repo};
use tomte_core::schedule::ScopeId;

use super::Store;
use super::attempt_events::{sql_int, sql_uint};
use super::recording::guard_structured;
use crate::error::{Error, Result};

/// A review report as ingested: the observation and the trusted inputs its
/// compilation read (the sender's registered assignments, the builder
/// assignment and the fence decision at ingestion), so a replay compiles
/// the same verdict without trusting a stored one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewIngestion {
    observation: ReviewObservation,
    sender: ScopeId,
    registered: Vec<ReviewAssignment>,
    builder: ReviewAssignment,
    admitted: bool,
}

impl ReviewIngestion {
    /// Captures what [`ReviewObservation::compile`] reads at ingestion.
    /// `sender` is the authenticated Launch and generation; `assignments`
    /// and `builder` are the supervisor's registrations, never the report.
    pub fn new(
        observation: ReviewObservation,
        sender: ScopeId,
        assignments: &[ReviewAssignment],
        builder: ReviewAssignment,
        fences: &FenceTable,
    ) -> Self {
        let registered = assignments
            .iter()
            .filter(|a| a.launch_id == sender.launch && a.generation == sender.generation)
            .cloned()
            .collect();
        let r = &observation.assignment;
        let admitted = fences.admit(&r.launch_id, r.generation) == Admission::Admitted;
        Self {
            observation,
            sender,
            registered,
            builder,
            admitted,
        }
    }

    /// A stop, nonzero exit or unconfirmed reap disqualifies the captured
    /// report without discarding its sender and claimed verdict from history.
    pub(crate) fn disqualify(&mut self) {
        self.admitted = false;
    }

    /// The binding the report claims evidence for.
    pub fn binding(&self) -> &EvidenceBinding {
        &self.observation.assignment.binding
    }

    /// The compiled record, as at ingestion.
    pub fn compile(&self) -> EvidenceRecord {
        let mut fences = FenceTable::at_startup();
        if self.admitted {
            let r = &self.observation.assignment;
            // A fresh table authorizes any generation; a refusal would only
            // leave the report unadmitted, which compiles to `Unknown`.
            if fences.authorize(&r.launch_id, r.generation).is_err() {
                fences = FenceTable::at_startup();
            }
        }
        self.observation
            .compile(&self.sender, &self.registered, &self.builder, &fences)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct BindingDto {
    repo: String,
    pr_number: u64,
    head_oid: String,
    base_oid: String,
    epoch: u64,
}

pub(super) fn binding_out(b: &EvidenceBinding) -> BindingDto {
    BindingDto {
        repo: b.repo.to_string(),
        pr_number: b.pr_number.0,
        head_oid: b.head_oid.to_string(),
        base_oid: b.base_oid.to_string(),
        epoch: b.epoch.0,
    }
}

pub(super) fn binding_in(b: BindingDto) -> std::result::Result<EvidenceBinding, String> {
    Ok(EvidenceBinding {
        repo: Repo::new(b.repo).map_err(id_err)?,
        pr_number: PrNumber(b.pr_number),
        head_oid: oid_in(&b.head_oid)?,
        base_oid: oid_in(&b.base_oid)?,
        epoch: CandidateEpoch(b.epoch),
    })
}

pub(super) fn oid_in(text: &str) -> std::result::Result<Oid, String> {
    Oid::parse(text).map_err(|e| format!("{e:?}"))
}

pub(super) fn id_err(e: tomte_core::ids::InvalidId) -> String {
    format!("{e:?}")
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum TestedDto {
    Direct {
        head: String,
        base: String,
    },
    VerifiedMerge {
        merge: String,
        head: String,
        base: String,
    },
    Unverified,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum LeafDto {
    Passed,
    Failed,
    Pending,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum GateDto {
    Passed,
    DraftPolicyRefused,
    Failed,
    Pending,
}

/// Leaves as a list, so the structured-record guard reads their names.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct NamedLeafDto {
    name: String,
    verdict: LeafDto,
}

/// A CI observation; binding and run keys live in their columns.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CiDto {
    tested: TestedDto,
    producer: String,
    workflow: String,
    trusted_observer: bool,
    leaves: Vec<NamedLeafDto>,
    gate: GateDto,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RoleDto {
    Builder,
    Reviewer,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum VerdictDto {
    Unknown,
    Pass,
    Findings,
    BuilderClaim,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AssignmentDto {
    binding: BindingDto,
    launch_id: String,
    generation: u64,
    role: RoleDto,
    seat: u64,
    isolated_workspace: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ScopeDto {
    launch_id: String,
    generation: u64,
}

/// A review ingestion; the reported assignment's binding is the row's.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReviewDto {
    launch_id: String,
    generation: u64,
    role: RoleDto,
    seat: u64,
    isolated_workspace: String,
    verdict: VerdictDto,
    sender: ScopeDto,
    registered: Vec<AssignmentDto>,
    builder: AssignmentDto,
    admitted: bool,
}

fn tested_out(t: &TestedPair) -> TestedDto {
    match t {
        TestedPair::Direct { head, base } => TestedDto::Direct {
            head: head.to_string(),
            base: base.to_string(),
        },
        TestedPair::VerifiedMerge { merge, head, base } => TestedDto::VerifiedMerge {
            merge: merge.to_string(),
            head: head.to_string(),
            base: base.to_string(),
        },
        TestedPair::Unverified => TestedDto::Unverified,
    }
}

fn tested_in(t: TestedDto) -> std::result::Result<TestedPair, String> {
    Ok(match t {
        TestedDto::Direct { head, base } => TestedPair::Direct {
            head: oid_in(&head)?,
            base: oid_in(&base)?,
        },
        TestedDto::VerifiedMerge { merge, head, base } => TestedPair::VerifiedMerge {
            merge: oid_in(&merge)?,
            head: oid_in(&head)?,
            base: oid_in(&base)?,
        },
        TestedDto::Unverified => TestedPair::Unverified,
    })
}

fn leaf_out(v: LeafVerdict) -> LeafDto {
    match v {
        LeafVerdict::Passed => LeafDto::Passed,
        LeafVerdict::Failed => LeafDto::Failed,
        LeafVerdict::Pending => LeafDto::Pending,
    }
}

fn leaf_in(v: LeafDto) -> LeafVerdict {
    match v {
        LeafDto::Passed => LeafVerdict::Passed,
        LeafDto::Failed => LeafVerdict::Failed,
        LeafDto::Pending => LeafVerdict::Pending,
    }
}

fn gate_out(g: CiGate) -> GateDto {
    match g {
        CiGate::Passed => GateDto::Passed,
        CiGate::DraftPolicyRefused => GateDto::DraftPolicyRefused,
        CiGate::Failed => GateDto::Failed,
        CiGate::Pending => GateDto::Pending,
    }
}

fn gate_in(g: GateDto) -> CiGate {
    match g {
        GateDto::Passed => CiGate::Passed,
        GateDto::DraftPolicyRefused => CiGate::DraftPolicyRefused,
        GateDto::Failed => CiGate::Failed,
        GateDto::Pending => CiGate::Pending,
    }
}

fn role_out(r: ReviewRole) -> RoleDto {
    match r {
        ReviewRole::Builder => RoleDto::Builder,
        ReviewRole::Reviewer => RoleDto::Reviewer,
    }
}

fn role_in(r: RoleDto) -> ReviewRole {
    match r {
        RoleDto::Builder => ReviewRole::Builder,
        RoleDto::Reviewer => ReviewRole::Reviewer,
    }
}

fn verdict_out(v: ReviewVerdict) -> VerdictDto {
    match v {
        ReviewVerdict::Unknown => VerdictDto::Unknown,
        ReviewVerdict::Pass => VerdictDto::Pass,
        ReviewVerdict::Findings => VerdictDto::Findings,
        ReviewVerdict::BuilderClaim => VerdictDto::BuilderClaim,
    }
}

fn verdict_in(v: VerdictDto) -> ReviewVerdict {
    match v {
        VerdictDto::Unknown => ReviewVerdict::Unknown,
        VerdictDto::Pass => ReviewVerdict::Pass,
        VerdictDto::Findings => ReviewVerdict::Findings,
        VerdictDto::BuilderClaim => ReviewVerdict::BuilderClaim,
    }
}

fn seat_in(seat: u64) -> std::result::Result<SeatId, String> {
    NonZeroU64::new(seat)
        .map(SeatId)
        .ok_or_else(|| "seat 0".to_owned())
}

fn assignment_out(a: &ReviewAssignment) -> AssignmentDto {
    AssignmentDto {
        binding: binding_out(&a.binding),
        launch_id: a.launch_id.to_string(),
        generation: a.generation.0,
        role: role_out(a.role),
        seat: a.seat.0.get(),
        isolated_workspace: a.isolated_workspace.clone(),
    }
}

fn assignment_in(a: AssignmentDto) -> std::result::Result<ReviewAssignment, String> {
    Ok(ReviewAssignment {
        binding: binding_in(a.binding)?,
        launch_id: LaunchId::new(a.launch_id).map_err(id_err)?,
        generation: Generation(a.generation),
        role: role_in(a.role),
        seat: seat_in(a.seat)?,
        isolated_workspace: a.isolated_workspace,
    })
}

fn to_json<T: Serialize>(value: &T) -> Result<String> {
    let json = serde_json::to_string(value)
        .map_err(|e| Error::Invalid(format!("evidence record: {e}")))?;
    guard_structured("evidence record", &json)?;
    Ok(json)
}

fn encode_ci(o: &DraftCiObservation) -> Result<String> {
    to_json(&CiDto {
        tested: tested_out(&o.tested),
        producer: o.producer.clone(),
        workflow: o.workflow.clone(),
        trusted_observer: o.trusted_observer,
        leaves: o
            .leaves
            .iter()
            .map(|(name, v)| NamedLeafDto {
                name: name.clone(),
                verdict: leaf_out(*v),
            })
            .collect(),
        gate: gate_out(o.gate),
    })
}

fn decode_ci(row: Row) -> std::result::Result<DraftCiObservation, String> {
    let dto: CiDto = serde_json::from_str(&row.record).map_err(|e| e.to_string())?;
    let mut leaves = BTreeMap::new();
    for leaf in dto.leaves {
        if leaves.insert(leaf.name, leaf_in(leaf.verdict)).is_some() {
            return Err("duplicate leaf".into());
        }
    }
    Ok(DraftCiObservation {
        binding: row.binding,
        tested: tested_in(dto.tested)?,
        producer: dto.producer,
        workflow: dto.workflow,
        run_number: row.run_number,
        run_attempt: row.run_attempt,
        trusted_observer: dto.trusted_observer,
        leaves,
        gate: gate_in(dto.gate),
    })
}

fn encode_review(i: &ReviewIngestion) -> Result<String> {
    let r = &i.observation.assignment;
    to_json(&ReviewDto {
        launch_id: r.launch_id.to_string(),
        generation: r.generation.0,
        role: role_out(r.role),
        seat: r.seat.0.get(),
        isolated_workspace: r.isolated_workspace.clone(),
        verdict: verdict_out(i.observation.verdict),
        sender: ScopeDto {
            launch_id: i.sender.launch.to_string(),
            generation: i.sender.generation.0,
        },
        registered: i.registered.iter().map(assignment_out).collect(),
        builder: assignment_out(&i.builder),
        admitted: i.admitted,
    })
}

fn decode_review(row: Row) -> std::result::Result<ReviewIngestion, String> {
    let dto: ReviewDto = serde_json::from_str(&row.record).map_err(|e| e.to_string())?;
    if row.run_number.is_some() || row.run_attempt.is_some() {
        return Err("review row with CI run keys".into());
    }
    Ok(ReviewIngestion {
        observation: ReviewObservation {
            assignment: ReviewAssignment {
                binding: row.binding,
                launch_id: LaunchId::new(dto.launch_id).map_err(id_err)?,
                generation: Generation(dto.generation),
                role: role_in(dto.role),
                seat: seat_in(dto.seat)?,
                isolated_workspace: dto.isolated_workspace,
            },
            verdict: verdict_in(dto.verdict),
        },
        sender: ScopeId {
            launch: LaunchId::new(dto.sender.launch_id).map_err(id_err)?,
            generation: Generation(dto.sender.generation),
        },
        registered: dto
            .registered
            .into_iter()
            .map(assignment_in)
            .collect::<std::result::Result<_, _>>()?,
        builder: assignment_in(dto.builder)?,
        admitted: dto.admitted,
    })
}

/// One stored row, binding and run keys decoded from their columns.
struct Row {
    id: i64,
    binding: EvidenceBinding,
    run_number: Option<NonZeroU64>,
    run_attempt: Option<NonZeroU64>,
    record: String,
}

fn insert(
    conn: &Connection,
    binding: &EvidenceBinding,
    lane: &str,
    run: (Option<NonZeroU64>, Option<NonZeroU64>),
    record: &str,
    now: u64,
) -> Result<()> {
    conn.execute(
        "INSERT INTO evidence_records (repo, pr_number, head_oid, base_oid, epoch, lane,
                                       run_number, run_attempt, record, recorded_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            binding.repo.as_str(),
            sql_int("pr number", binding.pr_number.0)?,
            binding.head_oid.as_str(),
            binding.base_oid.as_str(),
            sql_int("epoch", binding.epoch.0)?,
            lane,
            run.0.map(|n| sql_int("run number", n.get())).transpose()?,
            run.1.map(|n| sql_int("run attempt", n.get())).transpose()?,
            record,
            sql_int("timestamp", now)?
        ],
    )?;
    Ok(())
}

fn rows(conn: &Connection, binding: &EvidenceBinding, lane: &str) -> Result<Vec<Row>> {
    let mut stmt = conn.prepare(
        "SELECT id, run_number, run_attempt, record FROM evidence_records
         WHERE repo = ?1 AND pr_number = ?2 AND head_oid = ?3 AND base_oid = ?4
           AND epoch = ?5 AND lane = ?6
         ORDER BY id",
    )?;
    let rows = stmt.query_map(
        params![
            binding.repo.as_str(),
            sql_int("pr number", binding.pr_number.0)?,
            binding.head_oid.as_str(),
            binding.base_oid.as_str(),
            sql_int("epoch", binding.epoch.0)?,
            lane
        ],
        |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Option<i64>>(1)?,
                r.get::<_, Option<i64>>(2)?,
                r.get::<_, String>(3)?,
            ))
        },
    )?;
    let run = |what: &str, v: Option<i64>| -> Result<Option<NonZeroU64>> {
        v.map(|n| {
            NonZeroU64::new(sql_uint(what, n)?)
                .ok_or_else(|| Error::Invalid(format!("stored {what} is 0")))
        })
        .transpose()
    };
    let mut out = Vec::new();
    for row in rows {
        let (id, run_number, run_attempt, record) = row?;
        out.push(Row {
            id,
            binding: binding.clone(),
            run_number: run("run number", run_number)?,
            run_attempt: run("run attempt", run_attempt)?,
            record,
        });
    }
    Ok(out)
}

fn corrupt(id: i64, detail: &str) -> Error {
    Error::Invalid(format!("evidence record {id}: {detail}"))
}

impl Store {
    /// Appends a trusted CI observation to its binding's history. Every
    /// observation is kept, including obsolete and unordered ones: the
    /// projection decides on replay.
    pub fn record_ci_observation(
        &mut self,
        observation: &DraftCiObservation,
        now: u64,
    ) -> Result<()> {
        self.immediate(|s| s.append_ci(observation, now))
    }

    pub(super) fn append_ci(&self, observation: &DraftCiObservation, now: u64) -> Result<()> {
        let json = encode_ci(observation)?;
        insert(
            &self.conn,
            &observation.binding,
            "ci",
            (observation.run_number, observation.run_attempt),
            &json,
            now,
        )
    }

    /// The CI projection of `binding` under `policy`, invalidated against
    /// the stored Change of `attempt`: a binding that is not that Change's
    /// current one never projects current evidence.
    pub fn ci_lane(
        &self,
        attempt: &AttemptId,
        binding: &EvidenceBinding,
        policy: &DraftCiPolicy,
    ) -> Result<CiLane> {
        let report = crate::status::attempt_report(self, attempt.clone())?;
        ci_projection(&self.conn, binding, policy, report.view().change)
    }

    /// Appends a review ingestion and returns its compiled record.
    pub fn record_review(
        &mut self,
        ingestion: &ReviewIngestion,
        now: u64,
    ) -> Result<EvidenceRecord> {
        let json = encode_review(ingestion)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let record = ingestion.compile();
        let mut evidence = tomte_core::shift::ReceiptEvidence::from(&record);
        let code = match record.verdict() {
            tomte_core::evidence::EvidenceVerdict::Review(ReviewVerdict::Pass) => "pass",
            tomte_core::evidence::EvidenceVerdict::Review(ReviewVerdict::Findings) => "changes",
            _ => "infra",
        };
        if let Some((prior, seat, workspace, frozen)) = tx
            .query_row(
                "SELECT s.result,s.seat,s.workspace,r.record FROM review_seats s JOIN review_rounds r USING(attempt_id,epoch) WHERE s.launch_id=?1",
                [ingestion.sender.launch.as_str()],
                |r| {
                    Ok((
                        r.get::<_, Option<String>>(0)?,
                        r.get::<_, u32>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                },
            )
            .optional()?
        {
            let round=super::review_rounds::decode(&frozen).map_err(Error::Invalid)?;
            let a = &ingestion.observation.assignment;
            if a.isolated_workspace != workspace
                || a.seat.0.get() != u64::from(seat)
                || a.launch_id != ingestion.sender.launch
                || a.generation != ingestion.sender.generation
                || a.generation!=crate::lanes::generation(&round, ReviewRole::Reviewer)?
                || round.binding()!=&a.binding
            {
                return Err(Error::Admission(
                    "obsolete or mismatched seat provenance".into(),
                ));
            }
            evidence.round_seat = Some(if seat == 1 {
                tomte_core::seat_review::SeatId::Primary
            } else {
                tomte_core::seat_review::SeatId::Secondary
            });
            if let Some(prior) = prior {
                return if prior == code {
                    Ok(record)
                } else {
                    Err(Error::Admission("conflicting frozen seat result".into()))
                };
            }
            tx.execute(
                "UPDATE review_seats SET result=?2 WHERE launch_id=?1",
                params![ingestion.sender.launch.as_str(), code],
            )?;
        }
        insert(&tx, ingestion.binding(), "review", (None, None), &json, now)?;
        let summary =
            serde_json::to_string(&evidence).map_err(|e| Error::Invalid(e.to_string()))?;
        super::guard_structured("review provenance", &summary)?;
        tx.execute("INSERT OR IGNORE INTO receipt_evidence SELECT attempt_id,?2 FROM launches WHERE launch_id=?1 AND EXISTS(SELECT 1 FROM attempt_specs s WHERE s.attempt_id=launches.attempt_id)",params![ingestion.sender.launch.as_str(),summary])?;
        tx.commit()?;
        Ok(record)
    }

    /// The review records of `binding`, oldest first, each recompiled from
    /// its ingestion and invalidated against the stored Change of `attempt`.
    pub fn review_evidence(
        &self,
        attempt: &AttemptId,
        binding: &EvidenceBinding,
    ) -> Result<Vec<EvidenceRecord>> {
        let report = crate::status::attempt_report(self, attempt.clone())?;
        reviews(&self.conn, binding, report.view().change)
    }
}

/// `binding`'s CI observations replayed in arrival order under `policy`,
/// then invalidated against `change`.
pub(super) fn ci_projection(
    conn: &Connection,
    binding: &EvidenceBinding,
    policy: &DraftCiPolicy,
    change: &Change,
) -> Result<CiLane> {
    let mut lane = CiLane::new(binding.clone(), policy.clone());
    for row in rows(conn, binding, "ci")? {
        let id = row.id;
        let observation = decode_ci(row).map_err(|e| corrupt(id, &e))?;
        lane.observe(&observation);
    }
    lane.invalidate(change);
    Ok(lane)
}

fn reviews(
    conn: &Connection,
    binding: &EvidenceBinding,
    change: &Change,
) -> Result<Vec<EvidenceRecord>> {
    rows(conn, binding, "review")?
        .into_iter()
        .map(|row| {
            let id = row.id;
            let mut record = decode_review(row).map_err(|e| corrupt(id, &e))?.compile();
            record.invalidate(change);
            Ok(record)
        })
        .collect()
}

/// The review lane's current record: the latest ingestion on `binding`.
pub(super) fn current_review(
    conn: &Connection,
    binding: &EvidenceBinding,
    change: &Change,
) -> Result<Option<EvidenceRecord>> {
    Ok(reviews(conn, binding, change)?.pop())
}

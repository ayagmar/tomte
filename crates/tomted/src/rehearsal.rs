//! Read-only preflight. Do not use Engine::open as an offline fallback: it runs recovery.
use crate::{Engine, Error, Result, control::ShiftBounds, task, telemetry::Reader};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use tomte_core::{
    ids::{Oid, TaskId},
    task_graph::{TaskGraph, TaskSpec},
};

#[derive(serde::Serialize)]
struct Check {
    name: &'static str,
    pass: bool,
    detail: Value,
}
impl Check {
    fn probe(name: &'static str, result: Result<Value>) -> Self {
        match result {
            Ok(detail) => Self {
                name,
                pass: true,
                detail,
            },
            Err(e) => Self {
                name,
                pass: false,
                detail: Value::String(e.to_string()),
            },
        }
    }
}

fn graph_entry(s: task::TaskSpec) -> Result<(TaskId, TaskSpec)> {
    Ok((
        TaskId::new(s.task_id)?,
        TaskSpec {
            spec_oid: Oid::parse(&s.head_oid)
                .map_err(|_| Error::Invalid("invalid projected spec_oid".into()))?,
            depends_on: s
                .deps
                .into_iter()
                .map(TaskId::new)
                .collect::<Result<_, _>>()?,
            paths: s.policy.write_paths,
            lane: s.policy.lane,
            seats: s.policy.review_seats,
        },
    ))
}
impl Engine {
    pub(crate) fn reconciled_graph(&self) -> Result<TaskGraph> {
        let refs = self.git.list_refs(task::TASK_PREFIX)?;
        let mut git = BTreeMap::new();
        let mut index = BTreeMap::new();
        for (name, oid) in &refs {
            let (id, s) = graph_entry(task::fold(&self.git, name, oid)?)?;
            git.insert(id, s);
        }
        for id in self.store.projected_ids()? {
            let (s, _) = self
                .store
                .task(&id)?
                .ok_or_else(|| Error::Invalid(format!("missing revision-tagged index for {id}")))?;
            let (id, s) = graph_entry(s)?;
            index.insert(id, s);
        }
        let graph =
            TaskGraph::reconcile(git, &index).map_err(|e| Error::Invalid(format!("{e:?}")))?;
        if refs != self.git.list_refs(task::TASK_PREFIX)? {
            return Err(Error::Invalid("task refs changed during rehearsal".into()));
        }
        Ok(graph)
    }
    /// Commit the bounds only after checking the probe results and current writer state.
    pub fn start_shift(
        &mut self,
        bounds: ShiftBounds,
        tier1: Result<()>,
        forge: Result<()>,
        clock: &impl Reader,
    ) -> Result<Value> {
        let report = self.rehearse(bounds, tier1, forge, clock);
        if report.get("pass").and_then(Value::as_bool) != Some(true) {
            return Err(Error::Admission(format!(
                "shift rehearsal failed: {report}"
            )));
        }
        let id = self.store.start_shift(bounds, &clock.now()?)?;
        Ok(json!({"shift_id":id,"state":"running"}))
    }

    pub fn rehearse(
        &self,
        bounds: ShiftBounds,
        tier1: Result<()>,
        forge: Result<()>,
        clock: &impl Reader,
    ) -> Value {
        let mut checks = Vec::new();
        let mut check = |name, result| checks.push(Check::probe(name, result));
        check("tier1", tier1.map(|()| json!("host probe passed")));
        check(
            "forge_auth",
            forge.map(|()| json!("authenticated repository access")),
        );
        check(
            "dag",
            self.reconciled_graph()
                .map(|_| json!("Git refs and dependency index agree")),
        );
        check(
            "hazards",
            self.store.hazard_counts().and_then(|(r, u)| {
                if r == 0 && u == 0 {
                    Ok(json!("no unresolved hazards"))
                } else {
                    Err(Error::Admission(format!(
                        "ReapUnconfirmed: {r}; OutcomeUnknown records: {u}"
                    )))
                }
            }),
        );
        check(
            "cordons",
            self.store.active_cordons().and_then(|c| {
                if c.is_empty() {
                    Ok(json!("no active causes"))
                } else {
                    Err(Error::Admission(format!(
                        "{} active causes: {}",
                        c.len(),
                        json!(c.iter().take(8).collect::<Vec<_>>())
                    )))
                }
            }),
        );
        check(
            "policy",
            if bounds.max_duration_secs.unwrap_or_default() > 0
                && bounds.max_launches.unwrap_or_default() > 0
            {
                Ok(json!(bounds))
            } else {
                Err(Error::Admission(
                    "supply positive --max-duration-secs and --max-launches".into(),
                ))
            },
        );
        let sample = self.host_sample(clock.now().ok().as_ref());
        checks.push(Check {
            name: "telemetry",
            pass: matches!(sample, crate::telemetry::SampleStatus::Healthy(_)),
            detail: json!(sample),
        });
        json!({"pass":checks.iter().all(|c|c.pass),"checks":checks})
    }
}

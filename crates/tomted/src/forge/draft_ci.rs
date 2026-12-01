//! Read only the configured Actions workflow. Job names in another check suite,
//! or an earlier attempt of the same run, say nothing about this candidate.
//! The merge object must be the run, suite and job `head_sha`. Checking out a
//! merge ref inside a head-only run is not an observable attestation. See the
//! endpoint contract and workflow trust assumptions in `docs/spec/broker.md`.

use super::{ForgeError, GitHub, PAGE, answer};
use serde_json::Value;
use std::collections::BTreeMap;
use std::num::NonZeroU64;
use tomte_core::evidence::{
    CiGate, DraftCiObservation, DraftCiPolicy, EvidenceBinding, LeafVerdict, TestedPair,
};
use tomte_core::ids::Oid;

fn id(v: &Value, field: &str) -> Option<NonZeroU64> {
    NonZeroU64::new(v.get(field)?.as_u64()?)
}

fn page<'a>(v: &'a Value, field: &str) -> Result<&'a [Value], ForgeError> {
    let items = v
        .get(field)
        .and_then(Value::as_array)
        .ok_or_else(|| ForgeError::Malformed(format!("missing {field}")))?;
    if items.len() > PAGE
        || v.get("total_count").and_then(Value::as_u64) != u64::try_from(items.len()).ok()
    {
        return Err(ForgeError::Malformed(format!("incomplete {field}")));
    }
    Ok(items)
}

impl GitHub {
    fn ci_get(&self, path: &str) -> Result<Value, ForgeError> {
        let url = format!(
            "{}/repos/{}/{}",
            self.config.api_base.trim_end_matches('/'),
            self.repo(),
            path
        );
        answer(self.with_headers(self.agent.get(url)).call(), 200)
    }

    /// The policy identifies a numeric GitHub app and workflow ID. Only a run
    /// on the tested merge object with the exact ordered parents proves a pair.
    pub fn draft_ci(
        &self,
        binding: &EvidenceBinding,
        base_ref: &str,
        policy: &DraftCiPolicy,
    ) -> Result<DraftCiObservation, ForgeError> {
        self.draft_ci_for_pull(self.pull(binding.pr_number)?, binding, base_ref, policy)
    }

    pub(crate) fn draft_ci_for_pull(
        &self,
        pr: super::PullRequest,
        binding: &EvidenceBinding,
        base_ref: &str,
        policy: &DraftCiPolicy,
    ) -> Result<DraftCiObservation, ForgeError> {
        let mut obs = DraftCiObservation {
            binding: binding.clone(),
            tested: TestedPair::Unverified,
            producer: policy.producer.clone(),
            workflow: policy.workflow.clone(),
            run_number: None,
            run_attempt: None,
            trusted_observer: true,
            leaves: BTreeMap::new(),
            gate: CiGate::Pending,
        };
        let workflow = policy.workflow.parse::<NonZeroU64>().ok();
        let producer = policy.producer.parse::<NonZeroU64>().ok();
        let (Some(workflow), Some(producer)) = (workflow, producer) else {
            return Ok(obs);
        };
        if self.repo() != &binding.repo
            || pr.repo != binding.repo
            || pr.number != binding.pr_number
            || !pr.open
            || pr.merged
            || pr.head != binding.head_oid
            || pr.base.as_ref() != Some(&binding.base_oid)
            || format!("refs/heads/{}", pr.base_branch) != base_ref
        {
            return Ok(obs);
        }
        let Some(merge) = pr.merge_commit else {
            return Ok(obs);
        };
        let commit = self.ci_get(&format!("commits/{merge}"))?;
        let parents = commit
            .get("parents")
            .and_then(Value::as_array)
            .map(Vec::as_slice);
        let Some([base, head]) = parents else {
            return Ok(obs);
        };
        let sha = |v: &Value| {
            v.get("sha")
                .and_then(Value::as_str)
                .and_then(|s| Oid::parse(s).ok())
        };
        if sha(&commit).as_ref() != Some(&merge)
            || sha(base).as_ref() != Some(&binding.base_oid)
            || sha(head).as_ref() != Some(&binding.head_oid)
        {
            return Ok(obs);
        }
        let runs = self.ci_get(&format!(
            "actions/workflows/{workflow}/runs?head_sha={merge}&per_page={PAGE}"
        ))?;
        let mut ordered = BTreeMap::new();
        for run in page(&runs, "workflow_runs")? {
            if id(run, "workflow_id") != Some(workflow)
                || run.get("head_sha").and_then(Value::as_str) != Some(merge.as_str())
                || run.pointer("/repository/full_name").and_then(Value::as_str)
                    != Some(binding.repo.as_str())
            {
                return Ok(obs);
            }
            let Some(order) = id(run, "run_number").zip(id(run, "run_attempt")) else {
                return Ok(obs);
            };
            if ordered.insert(order, run).is_some() {
                return Ok(obs);
            }
        }
        let Some(((number, attempt), run)) = ordered.pop_last() else {
            return Ok(obs);
        };
        let Some((run_id, suite_id)) = id(run, "id").zip(id(run, "check_suite_id")) else {
            return Ok(obs);
        };
        obs.run_number = Some(number);
        obs.run_attempt = Some(attempt);
        let suite = self.ci_get(&format!("check-suites/{suite_id}"))?;
        if id(&suite, "id") != Some(suite_id)
            || suite.get("app").and_then(|app| id(app, "id")) != Some(producer)
            || suite.get("head_sha").and_then(Value::as_str) != Some(merge.as_str())
        {
            return Ok(obs);
        }
        let jobs = self.ci_get(&format!(
            "actions/runs/{run_id}/attempts/{attempt}/jobs?per_page={PAGE}"
        ))?;
        let mut outcomes = BTreeMap::new();
        for job in page(&jobs, "jobs")? {
            let Some(name) = job.get("name").and_then(Value::as_str) else {
                return Ok(obs);
            };
            if id(job, "run_id") != Some(run_id)
                || id(job, "run_attempt") != Some(attempt)
                || job.get("head_sha").and_then(Value::as_str) != Some(merge.as_str())
            {
                return Ok(obs);
            }
            if outcomes.insert(name, conclusion(job)).is_some() {
                return Ok(obs);
            }
            if policy.required_leaves.iter().any(|leaf| leaf == name)
                && obs
                    .leaves
                    .insert(
                        name.to_owned(),
                        match conclusion(job) {
                            Some("success") => LeafVerdict::Passed,
                            Some("failure" | "timed_out") => LeafVerdict::Failed,
                            _ => LeafVerdict::Pending,
                        },
                    )
                    .is_some()
            {
                return Ok(obs);
            }
        }
        obs.gate = match conclusion(run) {
            Some("success") => CiGate::Passed,
            // Positive attestation from a dedicated job in the trusted workflow,
            // not a guessed refusal based on the PR flag or a free-text log.
            Some("failure")
                if pr.draft == Some(true)
                    && outcomes.get("tomte-draft-policy-refused") == Some(&Some("success"))
                    && outcomes.get("tomte-landing-gate") == Some(&Some("failure"))
                    && outcomes.iter().all(|(name, result)| {
                        *name == "tomte-landing-gate" || *result == Some("success")
                    }) =>
            {
                CiGate::DraftPolicyRefused
            }
            Some("failure" | "timed_out") => CiGate::Failed,
            _ => CiGate::Pending,
        };
        obs.tested = TestedPair::VerifiedMerge {
            merge,
            head: binding.head_oid.clone(),
            base: binding.base_oid.clone(),
        };
        Ok(obs)
    }
}
fn conclusion(value: &Value) -> Option<&str> {
    if value.get("status")?.as_str()? != "completed" {
        return None;
    }
    value.get("conclusion")?.as_str()
}

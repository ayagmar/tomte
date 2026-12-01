//! Native task specifications, stored as an append-only log of versioned JSON
//! operations committed under `refs/tomte/tasks/<id>` (ADR-0001 §2).
//!
//! Each commit's tree holds exactly one file, `op.json`:
//! `{"schema":1,"op":{"kind":"create",...}}`. The first commit is the root
//! `create`; later commits have one parent. A `tombstone` ends the log:
//! deletion is never a bare ref delete.

use serde::{Deserialize, Serialize};
use tomte_core::ids::{Oid, RefName};

use crate::error::{Error, Result};
use crate::git::Git;

/// The operation file inside every task commit.
pub const OP_FILE: &str = "op.json";
/// Legacy/default operations retain schema 1. Extended scheduling policy requires schema 2.
pub const OP_SCHEMA: u32 = 2;
/// Task refs live under this prefix.
pub const TASK_PREFIX: &str = "refs/tomte/tasks/";

/// The ref of `task_id`.
pub fn task_ref(task_id: &str) -> Result<RefName> {
    Ok(RefName::new(format!("{TASK_PREFIX}{task_id}"))?)
}

/// Scheduling inputs from the Git task log. Older refs use the conservative whole-tree reservation.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskPolicy {
    pub lane: tomte_core::schedule::LaneKind,
    pub write_paths: tomte_core::write_paths::WritePathSet,
    pub review_seats: tomte_core::seat_review::ReviewSeatPolicy,
}

impl TaskPolicy {
    fn legacy(&self) -> bool {
        self == &Self::default()
    }
}

/// One task operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum TaskOp {
    /// Creates the task. Always the root commit.
    Create {
        /// The task id, equal to the ref's last component.
        task_id: String,
        /// One-line title.
        title: String,
        /// Free-form description.
        body: String,
        /// Acceptance criteria, in order.
        acceptance: Vec<String>,
        /// Task ids this task depends on.
        #[serde(alias = "depends_on")]
        deps: Vec<String>,
        #[serde(default, skip_serializing_if = "TaskPolicy::legacy")]
        policy: TaskPolicy,
    },
    /// Retires the task. Nothing may follow it.
    Tombstone {
        /// The task id.
        task_id: String,
        /// Why the owner retired it.
        reason: String,
    },
}

impl TaskOp {
    fn schema(&self) -> u32 {
        match self {
            Self::Create { policy, .. } if !policy.legacy() => OP_SCHEMA,
            Self::Create { .. } | Self::Tombstone { .. } => 1,
        }
    }

    fn task_id(&self) -> &str {
        match self {
            Self::Create { task_id, .. } | Self::Tombstone { task_id, .. } => task_id,
        }
    }

    fn verb(&self) -> &'static str {
        match self {
            Self::Create { .. } => "create",
            Self::Tombstone { .. } => "tombstone",
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct OpFile {
    schema: u32,
    op: TaskOp,
}

/// A task specification as folded from its ref.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TaskSpec {
    /// The task id.
    pub task_id: String,
    /// One-line title.
    pub title: String,
    /// Description.
    pub body: String,
    /// Acceptance criteria.
    pub acceptance: Vec<String>,
    /// Dependencies.
    pub deps: Vec<String>,
    pub policy: TaskPolicy,
    /// The tombstone reason, once retired.
    pub tombstone: Option<String>,
    /// The ref's commit the spec was folded from.
    pub head_oid: String,
    /// Operations in the log.
    pub op_count: u32,
}

/// Writes `op` as a commit on top of `parent` and returns its id. The
/// commit is unreferenced until a journaled CAS (or the staging pin) names it.
pub fn write_op_commit(git: &Git, op: &TaskOp, parent: Option<&Oid>) -> Result<Oid> {
    let file = OpFile {
        schema: op.schema(),
        op: op.clone(),
    };
    let mut json = serde_json::to_vec_pretty(&file)
        .map_err(|e| Error::Invalid(format!("cannot encode task operation: {e}")))?;
    json.push(b'\n');
    let blob = git.write_blob(&json)?;
    let tree = git.write_single_file_tree(OP_FILE, &blob)?;
    git.write_commit(
        &tree,
        parent,
        &format!("tomte: {} {}", op.verb(), op.task_id()),
    )
}

/// Folds the operation log at `tip` of `ref_name` into a spec, failing loudly
/// on a non-linear history, a missing or extra file, an unknown schema
/// version, or an operation that does not fit the log.
pub fn fold(git: &Git, ref_name: &RefName, tip: &Oid) -> Result<TaskSpec> {
    let corrupt = |detail: String| Error::CorruptTask {
        ref_name: ref_name.to_string(),
        detail,
    };
    let expected_id = ref_name
        .as_str()
        .strip_prefix(TASK_PREFIX)
        .ok_or_else(|| corrupt("not under refs/tomte/tasks/".into()))?;
    let chain = git.first_parent_chain(tip)?;
    let mut spec: Option<TaskSpec> = None;
    let mut previous: Option<&Oid> = None;
    for (count, (commit, parents)) in chain.iter().enumerate() {
        let linear = match (previous, parents.as_slice()) {
            (None, []) => true,
            (Some(prev), [parent]) => parent == prev,
            (None | Some(_), _) => false,
        };
        if !linear {
            return Err(corrupt(format!("commit {commit} breaks the linear log")));
        }
        previous = Some(commit);
        let paths = git.tree_paths(commit)?;
        if paths != [OP_FILE] {
            return Err(corrupt(format!(
                "commit {commit} must hold only {OP_FILE}, holds {paths:?}"
            )));
        }
        let raw = git.read_file(commit, OP_FILE)?;
        let op = parse_op(&raw).map_err(|e| corrupt(format!("commit {commit}: {e}")))?;
        if op.task_id() != expected_id {
            return Err(corrupt(format!(
                "commit {commit} names task {}",
                op.task_id()
            )));
        }
        let head_oid = commit.to_string();
        let op_count = u32::try_from(count.saturating_add(1)).unwrap_or(u32::MAX);
        spec = Some(match (spec, op) {
            (
                None,
                TaskOp::Create {
                    task_id,
                    title,
                    body,
                    acceptance,
                    deps,
                    policy,
                },
            ) => TaskSpec {
                task_id,
                title,
                body,
                acceptance,
                deps,
                policy,
                tombstone: None,
                head_oid,
                op_count,
            },
            (Some(live), TaskOp::Tombstone { reason, .. }) if live.tombstone.is_none() => {
                TaskSpec {
                    tombstone: Some(reason),
                    head_oid,
                    op_count,
                    ..live
                }
            }
            (None, TaskOp::Tombstone { .. }) => {
                return Err(corrupt(format!(
                    "commit {commit}: log must start with create"
                )));
            }
            (Some(_), TaskOp::Create { .. }) => {
                return Err(corrupt(format!("commit {commit}: second create")));
            }
            (Some(_), TaskOp::Tombstone { .. }) => {
                return Err(corrupt(format!(
                    "commit {commit}: operation after tombstone"
                )));
            }
        });
    }
    spec.ok_or_else(|| corrupt("empty log".into()))
}

fn parse_op(raw: &[u8]) -> Result<TaskOp, String> {
    let value: serde_json::Value =
        serde_json::from_slice(raw).map_err(|e| format!("invalid JSON: {e}"))?;
    let schema = value.get("schema").and_then(serde_json::Value::as_u64);
    if schema != Some(1) && schema != Some(u64::from(OP_SCHEMA)) {
        return Err(format!(
            "unsupported operation schema {}; this tomted reads schemas 1 through {OP_SCHEMA}",
            value
                .get("schema")
                .map_or_else(|| "(missing)".to_owned(), ToString::to_string)
        ));
    }
    let file =
        serde_json::from_value::<OpFile>(value).map_err(|e| format!("invalid operation: {e}"))?;
    if file.schema != file.op.schema() {
        return Err("operation has the wrong schema for its scheduling policy".into());
    }
    Ok(file.op)
}

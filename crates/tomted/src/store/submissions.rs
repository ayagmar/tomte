//! Broker submissions (S1-09): the candidate evidence behind a push intent
//! and the link to its PR intent. Written only together with the intent it
//! names, in the same transaction.

use rusqlite::{Connection, OptionalExtension as _, Row, params};
use tomte_core::ids::{LaunchId, Oid, OpId, RefName};

use super::recording::guard_text;
use super::{Store, int};
use crate::error::{Error, Result};

/// One broker submission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Submission {
    /// The push intent.
    pub push_op: OpId,
    /// The submitting Launch.
    pub launch: LaunchId,
    /// The exact commit submitted.
    pub candidate: Oid,
    /// Its tree.
    pub tree: Oid,
    /// The ref the PR targets (`refs/heads/<base>`).
    pub target_ref: RefName,
    /// The trusted target base it was validated against.
    pub target_base: Oid,
    /// The forge API origin (`scheme://host[:port]`) its PR is created on
    /// and recovered from.
    pub forge_origin: String,
    /// The PR intent, once journaled.
    pub pr_op: Option<OpId>,
}

const COLUMNS: &str =
    "push_op, launch_id, candidate, tree_oid, target_ref, target_base, forge_origin, pr_op";

fn read(row: &Row<'_>) -> rusqlite::Result<[Option<String>; 8]> {
    Ok([
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
    ])
}

fn decode(fields: [Option<String>; 8]) -> Result<Submission> {
    let bad = |what: &str| Error::Invalid(format!("submission row: invalid {what}"));
    let [
        push_op,
        launch,
        candidate,
        tree,
        target_ref,
        target_base,
        forge_origin,
        pr_op,
    ] = fields;
    let need = |v: Option<String>, what: &str| v.ok_or_else(|| bad(what));
    let oid = |v: Option<String>, what: &str| {
        need(v, what).and_then(|t| Oid::parse(&t).map_err(|_| bad(what)))
    };
    Ok(Submission {
        push_op: OpId::new(need(push_op, "push_op")?)?,
        launch: LaunchId::new(need(launch, "launch_id")?)?,
        candidate: oid(candidate, "candidate")?,
        tree: oid(tree, "tree_oid")?,
        target_ref: RefName::new(need(target_ref, "target_ref")?)?,
        target_base: oid(target_base, "target_base")?,
        forge_origin: need(forge_origin, "forge_origin")?,
        pr_op: pr_op.map(OpId::new).transpose()?,
    })
}

/// Inserts `submission` (inside the transaction journaling its push).
pub fn insert(conn: &Connection, submission: &Submission, now: u64) -> Result<()> {
    guard_text("launch id", submission.launch.as_str())?;
    guard_text("target ref", submission.target_ref.as_str())?;
    guard_text("forge origin", &submission.forge_origin)?;
    conn.execute(
        "INSERT INTO submissions (push_op, launch_id, candidate, tree_oid, target_ref,
                                  target_base, forge_origin, pr_op, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, ?8)",
        params![
            submission.push_op.as_str(),
            submission.launch.as_str(),
            submission.candidate.as_str(),
            submission.tree.as_str(),
            submission.target_ref.as_str(),
            submission.target_base.as_str(),
            submission.forge_origin,
            int(now)
        ],
    )?;
    Ok(())
}

/// Links the PR intent `pr_op` to its submission (inside the transaction
/// journaling the PR intent), compare-and-set: only while the submission is
/// still linked to `previous` (`None`: no PR intent yet; otherwise the
/// not-applied PR intent `pr_op` supersedes). A concurrent link that got
/// there first fails this one, so an applied link is never overwritten.
pub fn link_pr(
    conn: &Connection,
    push_op: &OpId,
    previous: Option<&OpId>,
    pr_op: &OpId,
) -> Result<()> {
    let changed = conn.execute(
        "UPDATE submissions SET pr_op = ?3 WHERE push_op = ?1 AND pr_op IS ?2",
        params![push_op.as_str(), previous.map(OpId::as_str), pr_op.as_str()],
    )?;
    if changed == 1 {
        Ok(())
    } else {
        Err(Error::Invalid(format!(
            "submission {push_op} is not linked to {previous:?} any more"
        )))
    }
}

impl Store {
    /// The submission behind the push intent `push_op`.
    pub fn submission(&self, push_op: &OpId) -> Result<Option<Submission>> {
        self.submission_where("push_op", push_op)
    }

    /// The submission the PR intent `pr_op` is linked to.
    pub fn submission_for_pr(&self, pr_op: &OpId) -> Result<Option<Submission>> {
        self.submission_where("pr_op", pr_op)
    }

    fn submission_where(&self, column: &str, op: &OpId) -> Result<Option<Submission>> {
        self.conn
            .query_row(
                &format!("SELECT {COLUMNS} FROM submissions WHERE {column} = ?1"),
                [op.as_str()],
                read,
            )
            .optional()?
            .map(decode)
            .transpose()
    }

    /// Every submission, oldest first.
    pub fn all_submissions(&self) -> Result<Vec<Submission>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {COLUMNS} FROM submissions ORDER BY created_at, rowid"
        ))?;
        let rows = stmt.query_map([], read)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(decode(row?)?);
        }
        Ok(out)
    }

    /// `launch`'s submissions, newest first.
    pub fn submissions(&self, launch: &LaunchId) -> Result<Vec<Submission>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {COLUMNS} FROM submissions WHERE launch_id = ?1
             ORDER BY created_at DESC, rowid DESC"
        ))?;
        let rows = stmt.query_map([launch.as_str()], read)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(decode(row?)?);
        }
        Ok(out)
    }
}

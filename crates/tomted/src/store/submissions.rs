//! Broker submissions (S1-09): the candidate evidence behind a push intent,
//! the PR it asks for (S2-03: repository, head branch, title and body without
//! the intent marker) and the link to its PR intent. Written only together
//! with the intent it names, in the same transaction.

use rusqlite::{Connection, OptionalExtension as _, Row, params};
use tomte_core::ids::{BranchName, LaunchId, Oid, OpId, RefName, Repo};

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
    /// The forge repository its PR is created in.
    pub repo: Repo,
    /// The pushed branch: the PR's head.
    pub branch: BranchName,
    /// The PR title, at most [`MAX_PR_TITLE`] characters.
    pub pr_title: String,
    /// The PR body without the intent marker: structured text, at most
    /// `record::STRUCTURED_TEXT_MAX` bytes. Each PR intent's body is its
    /// marker, a blank line, then this.
    pub pr_body: String,
    /// The PR intent, once journaled.
    pub pr_op: Option<OpId>,
}

/// The longest PR title stored, in characters (GitHub's limit). The body
/// is structured text, so at most `record::STRUCTURED_TEXT_MAX` bytes.
pub const MAX_PR_TITLE: usize = 256;

const COLUMNS: &str = "push_op, launch_id, candidate, tree_oid, target_ref, target_base, \
                       forge_origin, pr_op, repo, head_branch, pr_title, pr_body";

fn read(row: &Row<'_>) -> rusqlite::Result<[Option<String>; 12]> {
    Ok([
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
        row.get(8)?,
        row.get(9)?,
        row.get(10)?,
        row.get(11)?,
    ])
}

fn decode(fields: [Option<String>; 12]) -> Result<Submission> {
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
        repo,
        branch,
        pr_title,
        pr_body,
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
        repo: Repo::new(need(repo, "repo")?)?,
        branch: BranchName::new(need(branch, "head_branch")?)?,
        pr_title: need(pr_title, "pr_title")?,
        pr_body: need(pr_body, "pr_body")?,
        pr_op: pr_op.map(OpId::new).transpose()?,
    })
}

/// Inserts `submission` (inside the transaction journaling its push).
pub fn insert(conn: &Connection, submission: &Submission, now: u64) -> Result<()> {
    guard_text("launch id", submission.launch.as_str())?;
    guard_text("target ref", submission.target_ref.as_str())?;
    guard_text("forge origin", &submission.forge_origin)?;
    guard_text("PR title", &submission.pr_title)?;
    guard_text("PR body", &submission.pr_body)?;
    let title = submission.pr_title.chars().count();
    if submission.pr_title.trim().is_empty() || title > MAX_PR_TITLE {
        return Err(Error::Invalid(format!(
            "PR title must be 1 to {MAX_PR_TITLE} characters"
        )));
    }
    conn.execute(
        "INSERT INTO submissions (push_op, launch_id, candidate, tree_oid, target_ref,
                                  target_base, forge_origin, repo, head_branch, pr_title,
                                  pr_body, pr_op, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, NULL, ?12)",
        params![
            submission.push_op.as_str(),
            submission.launch.as_str(),
            submission.candidate.as_str(),
            submission.tree.as_str(),
            submission.target_ref.as_str(),
            submission.target_base.as_str(),
            submission.forge_origin,
            submission.repo.as_str(),
            submission.branch.as_str(),
            submission.pr_title,
            submission.pr_body,
            int(now)
        ],
    )?;
    super::push_children::insert_witness(
        conn,
        &submission.push_op,
        &crate::quiescence::BootWitness::current()?,
    )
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

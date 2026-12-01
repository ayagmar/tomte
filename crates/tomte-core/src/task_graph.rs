//! Immutable Git snapshot and its rebuildable projection. Reconcile again at each admission.
use crate::{
    change::{Change, ChangeState},
    ids::{Oid, RefName, Repo, TaskId},
    write_paths::WritePathSet,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskSpec {
    pub spec_oid: Oid,
    pub depends_on: BTreeSet<TaskId>,
    pub paths: WritePathSet,
    pub lane: crate::schedule::LaneKind,
    pub seats: crate::seat_review::ReviewSeatPolicy,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DagBlock {
    Missing(TaskId),
    Unindexed(TaskId),
    Stale(TaskId),
    Cycle,
    Dependency(TaskId),
    AliasedRoot(crate::write_paths::RepoPath),
}
#[derive(Debug)]
pub struct TaskGraph(BTreeMap<TaskId, TaskSpec>);
/// Trusted ancestry walk of this specific dependent builder base (includes the base itself).
pub struct BuilderBase {
    pub repo: Repo,
    pub target: RefName,
    pub oid: Oid,
    pub ancestors: BTreeSet<Oid>,
    /// Symlink entries in this base's Git tree, not paths resolved by the host.
    pub symlinks: BTreeSet<crate::write_paths::RepoPath>,
}
/// Key the forge observer's Change by the prerequisite task and its immutable spec revision.
pub type Landings = BTreeMap<(TaskId, Oid), ForgeObservation>;
/// Only the trusted forge observer classifies the actor at landing.
#[derive(Debug, Clone)]
pub enum ForgeObservation {
    Human(Box<Change>),
    Automated,
    ActorUnknown,
}
impl TaskGraph {
    pub fn reconcile(
        git: BTreeMap<TaskId, TaskSpec>,
        index: &BTreeMap<TaskId, TaskSpec>,
    ) -> Result<Self, DagBlock> {
        let mut pending = BTreeMap::new();
        let mut children: BTreeMap<&TaskId, Vec<&TaskId>> = BTreeMap::new();
        let mut roots = Vec::new();
        for (id, spec) in &git {
            if index
                .get(id)
                .ok_or_else(|| DagBlock::Unindexed(id.clone()))?
                != spec
            {
                return Err(DagBlock::Stale(id.clone()));
            }
            pending.insert(id, spec.depends_on.len());
            if spec.depends_on.is_empty() {
                roots.push(id);
            }
            for dep in &spec.depends_on {
                if !git.contains_key(dep) {
                    return Err(DagBlock::Missing(dep.clone()));
                }
                children.entry(dep).or_default().push(id);
            }
        }
        if let Some(id) = index.keys().find(|id| !git.contains_key(*id)) {
            return Err(DagBlock::Missing(id.clone()));
        }
        while let Some(root) = roots.pop() {
            pending.remove(root);
            for child in children.remove(root).into_iter().flatten() {
                if let Some(n) = pending.get_mut(child) {
                    *n = n.saturating_sub(1);
                    if *n == 0 {
                        roots.push(child);
                    }
                }
            }
        }
        if !pending.is_empty() {
            return Err(DagBlock::Cycle);
        }
        Ok(Self(git))
    }
    pub fn ready(
        &self,
        id: &TaskId,
        base: &BuilderBase,
        landings: &Landings,
    ) -> Result<&TaskSpec, DagBlock> {
        let spec = self
            .0
            .get(id)
            .ok_or_else(|| DagBlock::Missing(id.clone()))?;
        spec.paths
            .check_roots(&base.symlinks)
            .map_err(DagBlock::AliasedRoot)?;
        for dep in &spec.depends_on {
            let rev = &self
                .0
                .get(dep)
                .ok_or_else(|| DagBlock::Missing(dep.clone()))?
                .spec_oid;
            let landed = landings
                .get(&(dep.clone(), rev.clone()))
                .and_then(|observation| match observation {
                    ForgeObservation::Human(change) => Some(change),
                    ForgeObservation::Automated | ForgeObservation::ActorUnknown => None,
                })
                .is_some_and(|c| match c.state() {
                    ChangeState::LandedMatchingCandidate { landing, .. } => {
                        landing.human_merger
                            && landing.repo == base.repo
                            && landing.target_ref == base.target
                            && (landing.landed_sha == base.oid
                                || base.ancestors.contains(&landing.landed_sha))
                    }
                    ChangeState::Drafting
                    | ChangeState::OpenPrepared(_)
                    | ChangeState::ClosedUnmerged(_)
                    | ChangeState::LandedModifiedExternally { .. }
                    | ChangeState::StaleSuperseded { .. } => false,
                });
            if !landed {
                return Err(DagBlock::Dependency(dep.clone()));
            }
        }
        Ok(spec)
    }
}
/// One admission snapshot. Contenders passed the non-DAG, non-path guards.
/// Their order is first eligibility order for contenders without a durable ticket.
pub struct AdmissionView<'a> {
    pub graph: &'a TaskGraph,
    pub landings: &'a Landings,
    pub contenders: &'a [(&'a TaskId, &'a BuilderBase)],
}
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct PathGrant {
    task: TaskId,
    pins: BTreeMap<TaskId, Oid>,
    base: Oid,
    paths: WritePathSet,
}
impl PathGrant {
    pub fn pins(&self) -> &BTreeMap<TaskId, Oid> {
        &self.pins
    }
    pub fn base(&self) -> &Oid {
        &self.base
    }
    pub fn paths(&self) -> &WritePathSet {
        &self.paths
    }
}

/// Queue order and reservations survive restart; no saved ticket proves current eligibility.
#[derive(Debug, Default, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct ConflictTickets {
    queue: Vec<(TaskId, Oid)>,
    // Indexed by immutable Launch ID. Check the generation again on release.
    held: BTreeMap<crate::ids::LaunchId, (u64, PathGrant)>,
}
#[derive(Debug, Clone, Eq, PartialEq)]
pub enum PathBlock {
    Ineligible,
    EarlierTicket(TaskId),
    Reserved(TaskId),
}
impl ConflictTickets {
    /// Journal every eligibility change, even if no grant can be considered on this turn.
    pub fn reconcile_eligible(&mut self, view: &AdmissionView<'_>) {
        self.refresh_queue(view);
    }

    fn refresh_queue<'a>(
        &mut self,
        view: &AdmissionView<'a>,
    ) -> BTreeMap<&'a TaskId, (&'a BuilderBase, &'a TaskSpec)> {
        let current: BTreeMap<_, _> = view
            .contenders
            .iter()
            .copied()
            .filter(|(task, _)| !self.held.values().any(|(_, g)| &g.task == *task))
            .filter_map(|(task, base)| {
                view.graph
                    .ready(task, base, view.landings)
                    .ok()
                    .map(|s| (task, (base, s)))
            })
            .collect();
        self.queue
            .retain(|(id, rev)| current.get(id).is_some_and(|(_, s)| s.spec_oid == *rev));
        for &(task, _) in view.contenders {
            if let Some((_, spec)) = current.get(task) {
                let key = (task.clone(), spec.spec_oid.clone());
                if !self.queue.contains(&key) {
                    self.queue.push(key);
                }
            }
        }
        current
    }

    pub fn consider(
        &mut self,
        id: &TaskId,
        view: &AdmissionView<'_>,
        scope: &crate::schedule::ScopeId,
    ) -> Result<PathGrant, PathBlock> {
        let current = self.refresh_queue(view);
        let (base, spec) = current.get(id).ok_or(PathBlock::Ineligible)?;
        for (older, _) in self.queue.iter().take_while(|(t, _)| t != id) {
            if current
                .get(older)
                .is_some_and(|(_, o)| o.paths.conflicts(&spec.paths))
            {
                return Err(PathBlock::EarlierTicket(older.clone()));
            }
        }
        if let Some((_, (_, owner))) = self
            .held
            .iter()
            .find(|(launch, (_, o))| *launch == &scope.launch || o.paths.conflicts(&spec.paths))
        {
            return Err(PathBlock::Reserved(owner.task.clone()));
        }
        self.queue.retain(|(t, _)| t != id);
        let grant = PathGrant {
            task: id.clone(),
            pins: view
                .graph
                .0
                .iter()
                .map(|(task, s)| (task.clone(), s.spec_oid.clone()))
                .collect(),
            base: base.oid.clone(),
            paths: spec.paths.clone(),
        };
        self.held
            .insert(scope.launch.clone(), (scope.generation.0, grant.clone()));
        Ok(grant)
    }
    pub fn release(
        &mut self,
        scope: &crate::schedule::ScopeId,
        permits: &crate::schedule::ResourcePermitTable,
    ) -> bool {
        if self
            .held
            .get(&scope.launch)
            .is_some_and(|(g, _)| *g == scope.generation.0)
            && permits.drained(std::slice::from_ref(scope))
        {
            self.held.remove(&scope.launch);
            true
        } else {
            false
        }
    }
}

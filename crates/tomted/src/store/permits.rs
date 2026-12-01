//! Durable `heavy`/`browser` resource permits (ADR-0003 §4): one row per
//! Launch scope `(launch_id, generation)`, reserved before spawn and
//! released only by a confirmed `gone`. The core
//! `tomte_core::schedule::ResourcePermitTable` decides every transition.
//!
//! SQLite is the only copy, including which scopes still await their
//! post-restart probe. Every operation loads the whole table inside its
//! `BEGIN IMMEDIATE` transaction, applies the core transition there and
//! writes the result, so capacity, occupancy and no-op replays are judged
//! against the committed rows, never against a caller's earlier snapshot.

use std::collections::BTreeSet;

use rusqlite::{Connection, OptionalExtension as _, TransactionBehavior, params};
use tomte_core::fence::FenceTable;
use tomte_core::ids::{Generation, LaunchId};
use tomte_core::schedule::{
    Occupancy, PermitRecord, PermitRefusal, Resource, ResourcePermitTable, ScopeId,
};

use super::Store;
use crate::error::{Error, Result};

/// Concurrent scopes allowed per resource class (configuration, not state).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PermitCapacity {
    /// `heavy` scopes.
    pub heavy: usize,
    /// `browser` scopes.
    pub browser: usize,
}

impl PermitCapacity {
    /// One `heavy` and one `browser` scope at a time.
    pub const DEFAULT: Self = Self {
        heavy: 1,
        browser: 1,
    };
}

impl Default for PermitCapacity {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// One permit transition, applied by the core and then persisted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermitOp {
    /// Reserve resource classes for a registered Launch scope before spawn.
    Reserve(ScopeId, BTreeSet<Resource>),
    /// The reserved scope was spawned.
    Spawn(ScopeId),
    /// A stop was requested; the permit is kept until the reap is confirmed.
    Stop(ScopeId),
    /// An authoritative probe found the scope alive after a restart.
    ConfirmLive(ScopeId),
    /// A confirmed reap or authoritative absence: the only release.
    ConfirmGone(ScopeId),
}

impl PermitOp {
    fn scope(&self) -> &ScopeId {
        match self {
            Self::Reserve(scope, _)
            | Self::Spawn(scope)
            | Self::Stop(scope)
            | Self::ConfirmLive(scope)
            | Self::ConfirmGone(scope) => scope,
        }
    }

    fn apply(&self, table: &mut ResourcePermitTable) -> std::result::Result<(), PermitRefusal> {
        match self {
            Self::Reserve(scope, resources) => table.reserve(scope.clone(), resources.clone()),
            Self::Spawn(scope) => table.spawn(scope),
            Self::Stop(scope) => table.stop(scope),
            Self::ConfirmLive(scope) => table.confirm_live(scope),
            Self::ConfirmGone(scope) => table.confirm_gone(scope),
        }
    }
}

impl Store {
    /// A terminal Launch cannot take another Launch event. Probe its actual
    /// scope independently until every reservation has proof of absence.
    pub(crate) fn terminal_permit(
        &self,
        after: &str,
    ) -> Result<Option<(tomte_core::launch::Launch, String)>> {
        let row: Option<(String,String)> = self.conn.query_row(
            "SELECT l.launch_id,l.scope_unit FROM launches l
             WHERE l.terminal=1 AND NOT EXISTS(SELECT 1 FROM confirmed_launch_absence a WHERE a.launch_id=l.launch_id) AND l.launch_id > ?1 ORDER BY l.launch_id LIMIT 1", [after], |row| Ok((row.get(0)?,row.get(1)?))
        ).optional()?;
        let Some((id, unit)) = row else {
            return Ok(None);
        };
        let launch = self
            .launch(&LaunchId::new(id.clone())?)?
            .filter(|l| l.state().is_terminal())
            .ok_or_else(|| Error::Invalid(format!("terminal permit disagrees with launch {id}")))?;
        Ok(Some((launch, unit)))
    }

    /// Applies an independent scope confirmation to the permit of a Launch
    /// whose terminal state is already recorded. Refused (`Admission`) for a
    /// non-terminal Launch, which must settle through its own Launch events
    /// so the permit and the Launch never disagree; `NotFound` for a scope
    /// no Launch registered.
    pub(crate) fn confirm_terminal_permit(&mut self, confirmation: &PermitOp) -> Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let scope = confirmation.scope();
        let terminal: Option<bool> = tx
            .query_row(
                "SELECT terminal FROM launches WHERE launch_id = ?1 AND generation = ?2",
                params![scope.launch.as_str(), generation(scope)?],
                |row| row.get(0),
            )
            .optional()?;
        match terminal {
            None => {
                return Err(Error::NotFound(format!(
                    "launch {} {}",
                    scope.launch, scope.generation
                )));
            }
            Some(false) => {
                return Err(Error::Admission(format!(
                    "launch {} is not terminal; its own events settle its permit",
                    scope.launch
                )));
            }
            Some(true) => {}
        }
        confirm_scope(&tx, confirmation)?;
        if matches!(confirmation, PermitOp::ConfirmGone(_)) {
            tx.execute("INSERT OR IGNORE INTO terminal_scope_absences(launch_id) SELECT ?1 WHERE NOT EXISTS (SELECT 1 FROM confirmed_launch_absence a WHERE a.launch_id=?1)", [scope.launch.as_str()])?;
        }
        tx.commit()?;
        Ok(())
    }
    /// The committed permit table under `capacity`.
    pub fn permits(&self, capacity: PermitCapacity) -> Result<ResourcePermitTable> {
        load(&self.conn, capacity)
    }

    /// The daemon-start invalidation (`ResourcePermitTable::restart`), before
    /// any admission: every stored non-`gone` scope awaits its probe, a
    /// `live` or `adopted` one as `adopted` and a reserved or unconfirmed
    /// one as `reap_unconfirmed`, so no permit is admitted against it until
    /// `ConfirmLive` or `ConfirmGone`. Idempotent. Fences are not touched:
    /// a starting daemon's fence table is already empty. Returns how many
    /// scopes await a probe.
    pub fn restart_permits(&mut self) -> Result<usize> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let records = read_all(&tx)?;
        let before = restore(records.iter().cloned(), NO_NEW_RESERVATIONS)?;
        let mut after = before.clone();
        after.restart(&mut FenceTable::at_startup());
        let mut awaiting = 0usize;
        for record in &records {
            write(&tx, &before, &after, &record.scope)?;
            if after.awaiting_probe(&record.scope) {
                awaiting = awaiting.saturating_add(1);
            }
        }
        tx.commit()?;
        Ok(awaiting)
    }

    /// Applies `op` to the committed table under `capacity` and persists the
    /// result in the same transaction. A refused op writes nothing.
    pub fn apply_permit(
        &mut self,
        capacity: PermitCapacity,
        op: &PermitOp,
    ) -> Result<std::result::Result<(), PermitRefusal>> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let before = load(&tx, capacity)?;
        let mut after = before.clone();
        if let Err(refusal) = op.apply(&mut after) {
            return Ok(Err(refusal));
        }
        write(&tx, &before, &after, op.scope())?;
        tx.commit()?;
        Ok(Ok(()))
    }
}

/// Capacity only gates new reservations; confirmations and restarts
/// never make one.
pub(super) const NO_NEW_RESERVATIONS: PermitCapacity = PermitCapacity {
    heavy: 0,
    browser: 0,
};

/// Applies the permit transition an accepted Launch event proves
/// (`Spawn`, `ConfirmLive` or `ConfirmGone`) to that scope's row
/// inside the caller's transaction. A scope without a row (a Launch that
/// reserved nothing), or one the core refuses (already gone, already
/// confirmed, not awaiting a probe), is left as it is: the Launch event is
/// the authority, the permit only follows it.
pub(super) fn follow_scope(conn: &Connection, op: &PermitOp) -> Result<()> {
    match op {
        PermitOp::Spawn(_) | PermitOp::ConfirmLive(_) | PermitOp::ConfirmGone(_) => {}
        PermitOp::Reserve(..) | PermitOp::Stop(_) => {
            return Err(Error::Invalid(format!(
                "{op:?} does not follow a Launch event"
            )));
        }
    }
    let before = load(conn, NO_NEW_RESERVATIONS)?;
    let mut after = before.clone();
    match op.apply(&mut after) {
        Ok(()) => write(conn, &before, &after, op.scope()),
        Err(_) => Ok(()),
    }
}

/// [`follow_scope`] for a confirmation only (`ConfirmLive`/`ConfirmGone`).
pub(super) fn confirm_scope(conn: &Connection, op: &PermitOp) -> Result<()> {
    match op {
        PermitOp::ConfirmLive(_) | PermitOp::ConfirmGone(_) => follow_scope(conn, op),
        PermitOp::Reserve(..) | PermitOp::Spawn(_) | PermitOp::Stop(_) => Err(Error::Invalid(
            format!("{op:?} is not a scope confirmation"),
        )),
    }
}

/// Reserves `resources` for `scope` under `capacity` inside the caller's
/// transaction, which must already hold the scope's Launch row. A refusal
/// writes nothing and is returned for the caller to roll back.
pub(super) fn reserve(
    conn: &Connection,
    capacity: PermitCapacity,
    scope: &ScopeId,
    resources: &BTreeSet<Resource>,
) -> Result<std::result::Result<(), PermitRefusal>> {
    let before = load(conn, capacity)?;
    let mut after = before.clone();
    if let Err(refusal) = after.reserve(scope.clone(), resources.clone()) {
        return Ok(Err(refusal));
    }
    write(conn, &before, &after, scope)?;
    Ok(Ok(()))
}

const KNOWN_SQL: &str =
    "SELECT NOT EXISTS (SELECT 1 FROM resource_permits WHERE awaiting_probe = 1)";

/// Whether every stored scope's occupancy is known (none awaits its
/// post-restart probe).
pub(super) fn occupancy_known(conn: &Connection) -> Result<bool> {
    Ok(conn.query_row(KNOWN_SQL, [], |row| row.get(0))?)
}

fn restore(
    records: impl IntoIterator<Item = PermitRecord>,
    capacity: PermitCapacity,
) -> Result<ResourcePermitTable> {
    ResourcePermitTable::restore(capacity.heavy, capacity.browser, records)
        .map_err(|refusal| Error::Invalid(format!("resource permits refused on load: {refusal:?}")))
}

fn load(conn: &Connection, capacity: PermitCapacity) -> Result<ResourcePermitTable> {
    restore(read_all(conn)?, capacity)
}

/// A scope's row: `None` occupancy while reserved and unspawned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Row {
    occupancy: Option<Occupancy>,
    awaiting_probe: bool,
}

fn row(table: &ResourcePermitTable, scope: &ScopeId) -> Option<Row> {
    let occupancy = match (table.occupancy(scope), table.reservation(scope)) {
        (Some(occupancy), _) => Some(occupancy),
        (None, Some(_)) => None,
        (None, None) => return None,
    };
    Some(Row {
        occupancy,
        awaiting_probe: table.awaiting_probe(scope),
    })
}

fn label(occupancy: Option<Occupancy>) -> &'static str {
    match occupancy {
        None => "reserved",
        Some(Occupancy::Live) => "live",
        Some(Occupancy::Adopted) => "adopted",
        Some(Occupancy::ReapUnconfirmed) => "reap_unconfirmed",
        Some(Occupancy::Gone) => "gone",
    }
}

fn parse(text: &str) -> Option<Option<Occupancy>> {
    Some(match text {
        "reserved" => None,
        "live" => Some(Occupancy::Live),
        "adopted" => Some(Occupancy::Adopted),
        "reap_unconfirmed" => Some(Occupancy::ReapUnconfirmed),
        "gone" => Some(Occupancy::Gone),
        _ => return None,
    })
}

/// Writes `scope`'s row as `after` holds it, if it differs from `before`
/// (both loaded and applied inside the caller's transaction).
fn write(
    conn: &Connection,
    before: &ResourcePermitTable,
    after: &ResourcePermitTable,
    scope: &ScopeId,
) -> Result<()> {
    let old = row(before, scope);
    let Some(new) = row(after, scope) else {
        return Err(Error::Invalid(format!(
            "permit for {} {} has no state to persist",
            scope.launch, scope.generation
        )));
    };
    if old == Some(new) {
        return Ok(());
    }
    let generation = generation(scope)?;
    let changed = match old {
        None => {
            let resources = after.reservation(scope).ok_or_else(|| {
                Error::Invalid(format!(
                    "permit for {} {} written without a reservation",
                    scope.launch, scope.generation
                ))
            })?;
            conn.execute(
                "INSERT INTO resource_permits
                     (launch_id, generation, heavy, browser, state, awaiting_probe)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    scope.launch.as_str(),
                    generation,
                    resources.contains(&Resource::Heavy),
                    resources.contains(&Resource::Browser),
                    label(new.occupancy),
                    new.awaiting_probe
                ],
            )?
        }
        Some(_) => conn.execute(
            "UPDATE resource_permits SET state = ?3, awaiting_probe = ?4
             WHERE launch_id = ?1 AND generation = ?2",
            params![
                scope.launch.as_str(),
                generation,
                label(new.occupancy),
                new.awaiting_probe
            ],
        )?,
    };
    if changed == 1 {
        Ok(())
    } else {
        Err(Error::Invalid(format!(
            "permit for {} {} was not written",
            scope.launch, scope.generation
        )))
    }
}

/// Refused, not clamped: a clamped generation would name another scope.
fn generation(scope: &ScopeId) -> Result<i64> {
    i64::try_from(scope.generation.0).map_err(|_| {
        Error::Invalid(format!(
            "permit for {} generation {} is above {}",
            scope.launch,
            scope.generation.0,
            i64::MAX
        ))
    })
}

fn read_all(conn: &Connection) -> Result<Vec<PermitRecord>> {
    let mut stmt = conn.prepare(
        "SELECT launch_id, generation, heavy, browser, state, awaiting_probe
         FROM resource_permits ORDER BY launch_id, generation",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, bool>(2)?,
            r.get::<_, bool>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, bool>(5)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (launch, generation, heavy, browser, state, awaiting_probe) = row?;
        let bad = |what: &str| Error::Invalid(format!("resource permit {launch}: invalid {what}"));
        let generation = u64::try_from(generation).map_err(|_| bad("generation"))?;
        let occupancy = parse(&state).ok_or_else(|| bad("state"))?;
        let resources = [(heavy, Resource::Heavy), (browser, Resource::Browser)]
            .into_iter()
            .filter_map(|(held, resource)| held.then_some(resource))
            .collect();
        out.push(PermitRecord {
            scope: ScopeId {
                launch: LaunchId::new(launch)?,
                generation: Generation(generation),
            },
            resources,
            occupancy,
            awaiting_probe,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod query_tests {
    use super::*;

    #[test]
    fn migration_indexes_unprobed_scopes_for_admission() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v6.db");
        let old = Connection::open(&path).unwrap();
        for migration in &super::super::MIGRATIONS[..6] {
            old.execute_batch(migration).unwrap();
        }
        old.pragma_update(None, "user_version", 6).unwrap();
        drop(old);
        let store = Store::open(&path).unwrap();
        let mut plan = store
            .conn
            .prepare(&format!("EXPLAIN QUERY PLAN {KNOWN_SQL}"))
            .unwrap();
        let steps = plan
            .query_map([], |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert!(
            steps.iter().any(|s| s.contains(
                "SEARCH resource_permits USING COVERING INDEX resource_permits_unprobed"
            )),
            "{steps:?}"
        );
    }
}

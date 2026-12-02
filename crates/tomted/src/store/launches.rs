//! The durable Launch registry. Like intents, a Launch is stored as its
//! registration plus its events and rebuilt by replaying them through
//! `tomte_core::launch::Launch::apply`; the `state` column is a label.

use std::collections::BTreeSet;

use rusqlite::{Connection, OptionalExtension as _, TransactionBehavior, params};
use tomte_core::ids::{AttemptId, Generation, LaunchId};
use tomte_core::launch::{FailureReason, Launch, LaunchEvent, LaunchState};
use tomte_core::schedule::{PermitRefusal, Resource, ScopeId};

use super::permits::{self, PermitCapacity, PermitOp};
use super::{Store, int, uint};
use crate::error::{Error, Result};

/// What a Launch registration claims in the same transaction as its row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchClaims {
    /// Resource classes reserved for the scope `(launch_id, generation)`
    /// before spawn. Empty: no permit row, unless `artifacts_staged`.
    pub resources: BTreeSet<Resource>,
    /// The capacity the reservation is judged against.
    pub capacity: PermitCapacity,
    /// The Launch's generation-scoped brief and report artifacts are staged
    /// and are published as its active generation by this registration.
    /// Reserves the scope's permit row even with no resource class, so its
    /// confirmed absence is recorded like any other permit's.
    pub artifact_role: Option<tomte_core::evidence::ReviewRole>,
}

impl LaunchClaims {
    /// No permit and no artifacts.
    pub const NONE: Self = Self {
        resources: BTreeSet::new(),
        capacity: permits::NO_NEW_RESERVATIONS,
        artifact_role: None,
    };
}

impl Store {
    /// [`Store::register_launch_with`] claiming nothing.
    pub fn register_launch(
        &mut self,
        launch: &Launch,
        scope_unit: &str,
        manifest: &str,
        now: u64,
    ) -> Result<()> {
        self.register_launch_with(launch, scope_unit, manifest, &LaunchClaims::NONE, now)
    }

    /// Registers `launch` in `Preparing`, with its scope unit and rendered
    /// manifest, before anything is spawned, and in the same transaction
    /// reserves `claims.resources` for its scope and publishes its staged
    /// artifacts. Either all of it commits or none of it does: a Launch is
    /// never registered without the permit it needs, and a permit never
    /// exists for an unregistered scope.
    ///
    /// Refused (`Admission`, nothing written) while any stored resource
    /// permit still awaits its post-restart probe, since a scope that may
    /// still run must be confirmed live or gone before new work starts, and
    /// when a requested class is at capacity.
    pub fn register_launch_with(
        &mut self,
        launch: &Launch,
        scope_unit: &str,
        manifest: &str,
        claims: &LaunchClaims,
        now: u64,
    ) -> Result<()> {
        self.register_guarded(launch, scope_unit, manifest, claims, now, || Ok(()))
    }

    pub(crate) fn register_guarded(
        &self,
        launch: &Launch,
        scope_unit: &str,
        manifest: &str,
        claims: &LaunchClaims,
        now: u64,
        guard: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        if launch.state() != LaunchState::Preparing {
            return Err(Error::Invalid(format!(
                "launch {} registered in {:?}, not Preparing",
                launch.id(),
                launch.state()
            )));
        }
        // Refused, not clamped: a clamped generation would replay as another.
        let generation = i64::try_from(launch.generation().0).map_err(|_| {
            Error::Invalid(format!(
                "launch {} generation {} is above {}",
                launch.id(),
                launch.generation().0,
                i64::MAX
            ))
        })?;
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        guard()?;
        super::admission::reserve_paths(&tx, launch, claims)?;
        if let Some(journal) = super::attempt_events::load(&tx, launch.attempt())? {
            let accepted = tomte_core::schedule::BudgetEvent::LaunchAccepted(launch.id().clone());
            if !journal.attempt.budget().accepted(&accepted) {
                journal
                    .attempt
                    .accept_budget(&accepted)
                    .map_err(|r| super::attempt_events::refusal(launch.attempt(), r))?;
                super::attempt_events::append(
                    &tx,
                    launch.attempt(),
                    journal.seq,
                    &super::AttemptRecord::Budget(accepted),
                    now,
                )?;
            }
        }
        if !permits::occupancy_known(&tx)? {
            return Err(Error::Admission(format!(
                "launch {} refused: a prior scope's resource occupancy is unknown \
                 until it is confirmed live or gone",
                launch.id()
            )));
        }
        tx.execute(
            "INSERT INTO launches (launch_id, attempt_id, generation, scope_unit, manifest,
                                   state, terminal, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?7)",
            params![
                launch.id().as_str(),
                launch.attempt().as_str(),
                generation,
                scope_unit,
                manifest,
                state_label(launch.state()),
                int(now)
            ],
        )?;
        // Staged artifacts reserve an empty class set: the row is how a
        // successor proves this scope confirmed gone before publishing.
        if !claims.resources.is_empty() || claims.artifact_role.is_some() {
            let scope = ScopeId {
                launch: launch.id().clone(),
                generation: launch.generation(),
            };
            if let Err(refusal) = permits::reserve(&tx, claims.capacity, &scope, &claims.resources)?
            {
                return Err(Error::Admission(format!(
                    "launch {} refused: {}",
                    launch.id(),
                    describe_refusal(refusal, &claims.resources, claims.capacity)
                )));
            }
        }
        if let Some(role) = claims.artifact_role {
            crate::artifacts::publish(&tx, launch, role)?;
            super::waits::launch_dispatched(
                &tx,
                launch.attempt(),
                tomte_core::ids::ObservedAt(now),
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Applies `event` to the registered Launch `id` and appends it. A
    /// refused event writes nothing and is returned as `Admission`. An
    /// accepted event updates the scope's resource permit in the same
    /// transaction: `ScopeSpawned` marks it live, `ScopeConfirmedLive`
    /// confirms it live, and `ScopeReaped` and `ScopeConfirmedGone` release
    /// it. No other event, deadline or timeout
    /// releases a permit.
    pub fn record_launch_event(
        &mut self,
        id: &LaunchId,
        event: LaunchEvent,
        now: u64,
    ) -> Result<Launch> {
        self.immediate(|store| {
            let (current, seq) = load_launch(&store.conn, id)?
                .ok_or_else(|| Error::NotFound(format!("launch {id}")))?;
            let transition = current.apply(event).map_err(|refusal| {
                Error::Admission(format!("launch {id}: {event:?}: {refusal:?}"))
            })?;
            let next = transition.launch;
            for effect in transition.effects {
                if let tomte_core::launch::LaunchEffect::RaiseIncident(incident) = effect {
                    match incident {
                        tomte_core::launch::LaunchIncident::ScopeUnconfirmed => {
                            store.open_incident(
                                &crate::ids::new_op_id()?.to_string(),
                                tomte_core::shift::Severity::Critical,
                                &tomte_core::shift::IncidentKind::ReapUnconfirmed(ScopeId {
                                    launch: id.clone(),
                                    generation: next.generation(),
                                }),
                            )?;
                        }
                    }
                }
            }
            let tx = &store.conn;
            tx.execute(
                "INSERT INTO launch_events (launch_id, seq, event, recorded_at)
             VALUES (?1, ?2, ?3, ?4)",
                params![
                    id.as_str(),
                    int(seq.saturating_add(1)),
                    encode_event(event),
                    int(now)
                ],
            )?;
            tx.execute(
                "UPDATE launches SET state = ?2, terminal = ?3 WHERE launch_id = ?1",
                params![
                    id.as_str(),
                    state_label(next.state()),
                    next.state().is_terminal()
                ],
            )?;
            if let Some(op) = permit_transition(&next, event) {
                permits::follow_scope(tx, &op)?;
            }
            if next.state().is_terminal() {
                store.settle_lane_attempt(next.attempt(), now)?;
            }
            Ok(next)
        })
    }

    /// A pending review must not be consumed as a builder report after a crash.
    /// A non-terminal Launch cannot yet have been superseded.
    pub(crate) fn interrupted_reviewer(&self, id: &LaunchId) -> Result<bool> {
        Ok(self.conn.query_row("SELECT EXISTS(SELECT 1 FROM active_launch_artifacts WHERE launch_id=?1 AND role='reviewer' UNION ALL SELECT 1 FROM review_seats WHERE launch_id=?1)", [id.as_str()], |r| r.get(0))?)
    }

    /// One registered Launch, replayed.
    pub fn launch(&self, id: &LaunchId) -> Result<Option<Launch>> {
        Ok(load_launch(&self.conn, id)?.map(|(launch, _)| launch))
    }

    /// Every registered Launch that may still have a scope, with the scope
    /// unit recorded at registration, oldest first: non-terminal, or
    /// `Failed(ReapUnconfirmed)` (terminal, but its scope was never
    /// confirmed gone).
    pub fn stoppable_launches(&self) -> Result<Vec<(Launch, String)>> {
        let mut stmt = self.conn.prepare(
            "SELECT launch_id, scope_unit FROM launches
             WHERE terminal = 0 OR state = ?1 ORDER BY rowid",
        )?;
        let rows = stmt
            .query_map(
                [state_label(LaunchState::Failed(
                    FailureReason::ReapUnconfirmed,
                ))],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        rows.into_iter()
            .map(|(id, unit)| {
                let id = LaunchId::new(id)?;
                let launch = self
                    .launch(&id)?
                    .ok_or_else(|| Error::NotFound(format!("launch {id}")))?;
                Ok((launch, unit))
            })
            .collect()
    }
}

/// The permit transition an accepted Launch event proves, if any. Exits,
/// stops, timeouts and deadlines leave the permit as it is: only a
/// confirmed reap or absence releases it.
fn permit_transition(launch: &Launch, event: LaunchEvent) -> Option<PermitOp> {
    let scope = ScopeId {
        launch: launch.id().clone(),
        generation: launch.generation(),
    };
    match event {
        LaunchEvent::ScopeSpawned => Some(PermitOp::Spawn(scope)),
        LaunchEvent::ScopeConfirmedLive => Some(PermitOp::ConfirmLive(scope)),
        LaunchEvent::ScopeReaped | LaunchEvent::ScopeConfirmedGone => {
            Some(PermitOp::ConfirmGone(scope))
        }
        LaunchEvent::CapabilityProbeFailed
        | LaunchEvent::SetupTimeout
        | LaunchEvent::StopRequested
        | LaunchEvent::DaemonRestarted
        | LaunchEvent::ProcessExited(_)
        | LaunchEvent::ProgressTimeout
        | LaunchEvent::HeartbeatTimedOut
        | LaunchEvent::OwnerReauthorized
        | LaunchEvent::ReauthorizationDeadlineExpired
        | LaunchEvent::ProbeDeadlineExpired
        | LaunchEvent::ReapDeadlineExpired
        | LaunchEvent::ReportConsumed
        | LaunchEvent::ReportMissing
        | LaunchEvent::ReportInvalid
        | LaunchEvent::AckDeadlineExpired => None,
    }
}

fn describe_refusal(
    refusal: PermitRefusal,
    resources: &BTreeSet<Resource>,
    capacity: PermitCapacity,
) -> String {
    match refusal {
        PermitRefusal::Capacity => format!(
            "resource permits {resources:?} at capacity (heavy {}, browser {}); \
             a held permit is released only when its scope is confirmed gone",
            capacity.heavy, capacity.browser
        ),
        PermitRefusal::OccupancyUnknown => {
            "a prior scope's resource occupancy is unknown until it is confirmed live or gone"
                .to_owned()
        }
        PermitRefusal::AlreadyReserved | PermitRefusal::NotSpawnable => {
            "this launch already holds or held a resource permit".to_owned()
        }
        PermitRefusal::NoReservation => "no reservation to spawn".to_owned(),
    }
}

/// The display label of a Launch state, as stored in `launches.state`.
pub fn state_label(state: LaunchState) -> String {
    format!("{state:?}")
}

fn load_launch(conn: &Connection, id: &LaunchId) -> Result<Option<(Launch, u64)>> {
    let corrupt = |detail: String| Error::Invalid(format!("launch {id} journal: {detail}"));
    let row: Option<(String, i64)> = conn
        .query_row(
            "SELECT attempt_id, generation FROM launches WHERE launch_id = ?1",
            [id.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((attempt, generation)) = row else {
        return Ok(None);
    };
    let generation = u64::try_from(generation)
        .map_err(|_| corrupt(format!("negative generation {generation}")))?;
    let mut launch =
        Launch::registered(id.clone(), AttemptId::new(attempt)?, Generation(generation));
    let mut stmt =
        conn.prepare("SELECT seq, event FROM launch_events WHERE launch_id = ?1 ORDER BY seq")?;
    let rows = stmt.query_map([id.as_str()], |r| {
        Ok((uint(r.get::<_, i64>(0)?), r.get::<_, String>(1)?))
    })?;
    let mut count = 0u64;
    for row in rows {
        let (seq, text) = row?;
        let expected = count.saturating_add(1);
        if seq != expected {
            return Err(corrupt(format!(
                "event {seq} where {expected} was expected"
            )));
        }
        count = seq;
        let event = decode_event(&text).ok_or_else(|| corrupt(format!("event {seq}: {text:?}")))?;
        launch = launch
            .apply(event)
            .map_err(|refusal| corrupt(format!("event {seq} refused on replay: {refusal:?}")))?
            .launch;
    }
    Ok(Some((launch, count)))
}

/// The stored form of a Launch event.
pub fn encode_event(event: LaunchEvent) -> String {
    match event {
        LaunchEvent::ProcessExited(code) => format!("ProcessExited:{code}"),
        LaunchEvent::CapabilityProbeFailed => "CapabilityProbeFailed".into(),
        LaunchEvent::SetupTimeout => "SetupTimeout".into(),
        LaunchEvent::StopRequested => "StopRequested".into(),
        LaunchEvent::DaemonRestarted => "DaemonRestarted".into(),
        LaunchEvent::ScopeSpawned => "ScopeSpawned".into(),
        LaunchEvent::ProgressTimeout => "ProgressTimeout".into(),
        LaunchEvent::HeartbeatTimedOut => "HeartbeatTimedOut".into(),
        LaunchEvent::ScopeConfirmedLive => "ScopeConfirmedLive".into(),
        LaunchEvent::OwnerReauthorized => "OwnerReauthorized".into(),
        LaunchEvent::ReauthorizationDeadlineExpired => "ReauthorizationDeadlineExpired".into(),
        LaunchEvent::ScopeConfirmedGone => "ScopeConfirmedGone".into(),
        LaunchEvent::ProbeDeadlineExpired => "ProbeDeadlineExpired".into(),
        LaunchEvent::ScopeReaped => "ScopeReaped".into(),
        LaunchEvent::ReapDeadlineExpired => "ReapDeadlineExpired".into(),
        LaunchEvent::ReportConsumed => "ReportConsumed".into(),
        LaunchEvent::ReportMissing => "ReportMissing".into(),
        LaunchEvent::ReportInvalid => "ReportInvalid".into(),
        LaunchEvent::AckDeadlineExpired => "AckDeadlineExpired".into(),
    }
}

/// Parses [`encode_event`]'s output.
pub fn decode_event(text: &str) -> Option<LaunchEvent> {
    if let Some(code) = text.strip_prefix("ProcessExited:") {
        return code.parse().ok().map(LaunchEvent::ProcessExited);
    }
    Some(match text {
        "CapabilityProbeFailed" => LaunchEvent::CapabilityProbeFailed,
        "SetupTimeout" => LaunchEvent::SetupTimeout,
        "StopRequested" => LaunchEvent::StopRequested,
        "DaemonRestarted" => LaunchEvent::DaemonRestarted,
        "ScopeSpawned" => LaunchEvent::ScopeSpawned,
        "ProgressTimeout" => LaunchEvent::ProgressTimeout,
        "HeartbeatTimedOut" => LaunchEvent::HeartbeatTimedOut,
        "ScopeConfirmedLive" => LaunchEvent::ScopeConfirmedLive,
        "OwnerReauthorized" => LaunchEvent::OwnerReauthorized,
        "ReauthorizationDeadlineExpired" => LaunchEvent::ReauthorizationDeadlineExpired,
        "ScopeConfirmedGone" => LaunchEvent::ScopeConfirmedGone,
        "ProbeDeadlineExpired" => LaunchEvent::ProbeDeadlineExpired,
        "ScopeReaped" => LaunchEvent::ScopeReaped,
        "ReapDeadlineExpired" => LaunchEvent::ReapDeadlineExpired,
        "ReportConsumed" => LaunchEvent::ReportConsumed,
        "ReportMissing" => LaunchEvent::ReportMissing,
        "ReportInvalid" => LaunchEvent::ReportInvalid,
        "AckDeadlineExpired" => LaunchEvent::AckDeadlineExpired,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("t.db")).unwrap();
        (dir, store)
    }

    fn launch(id: &str) -> Launch {
        Launch::registered(
            LaunchId::new(id).unwrap(),
            AttemptId::new("att").unwrap(),
            Generation(5),
        )
    }

    /// Catches a restart that loses a registered-but-unspawned Launch, or
    /// rebuilds a different state from the journal than the core reached:
    /// the replayed Launch equals the one the events produced in memory,
    /// across a reopen, and terminal Launches leave the open set.
    #[test]
    fn launch_journal_replays_across_reopen() {
        let (dir, mut store) = store();
        let (a, b) = (launch("A"), launch("B"));
        store
            .register_launch(&a, "tomte-launch-A.scope", "[]", 1)
            .unwrap();
        store
            .register_launch(&b, "tomte-launch-B.scope", "[]", 1)
            .unwrap();
        let mut a_mem = a.clone();
        for event in [
            LaunchEvent::ScopeSpawned,
            LaunchEvent::ProcessExited(-3),
            LaunchEvent::ScopeReaped,
            LaunchEvent::ReportConsumed,
        ] {
            a_mem = a_mem.apply(event).unwrap().launch;
            assert_eq!(store.record_launch_event(a.id(), event, 2).unwrap(), a_mem);
        }
        drop(store);
        let mut store = Store::open(&dir.path().join("t.db")).unwrap();
        assert_eq!(store.launch(a.id()).unwrap(), Some(a_mem));
        assert_eq!(
            store.stoppable_launches().unwrap(),
            vec![(b.clone(), "tomte-launch-B.scope".to_owned())]
        );
        let restarted = store
            .record_launch_event(b.id(), LaunchEvent::DaemonRestarted, 3)
            .unwrap();
        assert_eq!(
            restarted.state(),
            LaunchState::Unreachable(tomte_core::launch::UnreachableOrigin::RestartWhilePreparing)
        );
    }

    /// Catches a journal that stores an event the core refuses, and a
    /// duplicate registration.
    #[test]
    fn refused_event_and_duplicate_registration_write_nothing() {
        let (_dir, mut store) = store();
        let a = launch("A");
        store.register_launch(&a, "u", "[]", 1).unwrap();
        assert!(store.register_launch(&a, "u2", "[]", 1).is_err());
        let err = store
            .record_launch_event(a.id(), LaunchEvent::ScopeReaped, 2)
            .unwrap_err();
        assert!(matches!(err, Error::Admission(_)), "{err}");
        assert_eq!(store.launch(a.id()).unwrap(), Some(a));
    }

    /// Catches a generation silently clamped to `i64::MAX`, which would
    /// replay as a different generation than the one fenced: the largest
    /// storable value round-trips exactly, the next one is refused.
    #[test]
    fn generation_round_trips_at_the_boundary_and_is_refused_above_it() {
        let (_dir, mut store) = store();
        let max = Launch::registered(
            LaunchId::new("M").unwrap(),
            AttemptId::new("att").unwrap(),
            Generation(i64::MAX as u64),
        );
        store.register_launch(&max, "um", "[]", 1).unwrap();
        assert_eq!(store.launch(max.id()).unwrap(), Some(max));
        for g in [i64::MAX as u64 + 1, u64::MAX] {
            let over = Launch::registered(
                LaunchId::new("O").unwrap(),
                AttemptId::new("att").unwrap(),
                Generation(g),
            );
            assert!(store.register_launch(&over, "uo", "[]", 1).is_err(), "{g}");
            assert_eq!(store.launch(over.id()).unwrap(), None);
        }
    }

    /// A Launch whose reap was never confirmed stays stoppable after a
    /// restart although it is terminal. Catches a restart that drops it.
    #[test]
    fn reap_unconfirmed_launch_stays_stoppable() {
        let (_dir, mut store) = store();
        let a = launch("A");
        store.register_launch(&a, "ua", "[]", 1).unwrap();
        for event in [
            LaunchEvent::ScopeSpawned,
            LaunchEvent::StopRequested,
            LaunchEvent::DaemonRestarted,
        ] {
            store.record_launch_event(a.id(), event, 2).unwrap();
        }
        let stoppable = store.stoppable_launches().unwrap();
        assert_eq!(stoppable.len(), 1);
        assert_eq!(
            stoppable[0].0.state(),
            LaunchState::Failed(FailureReason::ReapUnconfirmed)
        );
        assert_eq!(stoppable[0].1, "ua");
    }

    fn heavy(capacity: usize) -> LaunchClaims {
        LaunchClaims {
            resources: [Resource::Heavy].into(),
            capacity: PermitCapacity {
                heavy: capacity,
                browser: 0,
            },
            artifact_role: None,
        }
    }

    fn permit_state(store: &Store, id: &str) -> Option<String> {
        store
            .conn
            .query_row(
                "SELECT state FROM resource_permits WHERE launch_id = ?1",
                [id],
                |r| r.get(0),
            )
            .optional()
            .unwrap()
    }

    /// Catches a registration that commits without the permit it needs (or
    /// leaves a Launch row behind when the permit is refused), and a permit
    /// released by an exit, a timeout or a reap deadline instead of a
    /// confirmed gone: at heavy capacity 1 the second Launch is refused with
    /// nothing written while the first holds the permit through
    /// `ProcessExited` and `ReapDeadlineExpired`, and is admitted only after
    /// `ScopeReaped` or an explicit `ConfirmGone`.
    #[test]
    fn registration_reserves_atomically_and_only_confirmed_gone_releases() {
        let (_dir, mut store) = store();
        let (a, b, c, n) = (launch("A"), launch("B"), launch("C"), launch("N"));
        store
            .register_launch_with(&a, "ua", "[]", &heavy(1), 1)
            .unwrap();
        assert_eq!(permit_state(&store, "A").as_deref(), Some("reserved"));
        let refused = |store: &mut Store, l: &Launch| {
            let err = store
                .register_launch_with(l, "u", "[]", &heavy(1), 1)
                .unwrap_err();
            assert!(matches!(err, Error::Admission(_)), "{err}");
            assert_eq!(store.launch(l.id()).unwrap(), None, "row left behind");
            assert_eq!(permit_state(store, l.id().as_str()), None);
        };
        refused(&mut store, &b);
        // A Launch without resources is not held back by the permit.
        store.register_launch(&n, "un", "[]", 1).unwrap();
        assert_eq!(permit_state(&store, "N"), None);

        for (event, state) in [
            (LaunchEvent::ScopeSpawned, "live"),
            (LaunchEvent::ProcessExited(0), "live"),
        ] {
            store.record_launch_event(a.id(), event, 2).unwrap();
            assert_eq!(permit_state(&store, "A").as_deref(), Some(state));
            refused(&mut store, &b);
        }
        store
            .record_launch_event(a.id(), LaunchEvent::ScopeReaped, 3)
            .unwrap();
        assert_eq!(permit_state(&store, "A").as_deref(), Some("gone"));
        store
            .register_launch_with(&b, "ub", "[]", &heavy(1), 4)
            .unwrap();

        for event in [
            LaunchEvent::ScopeSpawned,
            LaunchEvent::ProgressTimeout,
            LaunchEvent::ReapDeadlineExpired,
        ] {
            store.record_launch_event(b.id(), event, 5).unwrap();
        }
        assert_eq!(
            store.launch(b.id()).unwrap().unwrap().state(),
            LaunchState::Failed(FailureReason::ReapUnconfirmed)
        );
        assert_eq!(permit_state(&store, "B").as_deref(), Some("live"));
        refused(&mut store, &c);
        store
            .confirm_terminal_permit(&PermitOp::ConfirmGone(ScopeId {
                launch: b.id().clone(),
                generation: b.generation(),
            }))
            .unwrap();
        store
            .register_launch_with(&c, "uc", "[]", &heavy(1), 6)
            .unwrap();
    }

    /// A timeout is not absence, but a later authoritative probe must
    /// unblock the next generation without rewriting the old Launch history.
    #[test]
    fn independently_confirmed_reap_allows_publication_after_timeout() {
        let (_dir, mut store) = store();
        let first = launch("first");
        let next = Launch::registered(
            LaunchId::new("next").unwrap(),
            first.attempt().clone(),
            Generation(6),
        );
        let claims = LaunchClaims {
            artifact_role: Some(tomte_core::evidence::ReviewRole::Reviewer),
            ..LaunchClaims::NONE
        };
        store
            .register_launch_with(&first, "uf", "[]", &claims, 0)
            .unwrap();
        for event in [
            LaunchEvent::ScopeSpawned,
            LaunchEvent::StopRequested,
            LaunchEvent::ReapDeadlineExpired,
        ] {
            store.record_launch_event(first.id(), event, 1).unwrap();
        }
        assert!(matches!(
            store.register_launch_with(&next, "un", "[]", &claims, 2),
            Err(Error::Admission(_))
        ));
        store
            .confirm_terminal_permit(&PermitOp::ConfirmGone(ScopeId {
                launch: first.id().clone(),
                generation: first.generation(),
            }))
            .unwrap();
        store
            .register_launch_with(&next, "un", "[]", &claims, 3)
            .unwrap();
        assert_eq!(
            store.launch(first.id()).unwrap().unwrap().state(),
            LaunchState::Failed(FailureReason::ReapUnconfirmed)
        );
    }

    /// Catches a staged Launch with no resource class that leaves no permit
    /// row, so its confirmed absence after a setup failure is never
    /// recorded and a successor cannot prove the old scope gone: the empty
    /// reservation exists, takes no capacity, outlives `SetupTimeout`, and
    /// only a confirmed gone ends it.
    #[test]
    fn staged_artifacts_reserve_an_empty_class_permit() {
        let (_dir, mut store) = store();
        let (staged, h) = (launch("S"), launch("H"));
        let claims = LaunchClaims {
            resources: BTreeSet::new(),
            artifact_role: Some(tomte_core::evidence::ReviewRole::Reviewer),
            ..heavy(1)
        };
        store
            .register_launch_with(&staged, "us", "[]", &claims, 1)
            .unwrap();
        assert_eq!(permit_state(&store, "S").as_deref(), Some("reserved"));
        store
            .register_launch_with(&h, "uh", "[]", &heavy(1), 1)
            .unwrap();
        store
            .record_launch_event(staged.id(), LaunchEvent::SetupTimeout, 2)
            .unwrap();
        assert_eq!(permit_state(&store, "S").as_deref(), Some("reserved"));
        assert_eq!(store.restart_permits().unwrap(), 2);
        store
            .confirm_terminal_permit(&PermitOp::ConfirmGone(ScopeId {
                launch: staged.id().clone(),
                generation: staged.generation(),
            }))
            .unwrap();
        assert_eq!(permit_state(&store, "S").as_deref(), Some("gone"));
    }

    #[test]
    fn every_event_round_trips() {
        for event in [
            LaunchEvent::CapabilityProbeFailed,
            LaunchEvent::SetupTimeout,
            LaunchEvent::StopRequested,
            LaunchEvent::DaemonRestarted,
            LaunchEvent::ScopeSpawned,
            LaunchEvent::ProcessExited(-1),
            LaunchEvent::ProcessExited(137),
            LaunchEvent::ProgressTimeout,
            LaunchEvent::HeartbeatTimedOut,
            LaunchEvent::ScopeConfirmedLive,
            LaunchEvent::OwnerReauthorized,
            LaunchEvent::ReauthorizationDeadlineExpired,
            LaunchEvent::ScopeConfirmedGone,
            LaunchEvent::ProbeDeadlineExpired,
            LaunchEvent::ScopeReaped,
            LaunchEvent::ReapDeadlineExpired,
            LaunchEvent::ReportConsumed,
            LaunchEvent::ReportMissing,
            LaunchEvent::ReportInvalid,
            LaunchEvent::AckDeadlineExpired,
        ] {
            assert_eq!(decode_event(&encode_event(event)), Some(event));
        }
        assert_eq!(decode_event("ProcessExited:x"), None);
    }
}

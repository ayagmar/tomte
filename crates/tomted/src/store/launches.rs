//! The durable Launch registry. Like intents, a Launch is stored as its
//! registration plus its events and rebuilt by replaying them through
//! `tomte_core::launch::Launch::apply`; the `state` column is a label.

use rusqlite::{Connection, OptionalExtension as _, TransactionBehavior, params};
use tomte_core::ids::{AttemptId, Generation, LaunchId};
use tomte_core::launch::{Launch, LaunchEvent, LaunchState};

use super::{Store, int, uint};
use crate::error::{Error, Result};

impl Store {
    /// Registers `launch` in `Preparing`, with its scope unit and rendered
    /// manifest, before anything is spawned.
    pub fn register_launch(
        &mut self,
        launch: &Launch,
        scope_unit: &str,
        manifest: &str,
        now: u64,
    ) -> Result<()> {
        if launch.state() != LaunchState::Preparing {
            return Err(Error::Invalid(format!(
                "launch {} registered in {:?}, not Preparing",
                launch.id(),
                launch.state()
            )));
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO launches (launch_id, attempt_id, generation, scope_unit, manifest,
                                   state, terminal, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?7)",
            params![
                launch.id().as_str(),
                launch.attempt().as_str(),
                int(launch.generation().0),
                scope_unit,
                manifest,
                state_label(launch.state()),
                int(now)
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Applies `event` to the registered Launch `id` and appends it. A
    /// refused event writes nothing and is returned as `Admission`.
    pub fn record_launch_event(
        &mut self,
        id: &LaunchId,
        event: LaunchEvent,
        now: u64,
    ) -> Result<Launch> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (current, seq) =
            load_launch(&tx, id)?.ok_or_else(|| Error::NotFound(format!("launch {id}")))?;
        let next = current
            .apply(event)
            .map_err(|refusal| Error::Admission(format!("launch {id}: {event:?}: {refusal:?}")))?
            .launch;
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
        tx.commit()?;
        Ok(next)
    }

    /// One registered Launch, replayed.
    pub fn launch(&self, id: &LaunchId) -> Result<Option<Launch>> {
        Ok(load_launch(&self.conn, id)?.map(|(launch, _)| launch))
    }

    /// Every registered Launch not in a terminal state, oldest first.
    pub fn open_launches(&self) -> Result<Vec<Launch>> {
        let mut stmt = self
            .conn
            .prepare("SELECT launch_id FROM launches WHERE terminal = 0 ORDER BY rowid")?;
        let ids = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        ids.into_iter()
            .map(|id| {
                let id = LaunchId::new(id);
                self.launch(&id)?
                    .ok_or_else(|| Error::NotFound(format!("launch {id}")))
            })
            .collect()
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
    let mut launch = Launch::registered(
        id.clone(),
        AttemptId::new(attempt),
        Generation(uint(generation)),
    );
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
        Launch::registered(LaunchId::new(id), AttemptId::new("att"), Generation(5))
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
        assert_eq!(store.open_launches().unwrap(), vec![b.clone()]);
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

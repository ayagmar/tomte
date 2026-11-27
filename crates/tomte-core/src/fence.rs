//! Generation fencing decision rule (ADR-0002 §4).
//!
//! [`FenceTable`] is the pure value behind `tomted`'s atomic ordering point:
//! the daemon holds it behind its own synchronization and asks
//! [`FenceTable::admit`] immediately before every external dispatch. A fresh
//! table admits nothing, so every pre-restart token is denied by default.

use std::collections::BTreeMap;

use crate::ids::{Generation, LaunchId};

/// The fencing record for one Launch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FenceEntry {
    /// Dispatch is admitted for exactly this generation.
    Authorized(Generation),
    /// Dispatch is refused; fencing is sticky for the life of the table.
    Fenced(Generation),
}

/// The result of the dispatch gate at the atomic ordering point.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    /// The generation is authorized: the dispatch crosses the ordering point.
    Admitted,
    /// The dispatch is refused before anything leaves the daemon.
    Refused(FenceRefusal),
}

/// Why the gate refused a dispatch or an authorization.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FenceRefusal {
    /// No entry: never authorized since this table was created (restart
    /// deny-by-default).
    NotAuthorized,
    /// The Launch was fenced.
    Fenced,
    /// The presented generation is not the Launch's generation.
    StaleGeneration,
}

/// Per-launch generation fencing state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FenceTable {
    entries: BTreeMap<LaunchId, FenceEntry>,
}

impl FenceTable {
    /// The table at daemon start: empty, so every dispatch is refused until a
    /// Launch is (re)authorized by its state machine.
    pub fn at_startup() -> Self {
        Self::default()
    }

    /// Authorizes dispatch for `launch` at `generation`. Idempotent for the
    /// same generation; refused once fenced or for a different generation,
    /// because a Launch's generation is immutable.
    pub fn authorize(
        &mut self,
        launch: &LaunchId,
        generation: Generation,
    ) -> Result<(), FenceRefusal> {
        match self.entries.get(launch) {
            None => {
                self.entries
                    .insert(launch.clone(), FenceEntry::Authorized(generation));
                Ok(())
            }
            Some(FenceEntry::Authorized(current)) if *current == generation => Ok(()),
            Some(FenceEntry::Authorized(_)) => Err(FenceRefusal::StaleGeneration),
            Some(FenceEntry::Fenced(_)) => Err(FenceRefusal::Fenced),
        }
    }

    /// Fences `launch`: every later dispatch for it is refused. Fencing a
    /// Launch that was never authorized still records the fence.
    pub fn fence(&mut self, launch: &LaunchId, generation: Generation) {
        let fenced_generation = match self.entries.get(launch) {
            Some(FenceEntry::Authorized(current) | FenceEntry::Fenced(current)) => *current,
            None => generation,
        };
        self.entries
            .insert(launch.clone(), FenceEntry::Fenced(fenced_generation));
    }

    /// The dispatch gate.
    pub fn admit(&self, launch: &LaunchId, generation: Generation) -> Admission {
        match self.entries.get(launch) {
            None => Admission::Refused(FenceRefusal::NotAuthorized),
            Some(FenceEntry::Fenced(_)) => Admission::Refused(FenceRefusal::Fenced),
            Some(FenceEntry::Authorized(current)) if *current == generation => Admission::Admitted,
            Some(FenceEntry::Authorized(_)) => Admission::Refused(FenceRefusal::StaleGeneration),
        }
    }

    /// The entry for `launch`, if any.
    pub fn entry(&self, launch: &LaunchId) -> Option<FenceEntry> {
        self.entries.get(launch).copied()
    }
}

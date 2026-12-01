//! The daemon's atomic fence: `tomte_core`'s [`FenceRule`] plus per-Launch
//! bearer tokens and the set of dispatches that crossed the ordering point,
//! all behind one mutex (ADR-0002 §4).
//!
//! The mutex is the single ordering point. [`FenceTable::cross`] checks the
//! token and the rule and records the dispatch as in flight in one critical
//! section; [`FenceTable::fence`] records the fence in another. So every
//! dispatch either crossed before the fence, and is listed by
//! [`FenceTable::in_flight`] until its outcome is authoritatively known, or
//! is refused. A dispatch that ends ambiguously (timeout, lost response)
//! stays listed as `OutcomeUnknown` until [`FenceTable::settle`]. The lock
//! is never held across I/O.
//!
//! Tokens live only in memory. A fresh table, created on every daemon start,
//! knows no token and no authorization, so every pre-restart token is denied.

use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use rustix::rand::{GetRandomFlags, getrandom};
use tomte_core::fence::{Admission, FenceEntry, FenceRefusal, FenceTable as FenceRule};
use tomte_core::ids::{Generation, LaunchId, OpId};

/// Token length in bytes.
const TOKEN_BYTES: usize = 32;

/// A Launch's bearer token for its broker socket: 32 bytes from the kernel
/// CSPRNG, bound to one `(launch, generation)`. It has no `PartialEq`: the
/// only comparison is constant-time, inside the gate. `Debug` never prints
/// it.
#[derive(Clone)]
pub struct BrokerToken([u8; TOKEN_BYTES]);

impl BrokerToken {
    /// A fresh random token.
    pub fn generate() -> io::Result<Self> {
        let mut bytes = [0u8; TOKEN_BYTES];
        let mut filled = 0;
        while let Some(rest) = bytes.get_mut(filled..)
            && !rest.is_empty()
        {
            filled += getrandom(rest, GetRandomFlags::empty())?;
        }
        Ok(Self(bytes))
    }

    /// Parses the hex form written to the Launch's token file.
    pub fn from_hex(text: &str) -> Option<Self> {
        let text = text.trim();
        if text.len() != TOKEN_BYTES * 2 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let mut bytes = [0u8; TOKEN_BYTES];
        let (pairs, rest) = text.as_bytes().as_chunks::<2>();
        if !rest.is_empty() {
            return None;
        }
        for (byte, pair) in bytes.iter_mut().zip(pairs) {
            let hex = std::str::from_utf8(pair).ok()?;
            *byte = u8::from_str_radix(hex, 16).ok()?;
        }
        Some(Self(bytes))
    }

    /// The hex form.
    pub fn to_hex(&self) -> String {
        self.0.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// Compares in constant time, so timing does not reveal a prefix.
    fn matches(&self, other: &Self) -> bool {
        constant_time_eq::constant_time_eq_32(&self.0, &other.0)
    }
}

impl fmt::Debug for BrokerToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("BrokerToken(..)")
    }
}

/// Why the gate refused a broker call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateRefusal {
    /// The token is not this Launch's current token (another Launch's, a
    /// pre-restart one, or garbage), and the Launch is not fenced.
    BadToken,
    /// The fence rule refused: never authorized since this daemon started,
    /// fenced, or a stale generation.
    Fence(FenceRefusal),
}

impl GateRefusal {
    /// The wire name, also used in reports.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::BadToken => "bad-token",
            Self::Fence(FenceRefusal::NotAuthorized) => "not-authorized",
            Self::Fence(FenceRefusal::Fenced) => "fenced",
            Self::Fence(FenceRefusal::StaleGeneration) => "stale-generation",
        }
    }
}

/// Where a crossed dispatch stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchPhase {
    /// The external call is running.
    Dispatching,
    /// The call ended without an authoritative outcome (timeout, lost
    /// response, ambiguous error); kept until [`FenceTable::settle`].
    OutcomeUnknown,
}

/// A dispatch that crossed the ordering point and whose outcome is not
/// authoritatively known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InFlight {
    /// The Launch it was made for.
    pub launch: LaunchId,
    /// The generation it was admitted at.
    pub generation: Generation,
    /// Its correlation key.
    pub op: OpId,
    /// Where it stands.
    pub phase: DispatchPhase,
}

#[derive(Debug, Default)]
struct Inner {
    rule: FenceRule,
    tokens: BTreeMap<LaunchId, (Generation, BrokerToken)>,
    in_flight: BTreeMap<u64, InFlight>,
    next_ticket: u64,
}

impl Inner {
    /// Token check, then the rule. A fenced or unauthorized Launch is
    /// reported as such whatever token is presented, so the refusal names
    /// the fence state rather than a token problem.
    fn gate(&self, launch: &LaunchId, presented: &BrokerToken) -> Result<Generation, GateRefusal> {
        let Some((generation, token)) = self.tokens.get(launch) else {
            return Err(match self.rule.entry(launch) {
                Some(FenceEntry::Fenced(_)) => GateRefusal::Fence(FenceRefusal::Fenced),
                Some(FenceEntry::Authorized(_)) | None => {
                    GateRefusal::Fence(FenceRefusal::NotAuthorized)
                }
            });
        };
        match self.rule.admit(launch, *generation) {
            Admission::Refused(refusal) => Err(GateRefusal::Fence(refusal)),
            Admission::Admitted if token.matches(presented) => Ok(*generation),
            Admission::Admitted => Err(GateRefusal::BadToken),
        }
    }
}

/// The daemon's fence table, shared by the stop path and the broker gate.
#[derive(Debug, Default)]
pub struct FenceTable {
    inner: Mutex<Inner>,
}

impl FenceTable {
    /// The table at daemon start: no tokens, nothing authorized.
    pub fn at_startup() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Mints the token for `launch` at `generation`, replacing any earlier
    /// one. The token admits nothing until the Launch machine authorizes.
    pub fn issue_token(
        &self,
        launch: &LaunchId,
        generation: Generation,
    ) -> io::Result<BrokerToken> {
        let token = BrokerToken::generate()?;
        self.lock()
            .tokens
            .insert(launch.clone(), (generation, token.clone()));
        Ok(token)
    }

    /// The `Authorize(gen)` effect.
    pub fn authorize(&self, launch: &LaunchId, generation: Generation) -> Result<(), FenceRefusal> {
        self.lock().rule.authorize(launch, generation)
    }

    /// The `Revoke(gen)` effect: after this returns no call for `launch`
    /// crosses the ordering point. Returns the calls that crossed before
    /// and are still running; their external outcomes are unknown.
    pub fn fence(&self, launch: &LaunchId, generation: Generation) -> Vec<InFlight> {
        let mut inner = self.lock();
        inner.rule.fence(launch, generation);
        in_flight_for(&inner, launch)
    }

    /// The early check a broker runs before its pre-dispatch work. It is
    /// not the ordering point: [`FenceTable::cross`] checks again.
    pub fn check(&self, launch: &LaunchId, token: &BrokerToken) -> Result<Generation, GateRefusal> {
        self.lock().gate(launch, token)
    }

    /// The ordering point, immediately before an external dispatch. An
    /// admitted call stays listed until [`Crossed::settled`]; a ticket
    /// dropped any other way leaves it `OutcomeUnknown`.
    pub fn cross(
        self: &Arc<Self>,
        launch: &LaunchId,
        token: &BrokerToken,
        op: OpId,
    ) -> Result<Crossed, GateRefusal> {
        let mut inner = self.lock();
        let generation = inner.gate(launch, token)?;
        let ticket = inner.next_ticket;
        inner.next_ticket = ticket.wrapping_add(1);
        inner.in_flight.insert(
            ticket,
            InFlight {
                launch: launch.clone(),
                generation,
                op,
                phase: DispatchPhase::Dispatching,
            },
        );
        Ok(Crossed {
            table: Arc::clone(self),
            ticket,
            settled: false,
        })
    }

    /// An authoritative observer settled `op`'s unknown outcome: it is no
    /// longer reported. Returns whether an entry was removed.
    pub fn settle(&self, launch: &LaunchId, op: &OpId) -> bool {
        let mut inner = self.lock();
        let before = inner.in_flight.len();
        inner.in_flight.retain(|_, f| {
            !(&f.launch == launch && &f.op == op && f.phase == DispatchPhase::OutcomeUnknown)
        });
        inner.in_flight.len() != before
    }

    /// Calls for `launch` that crossed and whose outcome is not known.
    pub fn in_flight(&self, launch: &LaunchId) -> Vec<InFlight> {
        in_flight_for(&self.lock(), launch)
    }

    /// Publish only the revoked scopes, never an old snapshot of the rule.
    /// A concurrent stop or unrelated authorization survives publication.
    pub(crate) fn revoke_scopes(&self, scopes: &[tomte_core::schedule::ScopeId]) {
        let mut inner = self.lock();
        for scope in scopes {
            inner.rule.fence(&scope.launch, scope.generation);
        }
    }

    /// A copy of the fence rule.
    pub fn rule(&self) -> FenceRule {
        self.lock().rule.clone()
    }
}

fn in_flight_for(inner: &Inner, launch: &LaunchId) -> Vec<InFlight> {
    inner
        .in_flight
        .values()
        .filter(|f| &f.launch == launch)
        .cloned()
        .collect()
}

/// A dispatch past the ordering point. [`Crossed::settled`] records an
/// authoritative outcome; dropping it otherwise marks the outcome unknown.
#[derive(Debug)]
pub struct Crossed {
    table: Arc<FenceTable>,
    ticket: u64,
    settled: bool,
}

impl Crossed {
    /// The dispatcher knows the outcome authoritatively (applied, or
    /// rejected before any effect): the call is no longer listed.
    pub fn settled(mut self) {
        self.settled = true;
        self.table.lock().in_flight.remove(&self.ticket);
    }
}

impl Drop for Crossed {
    fn drop(&mut self) {
        if !self.settled
            && let Some(f) = self.table.lock().in_flight.get_mut(&self.ticket)
        {
            f.phase = DispatchPhase::OutcomeUnknown;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;
    use std::thread;

    const GEN: Generation = Generation(4);

    fn authorized(id: &str) -> (Arc<FenceTable>, LaunchId, BrokerToken) {
        let table = FenceTable::at_startup();
        let launch = LaunchId::new(id).unwrap();
        let token = table.issue_token(&launch, GEN).unwrap();
        table.authorize(&launch, GEN).unwrap();
        (table, launch, token)
    }

    /// Catches a token admitted for another Launch, a token admitted before
    /// authorization, and a revoked token still admitted.
    #[test]
    fn token_is_bound_to_its_launch_and_dies_with_the_fence() {
        let (table, a, a_token) = authorized("A");
        let b = LaunchId::new("B").unwrap();
        let b_token = table.issue_token(&b, GEN).unwrap();
        let refused = |l: &LaunchId, t: &BrokerToken| table.check(l, t).unwrap_err();
        assert_eq!(
            refused(&b, &b_token),
            GateRefusal::Fence(FenceRefusal::NotAuthorized)
        );
        table.authorize(&b, GEN).unwrap();
        assert_eq!(table.check(&a, &a_token), Ok(GEN));
        assert_eq!(refused(&a, &b_token), GateRefusal::BadToken);
        assert_eq!(refused(&b, &a_token), GateRefusal::BadToken);
        assert!(table.fence(&a, GEN).is_empty());
        assert_eq!(
            refused(&a, &a_token),
            GateRefusal::Fence(FenceRefusal::Fenced)
        );
        // Fencing is sticky: neither a new token nor a re-authorization
        // reopens the Launch.
        let fresh = table.issue_token(&a, GEN).unwrap();
        assert_eq!(table.authorize(&a, GEN), Err(FenceRefusal::Fenced));
        assert_eq!(
            refused(&a, &fresh),
            GateRefusal::Fence(FenceRefusal::Fenced)
        );
    }

    /// Restart deny-by-default: a table built at startup knows no token, so
    /// a token from the previous daemon is refused even for a Launch
    /// authorized again under a new token.
    #[test]
    fn pre_restart_token_is_denied() {
        let (_, launch, old) = authorized("L");
        let restarted = FenceTable::at_startup();
        assert_eq!(
            restarted.check(&launch, &old),
            Err(GateRefusal::Fence(FenceRefusal::NotAuthorized))
        );
        restarted.issue_token(&launch, GEN).unwrap();
        restarted.authorize(&launch, GEN).unwrap();
        assert_eq!(restarted.check(&launch, &old), Err(GateRefusal::BadToken));
    }

    fn ops(list: Vec<InFlight>) -> Vec<(OpId, DispatchPhase)> {
        list.into_iter().map(|f| (f.op, f.phase)).collect()
    }

    /// Dispatch wins: a call past the ordering point when the fence lands
    /// is reported by the fence, and leaves the set once settled. A call
    /// that ended ambiguously before the fence is reported too, and stays
    /// until an authoritative settle. Catches a stop report that cannot see
    /// an in-flight or ambiguous external call.
    #[test]
    fn fence_reports_running_and_ambiguous_calls_until_settled() {
        let (table, launch, token) = authorized("D");
        table
            .cross(&launch, &token, OpId::new("done").unwrap())
            .unwrap()
            .settled();
        drop(
            table
                .cross(&launch, &token, OpId::new("timed-out").unwrap())
                .unwrap(),
        );
        let running = table
            .cross(&launch, &token, OpId::new("running").unwrap())
            .unwrap();
        assert_eq!(
            ops(table.fence(&launch, GEN)),
            [
                (
                    OpId::new("timed-out").unwrap(),
                    DispatchPhase::OutcomeUnknown
                ),
                (OpId::new("running").unwrap(), DispatchPhase::Dispatching),
            ]
        );
        drop(running);
        assert_eq!(
            ops(table.in_flight(&launch)),
            [
                (
                    OpId::new("timed-out").unwrap(),
                    DispatchPhase::OutcomeUnknown
                ),
                (OpId::new("running").unwrap(), DispatchPhase::OutcomeUnknown),
            ]
        );
        assert!(table.settle(&launch, &OpId::new("timed-out").unwrap()));
        assert!(table.settle(&launch, &OpId::new("running").unwrap()));
        assert!(table.in_flight(&launch).is_empty());
    }

    #[test]
    fn token_hex_round_trips_and_rejects_garbage() {
        let token = BrokerToken::generate().unwrap();
        let parsed = BrokerToken::from_hex(&token.to_hex()).unwrap();
        assert!(parsed.matches(&token));
        assert!(!BrokerToken::generate().unwrap().matches(&token));
        assert!(BrokerToken::from_hex("zz").is_none());
        assert!(BrokerToken::from_hex(&"g".repeat(64)).is_none());
        assert!(BrokerToken::from_hex(&"+f".repeat(32)).is_none());
    }

    /// Racing callers against one fence, over many interleavings: every
    /// admitted call is in the in-flight set while it runs, every call after
    /// the fence is refused as `Fenced`, the fence reports only calls that
    /// really crossed, and the set drains. Catches an admitted dispatch the
    /// stop report cannot see, and admission after a fence.
    #[test]
    fn every_call_is_refused_or_reported_by_the_fence() {
        for round in 0..200u64 {
            let (table, launch, token) = authorized("R");
            let callers = 4;
            let start = Arc::new(Barrier::new(callers + 1));
            let handles: Vec<_> = (0..callers)
                .map(|i| {
                    let (table, launch, token, start) = (
                        Arc::clone(&table),
                        launch.clone(),
                        token.clone(),
                        Arc::clone(&start),
                    );
                    thread::spawn(move || {
                        start.wait();
                        let op = OpId::new(format!("op-{round}-{i}")).unwrap();
                        match table.cross(&launch, &token, op.clone()) {
                            // Hold the dispatch open for odd callers so some
                            // are still in flight when the fence lands.
                            Ok(crossed) => {
                                if i % 2 == 1 {
                                    thread::yield_now();
                                }
                                let still = table.in_flight(&launch).iter().any(|f| f.op == op);
                                assert!(still, "admitted call missing from in-flight set");
                                crossed.settled();
                                Some(op)
                            }
                            Err(refusal) => {
                                assert_eq!(refusal, GateRefusal::Fence(FenceRefusal::Fenced));
                                None
                            }
                        }
                    })
                })
                .collect();
            start.wait();
            let unknown = table.fence(&launch, GEN);
            let after = table.cross(&launch, &token, OpId::new("late").unwrap());
            assert_eq!(after.unwrap_err(), GateRefusal::Fence(FenceRefusal::Fenced));
            let admitted: Vec<OpId> = handles
                .into_iter()
                .filter_map(|h| h.join().unwrap())
                .collect();
            for f in &unknown {
                assert!(
                    admitted.contains(&f.op),
                    "reported a call that never crossed"
                );
            }
            assert!(table.in_flight(&launch).is_empty());
        }
    }
}

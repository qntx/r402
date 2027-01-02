//! An in-memory [`SettlementLedger`] for single-process facilitators and
//! tests.
//!
//! It is atomic only within one process: a facilitator with more than one
//! process serving `/settle` needs a shared durable ledger. It is bounded:
//! at capacity it first drops expired entries and then refuses new keys
//! with [`LedgerError::Full`] instead of evicting live reservations (see
//! [`MemoryLedger::new`] for sizing).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::BoxFuture;
use crate::settlement::{
    Broadcast, ClaimantKey, Completion, Lease, LedgerError, LedgerStats, Reservation,
    SettledOutcome, SettlementKey, SettlementLedger,
};
use crate::time::{Clock, UnixTime};

#[derive(Debug)]
enum State {
    Reserved,
    Pending {
        broadcast: Broadcast,
        since: UnixTime,
    },
    Settled(SettledOutcome),
}

#[derive(Debug)]
struct Entry {
    token: u64,
    reconcile: u64,
    expires: UnixTime,
    claimant: Option<ClaimantKey>,
    state: State,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    Holder,
    Reconciler,
}

impl Entry {
    fn live(&self, now: UnixTime) -> bool {
        self.expires > now
            || match &self.state {
                State::Reserved => false,
                State::Pending { broadcast, .. } => broadcast.context.is_some(),
                State::Settled(outcome) => outcome.pinned(),
            }
    }

    fn reservation(&self, key: &SettlementKey) -> Reservation {
        match &self.state {
            State::Reserved => Reservation::InFlight,
            State::Pending { broadcast, .. } => Reservation::Pending {
                lease: Lease::new(key.clone(), self.reconcile),
                broadcast: broadcast.clone(),
                claimant: self.claimant.clone(),
            },
            State::Settled(outcome) => Reservation::Settled {
                outcome: outcome.clone(),
                claimant: self.claimant.clone(),
            },
        }
    }

    fn tally(&self, stats: &mut LedgerStats, oldest: &mut Option<UnixTime>) {
        match &self.state {
            State::Reserved => stats.reserved += 1,
            State::Pending { since, .. } => {
                stats.pending += 1;
                *oldest = Some(oldest.map_or(*since, |oldest| oldest.min(*since)));
            }
            State::Settled(_) => stats.settled += 1,
        }
    }
}

#[derive(Debug, Default)]
struct Entries {
    map: BTreeMap<SettlementKey, Entry>,
    next_token: u64,
}

/// A bounded, single-process settlement ledger.
pub struct MemoryLedger {
    capacity: usize,
    clock: Arc<dyn Clock>,
    entries: Mutex<Entries>,
}

impl std::fmt::Debug for MemoryLedger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MemoryLedger")
            .field("capacity", &self.capacity)
            .finish_non_exhaustive()
    }
}

const fn role_of(entry: &Entry, token: u64) -> Option<Role> {
    if entry.token == token {
        Some(Role::Holder)
    } else if entry.reconcile == token {
        Some(Role::Reconciler)
    } else {
        None
    }
}

impl MemoryLedger {
    /// A ledger holding at most `capacity` live keys, reading time from
    /// `clock`.
    ///
    /// The payment window and settle deadline establish the earliest
    /// expiry. Chain-bound broadcasts stay pinned unless a finalized
    /// failure proves the payment cannot succeed. Other entries remain
    /// available for replay for as long as the payment can
    /// still land. A payment valid for years (a far-future EIP-3009
    /// `validBefore`) therefore holds its entry for years. Size `capacity`
    /// for the most payments accepted within the longest validity window
    /// the facilitator lets through verification; once it is reached the
    /// ledger refuses new payments ([`LedgerError::Full`], a
    /// [`FaultKind::LedgerFull`](crate::error::FaultKind::LedgerFull)
    /// fault) until entries expire, instead of evicting live ones.
    #[must_use]
    pub fn new(capacity: usize, clock: Arc<dyn Clock>) -> Self {
        Self {
            capacity,
            clock,
            entries: Mutex::new(Entries::default()),
        }
    }

    fn with<T>(
        &self,
        f: impl FnOnce(&mut Entries, UnixTime) -> Result<T, LedgerError>,
    ) -> Result<T, LedgerError> {
        let now = self.clock.now();
        let mut entries = self
            .entries
            .lock()
            .map_err(|_| LedgerError::Unavailable("lock poisoned".to_owned()))?;
        f(&mut entries, now)
    }

    fn reserve_now(
        &self,
        key: &SettlementKey,
        claimant: Option<&ClaimantKey>,
        ttl: Duration,
    ) -> Result<Reservation, LedgerError> {
        let capacity = self.capacity;
        self.with(|entries, now| {
            if let Some(entry) = entries.map.get(key).filter(|entry| entry.live(now)) {
                return Ok(entry.reservation(key));
            }
            if !entries.map.contains_key(key) && entries.map.len() >= capacity {
                entries.map.retain(|_, entry| entry.live(now));
            }
            if !entries.map.contains_key(key) && entries.map.len() >= capacity {
                return Err(LedgerError::Full);
            }
            let token = entries.next_token;
            entries.next_token = token.wrapping_add(2);
            let entry = Entry {
                token,
                reconcile: token.wrapping_add(1),
                expires: now.saturating_add(ttl),
                claimant: claimant.cloned(),
                state: State::Reserved,
            };
            entries.map.insert(key.clone(), entry);
            Ok(Reservation::Acquired(Lease::new(key.clone(), token)))
        })
    }

    fn update(
        &self,
        lease: &Lease,
        f: impl FnOnce(&mut Entry, Role, UnixTime) -> Result<bool, LedgerError>,
    ) -> Result<(), LedgerError> {
        self.with(|entries, now| {
            let (entry, role) = entries
                .map
                .get_mut(lease.key())
                .filter(|entry| entry.live(now))
                .and_then(|entry| role_of(entry, lease.token()).map(|role| (entry, role)))
                .ok_or(LedgerError::LeaseLost)?;
            if f(entry, role, now)? {
                entries.map.remove(lease.key());
            }
            Ok(())
        })
    }
}

impl SettlementLedger for MemoryLedger {
    fn reserve<'a>(
        &'a self,
        key: &'a SettlementKey,
        claimant: Option<&'a ClaimantKey>,
        ttl: Duration,
    ) -> BoxFuture<'a, Result<Reservation, LedgerError>> {
        Box::pin(std::future::ready(self.reserve_now(key, claimant, ttl)))
    }

    fn record_broadcast<'a>(
        &'a self,
        lease: &'a Lease,
        broadcast: &'a Broadcast,
    ) -> BoxFuture<'a, Result<(), LedgerError>> {
        let result = self.update(lease, |entry, role, now| match (&entry.state, role) {
            (State::Reserved, Role::Holder) => {
                entry.state = State::Pending {
                    broadcast: broadcast.clone(),
                    since: now,
                };
                Ok(false)
            }
            (
                State::Pending {
                    broadcast: recorded,
                    ..
                },
                Role::Holder,
            ) if recorded == broadcast => Ok(false),
            _ => Err(LedgerError::Conflict),
        });
        Box::pin(std::future::ready(result))
    }

    fn complete<'a>(
        &'a self,
        lease: &'a Lease,
        outcome: &'a SettledOutcome,
    ) -> BoxFuture<'a, Result<Completion, LedgerError>> {
        let result = self.with(|entries, now| {
            let entry = entries
                .map
                .get_mut(lease.key())
                .filter(|entry| entry.live(now))
                .filter(|entry| role_of(entry, lease.token()).is_some())
                .ok_or(LedgerError::LeaseLost)?;
            match &entry.state {
                State::Pending { broadcast, .. }
                    if broadcast.context.is_some() && broadcast != outcome.broadcast() =>
                {
                    Err(LedgerError::Conflict)
                }
                State::Reserved | State::Pending { .. } => {
                    entry.state = State::Settled(outcome.clone());
                    Ok(Completion::Stored)
                }
                State::Settled(recorded) if recorded == outcome => Ok(Completion::AlreadyStored),
                State::Settled(_) => Err(LedgerError::Conflict),
            }
        });
        Box::pin(std::future::ready(result))
    }

    fn release<'a>(&'a self, lease: &'a Lease) -> BoxFuture<'a, Result<(), LedgerError>> {
        let result = self.update(lease, |entry, role, _| match (&entry.state, role) {
            (State::Reserved | State::Pending { .. }, Role::Holder) => Ok(true),
            _ => Err(LedgerError::Conflict),
        });
        Box::pin(std::future::ready(result))
    }

    fn stats(&self) -> BoxFuture<'_, Result<LedgerStats, LedgerError>> {
        let result = self.with(|entries, now| {
            let mut stats = LedgerStats::default();
            let mut oldest: Option<UnixTime> = None;
            for entry in entries.map.values().filter(|entry| entry.live(now)) {
                entry.tally(&mut stats, &mut oldest);
            }
            stats.oldest_pending = oldest.map(|since| now.saturating_since(since));
            Ok(stats)
        });
        Box::pin(std::future::ready(result))
    }
}

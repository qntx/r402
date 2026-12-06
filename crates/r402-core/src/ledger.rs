//! An in-memory [`SettlementLedger`] for single-process facilitators and
//! tests.
//!
//! It is atomic only within one process: a facilitator with more than one
//! process serving `/settle` needs a shared durable ledger. It is bounded:
//! at capacity it first drops expired entries and then refuses new keys
//! with [`LedgerError::Full`] instead of evicting live reservations.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::BoxFuture;
use crate::settlement::{
    Broadcast, Lease, LedgerError, Reservation, SettledOutcome, SettlementKey, SettlementLedger,
};
use crate::time::{Clock, UnixTime};

#[derive(Debug)]
enum State {
    Reserved,
    Pending(Broadcast),
    Settled(SettledOutcome),
}

#[derive(Debug)]
struct Entry {
    token: u64,
    expires: UnixTime,
    state: State,
}

impl Entry {
    fn reservation(&self, key: &SettlementKey) -> Reservation {
        match &self.state {
            State::Reserved => Reservation::InFlight,
            State::Pending(broadcast) => Reservation::Pending {
                lease: Lease::new(key.clone(), self.token),
                broadcast: broadcast.clone(),
            },
            State::Settled(outcome) => Reservation::Settled(outcome.clone()),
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

impl MemoryLedger {
    /// A ledger holding at most `capacity` live keys, reading time from
    /// `clock`.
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

    fn reserve_now(&self, key: &SettlementKey, ttl: Duration) -> Result<Reservation, LedgerError> {
        let capacity = self.capacity;
        self.with(|entries, now| {
            if let Some(entry) = entries.map.get(key).filter(|entry| entry.expires > now) {
                return Ok(entry.reservation(key));
            }
            if !entries.map.contains_key(key) && entries.map.len() >= capacity {
                entries.map.retain(|_, entry| entry.expires > now);
            }
            if !entries.map.contains_key(key) && entries.map.len() >= capacity {
                return Err(LedgerError::Full);
            }
            let token = entries.next_token;
            entries.next_token = token.wrapping_add(1);
            let entry = Entry {
                token,
                expires: now.saturating_add(ttl),
                state: State::Reserved,
            };
            entries.map.insert(key.clone(), entry);
            Ok(Reservation::Acquired(Lease::new(key.clone(), token)))
        })
    }

    fn update(
        &self,
        lease: &Lease,
        f: impl FnOnce(&mut Entry) -> Result<bool, LedgerError>,
    ) -> Result<(), LedgerError> {
        self.with(|entries, now| {
            let entry = entries
                .map
                .get_mut(lease.key())
                .filter(|entry| entry.token == lease.token() && entry.expires > now)
                .ok_or(LedgerError::LeaseLost)?;
            if f(entry)? {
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
        ttl: Duration,
    ) -> BoxFuture<'a, Result<Reservation, LedgerError>> {
        Box::pin(std::future::ready(self.reserve_now(key, ttl)))
    }

    fn record_broadcast<'a>(
        &'a self,
        lease: &'a Lease,
        broadcast: &'a Broadcast,
    ) -> BoxFuture<'a, Result<(), LedgerError>> {
        let result = self.update(lease, |entry| match &entry.state {
            State::Reserved => {
                entry.state = State::Pending(broadcast.clone());
                Ok(false)
            }
            State::Pending(recorded) if recorded == broadcast => Ok(false),
            State::Pending(_) | State::Settled(_) => Err(LedgerError::Conflict),
        });
        Box::pin(std::future::ready(result))
    }

    fn complete<'a>(
        &'a self,
        lease: &'a Lease,
        outcome: &'a SettledOutcome,
    ) -> BoxFuture<'a, Result<(), LedgerError>> {
        let result = self.update(lease, |entry| match &entry.state {
            State::Reserved | State::Pending(_) => {
                entry.state = State::Settled(outcome.clone());
                Ok(false)
            }
            State::Settled(recorded) if recorded == outcome => Ok(false),
            State::Settled(_) => Err(LedgerError::Conflict),
        });
        Box::pin(std::future::ready(result))
    }

    fn release<'a>(&'a self, lease: &'a Lease) -> BoxFuture<'a, Result<(), LedgerError>> {
        let result = self.update(lease, |entry| match entry.state {
            State::Reserved => Ok(true),
            State::Pending(_) | State::Settled(_) => Err(LedgerError::Conflict),
        });
        Box::pin(std::future::ready(result))
    }
}

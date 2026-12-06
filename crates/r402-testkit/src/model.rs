//! The reference model of the settlement state machine (architecture
//! §4.6), written independently of `r402_core::settle` and
//! `r402_core::ledger`.
//!
//! [`ModelLedger`] is a sequential specification of a settlement ledger;
//! replaying the ledger events of a trace through it checks that the real
//! ledger answered every call as a correct ledger would, in the order the
//! calls took effect. [`check_task`] is a specification of one settlement:
//! it reads the events of one task and either names the rule the driver
//! broke or returns the response the driver must have produced.

use std::collections::BTreeMap;

use r402_core::error::{ErrorCode, FaultKind, Rejection};
use r402_core::network::Network;
use r402_core::settlement::{
    Broadcast, Lease, LedgerError, Observation, Reservation, SettledOutcome, SettlementKey,
};
use r402_core::time::UnixTime;
use r402_core::wire::SettleResponse;

use crate::trace::{Event, Record};

/// A broken rule, with the offending event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Violation {
    /// What went wrong.
    pub rule: &'static str,
    /// The event at which it was detected, if any. Boxed: a [`Record`]
    /// is large and a `Violation` travels in `Result` errors.
    pub record: Option<Box<Record>>,
}

impl Violation {
    fn at(rule: &'static str, record: &Record) -> Self {
        Self {
            rule,
            record: Some(Box::new(record.clone())),
        }
    }
}

#[derive(Clone, Debug)]
enum State {
    Reserved,
    Pending(Broadcast),
    Settled(SettledOutcome),
}

#[derive(Clone, Debug)]
struct Entry {
    id: u64,
    expires: UnixTime,
    state: State,
}

/// The sequential specification of a settlement ledger.
#[derive(Debug, Default)]
pub struct ModelLedger {
    capacity: usize,
    entries: BTreeMap<SettlementKey, Entry>,
    leases: BTreeMap<(SettlementKey, u64), u64>,
    next_id: u64,
}

impl ModelLedger {
    /// A model holding at most `capacity` live keys.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            ..Self::default()
        }
    }

    fn live(&self, at: UnixTime) -> impl Iterator<Item = (&SettlementKey, &Entry)> {
        self.entries
            .iter()
            .filter(move |(_, entry)| entry.expires > at)
    }

    fn model_id(&self, lease: &Lease) -> Option<u64> {
        self.leases
            .get(&(lease.key().clone(), lease.token()))
            .copied()
    }

    fn reserve(
        &mut self,
        record: &Record,
        key: &SettlementKey,
        actual: &Reservation,
    ) -> Result<(), Violation> {
        let at = record.at;
        let mismatch = || {
            Violation::at(
                "ledger: reserve answered differently from the model",
                record,
            )
        };
        if let Some((_, entry)) = self.live(at).find(|(k, _)| *k == key) {
            let consistent = match (&entry.state, actual) {
                (State::Reserved, Reservation::InFlight) => true,
                (State::Pending(expected), Reservation::Pending { lease, broadcast }) => {
                    expected == broadcast && self.model_id(lease) == Some(entry.id)
                }
                (State::Settled(expected), Reservation::Settled(outcome)) => expected == outcome,
                _ => false,
            };
            return if consistent { Ok(()) } else { Err(mismatch()) };
        }
        let Reservation::Acquired(lease) = actual else {
            return Err(mismatch());
        };
        if lease.key() != key || self.leases.contains_key(&(key.clone(), lease.token())) {
            return Err(Violation::at("ledger: lease token reused", record));
        }
        let others = self.live(at).filter(|(k, _)| *k != key).count();
        if others >= self.capacity {
            return Err(Violation::at("ledger: acquired beyond capacity", record));
        }
        let id = self.next_id;
        self.next_id += 1;
        self.leases.insert((key.clone(), lease.token()), id);
        Ok(())
    }

    fn insert_reserved(&mut self, key: &SettlementKey, lease: &Lease, expires: UnixTime) {
        if let Some(id) = self.model_id(lease) {
            self.entries.insert(
                key.clone(),
                Entry {
                    id,
                    expires,
                    state: State::Reserved,
                },
            );
        }
    }

    fn holder(&mut self, lease: &Lease, at: UnixTime) -> Option<&mut Entry> {
        let id = self.model_id(lease)?;
        self.entries
            .get_mut(lease.key())
            .filter(|entry| entry.id == id && entry.expires > at)
    }

    /// Applies one ledger event and checks the real ledger's answer.
    ///
    /// # Errors
    ///
    /// The [`Violation`] when the answer differs from the model's.
    pub fn apply(&mut self, record: &Record) -> Result<(), Violation> {
        let at = record.at;
        match &record.event {
            Event::Reserve { injected: true, .. }
            | Event::RecordBroadcast { injected: true, .. }
            | Event::Complete { injected: true, .. }
            | Event::Release { injected: true, .. } => Ok(()),
            Event::Reserve {
                key, ttl, result, ..
            } => match result {
                Ok(actual) => {
                    self.reserve(record, key, actual)?;
                    if let Reservation::Acquired(lease) = actual {
                        self.insert_reserved(key, lease, at.saturating_add(*ttl));
                    }
                    Ok(())
                }
                Err(LedgerError::Full) => {
                    let free = self.live(at).all(|(k, _)| k != key);
                    let full = self.live(at).filter(|(k, _)| *k != key).count() >= self.capacity;
                    if free && full {
                        Ok(())
                    } else {
                        Err(Violation::at("ledger: Full while not at capacity", record))
                    }
                }
                Err(_) => Err(Violation::at("ledger: unexpected reserve error", record)),
            },
            Event::RecordBroadcast {
                lease,
                broadcast,
                result,
                ..
            } => {
                let expected = match self.holder(lease, at) {
                    None => Err(LedgerError::LeaseLost),
                    Some(entry) => match &entry.state {
                        State::Reserved => {
                            entry.state = State::Pending(broadcast.clone());
                            Ok(())
                        }
                        State::Pending(recorded) if recorded == broadcast => Ok(()),
                        State::Pending(_) | State::Settled(_) => Err(LedgerError::Conflict),
                    },
                };
                Self::same(record, result, &expected)
            }
            Event::Complete {
                lease,
                outcome,
                result,
                ..
            } => {
                let expected = match self.holder(lease, at) {
                    None => Err(LedgerError::LeaseLost),
                    Some(entry) => match &entry.state {
                        State::Reserved | State::Pending(_) => {
                            entry.state = State::Settled(outcome.clone());
                            Ok(())
                        }
                        State::Settled(recorded) if recorded == outcome => Ok(()),
                        State::Settled(_) => Err(LedgerError::Conflict),
                    },
                };
                Self::same(record, result, &expected)
            }
            Event::Release { lease, result, .. } => {
                let expected = match self.holder(lease, at).map(|entry| entry.state.clone()) {
                    None => Err(LedgerError::LeaseLost),
                    Some(State::Reserved) => {
                        self.entries.remove(lease.key());
                        Ok(())
                    }
                    Some(State::Pending(_) | State::Settled(_)) => Err(LedgerError::Conflict),
                };
                Self::same(record, result, &expected)
            }
            Event::Broadcast { .. } | Event::Observe { .. } | Event::Done(_) | Event::Crashed => {
                Ok(())
            }
        }
    }

    fn same(
        record: &Record,
        actual: &Result<(), LedgerError>,
        expected: &Result<(), LedgerError>,
    ) -> Result<(), Violation> {
        if actual == expected {
            Ok(())
        } else {
            Err(Violation::at(
                "ledger: answer differs from the model",
                record,
            ))
        }
    }
}

/// The response a settlement must produce for a final outcome.
#[must_use]
pub fn outcome_response(network: &Network, outcome: &SettledOutcome) -> SettleResponse {
    match outcome {
        SettledOutcome::Confirmed { broadcast, amount } => SettleResponse {
            success: true,
            error_reason: None,
            error_message: None,
            payer: broadcast.payer.clone(),
            transaction: broadcast.tx.as_str().to_owned(),
            network: network.clone(),
            amount: amount.clone(),
            extensions: None,
            extra: None,
        },
        SettledOutcome::Failed {
            broadcast,
            rejection,
        } => SettleResponse {
            payer: rejection
                .payer()
                .map(str::to_owned)
                .or_else(|| broadcast.payer.clone()),
            ..failure(network, rejection, broadcast.tx.as_str())
        },
    }
}

fn failure(network: &Network, rejection: &Rejection, transaction: &str) -> SettleResponse {
    SettleResponse {
        success: false,
        error_reason: Some(rejection.code().to_owned()),
        error_message: rejection.message().map(str::to_owned),
        payer: rejection.payer().map(str::to_owned),
        transaction: transaction.to_owned(),
        network: network.clone(),
        amount: None,
        extensions: None,
        extra: None,
    }
}

fn pending(network: &Network, broadcast: &Broadcast) -> SettleResponse {
    SettleResponse {
        payer: broadcast.payer.clone(),
        ..failure(
            network,
            &Rejection::new(&ErrorCode::SettlementPending),
            broadcast.tx.as_str(),
        )
    }
}

enum Step {
    Start,
    Broadcasting(Lease),
    Releasing(Lease, Rejection),
    Recording(Lease, Broadcast),
    Observing(Lease, Broadcast),
    Completing(Lease, SettledOutcome),
    Finished(Result<SettleResponse, FaultKind>),
}

/// Checks the events of one settlement task against rules 1–5 and returns
/// the response it must have produced, or `None` when the task crashed
/// before returning.
///
/// # Errors
///
/// The [`Violation`] naming the broken rule.
pub fn check_task(
    records: &[Record],
    network: &Network,
    deadline: UnixTime,
) -> Result<Option<Result<SettleResponse, FaultKind>>, Violation> {
    let mut step = Step::Start;
    for record in records {
        if let Event::Done(actual) = &record.event {
            let expected = match step {
                Step::Finished(expected) => expected,
                Step::Observing(_, broadcast) if record.at >= deadline => {
                    Ok(pending(network, &broadcast))
                }
                Step::Observing(..) => {
                    return Err(Violation::at("rule 4: pending before the deadline", record));
                }
                _ => return Err(Violation::at("returned in the middle of a step", record)),
            };
            return if *actual == expected {
                Ok(Some(expected))
            } else {
                Err(Violation::at("response differs from the model", record))
            };
        }
        if record.event == Event::Crashed {
            return Ok(None);
        }
        step = advance(step, record, network)?;
    }
    Ok(None)
}

fn advance(step: Step, record: &Record, network: &Network) -> Result<Step, Violation> {
    let unexpected = |rule| Err(Violation::at(rule, record));
    match (step, &record.event) {
        (Step::Start, Event::Reserve { result, .. }) => Ok(match result {
            Err(_) => Step::Finished(Err(FaultKind::Ledger)),
            Ok(Reservation::Settled(outcome)) => {
                Step::Finished(Ok(outcome_response(network, outcome)))
            }
            Ok(Reservation::InFlight) => Step::Finished(Ok(failure(
                network,
                &Rejection::new(&ErrorCode::DuplicateSettlement),
                "",
            ))),
            Ok(Reservation::Pending { lease, broadcast }) => {
                Step::Observing(lease.clone(), broadcast.clone())
            }
            Ok(Reservation::Acquired(lease)) => Step::Broadcasting(lease.clone()),
        }),
        (Step::Broadcasting(lease), Event::Broadcast { result, .. }) => Ok(match result {
            Err(kind) => Step::Finished(Err(*kind)),
            Ok(Err(rejection)) => Step::Releasing(lease, rejection.clone()),
            Ok(Ok(broadcast)) => Step::Recording(lease, broadcast.clone()),
        }),
        (Step::Releasing(lease, rejection), Event::Release { lease: used, .. }) => {
            if *used == lease {
                Ok(Step::Finished(Ok(failure(network, &rejection, ""))))
            } else {
                unexpected("rule 5: released a different lease")
            }
        }
        (
            Step::Recording(lease, broadcast),
            Event::RecordBroadcast {
                lease: used,
                broadcast: recorded,
                ..
            },
        ) => {
            if *used == lease && *recorded == broadcast {
                Ok(Step::Observing(lease, broadcast))
            } else {
                unexpected("rule 4: recorded a different lease or broadcast")
            }
        }
        (Step::Observing(lease, broadcast), Event::Observe { tx, result }) => {
            if *tx != broadcast.tx {
                return unexpected("rule 4: observed a different transaction");
            }
            Ok(match result {
                Ok(Observation::Confirmed { amount }) => Step::Completing(
                    lease,
                    SettledOutcome::Confirmed {
                        broadcast,
                        amount: amount.clone(),
                    },
                ),
                Ok(Observation::Failed(rejection)) => Step::Completing(
                    lease,
                    SettledOutcome::Failed {
                        broadcast,
                        rejection: rejection.clone(),
                    },
                ),
                Ok(Observation::NotYet) | Err(_) => Step::Observing(lease, broadcast),
            })
        }
        (
            Step::Completing(lease, outcome),
            Event::Complete {
                lease: used,
                outcome: stored,
                ..
            },
        ) => {
            if *used == lease && *stored == outcome {
                Ok(Step::Finished(Ok(outcome_response(network, &outcome))))
            } else {
                unexpected("rule 1: completed a different lease or outcome")
            }
        }
        (
            Step::Broadcasting(_) | Step::Recording(..) | Step::Observing(..),
            Event::Release { .. },
        ) => unexpected("rule 5: released after a broadcast or without a rejection"),
        (
            Step::Start
            | Step::Releasing(..)
            | Step::Recording(..)
            | Step::Completing(..)
            | Step::Finished(_),
            Event::Broadcast { .. },
        ) => unexpected("rule 1: broadcast without holding a fresh reservation"),
        _ => unexpected("event out of order"),
    }
}

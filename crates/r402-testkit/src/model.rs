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
    Broadcast, ClaimantKey, Completion, Lease, LedgerError, LedgerStats, Observation, Reservation,
    SettledOutcome, SettlementKey,
};
use r402_core::time::UnixTime;
use r402_core::wire::SettleResponse;

use crate::trace::{Event, PrepareTrace, Record};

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    Holder,
    Reconciler,
}

#[derive(Clone, Debug)]
struct Entry {
    id: u64,
    reconcile: Option<u64>,
    expires: UnixTime,
    claimant: Option<ClaimantKey>,
    state: State,
    since: UnixTime,
}

impl Entry {
    fn live(&self, at: UnixTime) -> bool {
        self.expires > at
            || match &self.state {
                State::Reserved => false,
                State::Pending(b) => b.context.is_some(),
                State::Settled(outcome) => outcome.pinned(),
            }
    }
}

/// The sequential specification of a settlement ledger.
#[derive(Clone, Debug, Default)]
pub struct ModelLedger {
    capacity: usize,
    entries: BTreeMap<SettlementKey, Entry>,
    leases: BTreeMap<(SettlementKey, u64), (u64, Role)>,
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
        self.entries.iter().filter(move |(_, entry)| entry.live(at))
    }

    fn lease_role(&self, lease: &Lease) -> Option<(u64, Role)> {
        self.leases
            .get(&(lease.key().clone(), lease.token()))
            .copied()
    }

    fn reserve(
        &mut self,
        record: &Record,
        key: &SettlementKey,
        caller: Option<&ClaimantKey>,
        ttl: std::time::Duration,
        actual: &Reservation,
    ) -> Result<(), Violation> {
        let at = record.at;
        let live = self.live(at).find(|(k, _)| *k == key).map(|(_, entry)| {
            (
                entry.id,
                entry.reconcile,
                entry.claimant.clone(),
                entry.state.clone(),
            )
        });
        if let Some((id, reconcile, stored, state)) = live {
            let consistent =
                self.reserve_existing(record, key, id, reconcile, stored.as_ref(), &state, actual)?;
            return if consistent {
                Ok(())
            } else {
                Err(Violation::at(
                    "ledger: reserve answered differently from the model",
                    record,
                ))
            };
        }
        if !matches!(actual, Reservation::Acquired(_)) {
            return Err(Violation::at(
                "ledger: reserve answered differently from the model",
                record,
            ));
        }
        let Reservation::Acquired(lease) = actual else {
            return Err(Violation::at(
                "ledger: reserve answered differently from the model",
                record,
            ));
        };
        if lease.key() != key || self.lease_role(lease).is_some() {
            return Err(Violation::at("ledger: lease token reused", record));
        }
        let others = self.live(at).filter(|(k, _)| *k != key).count();
        if others >= self.capacity {
            return Err(Violation::at("ledger: acquired beyond capacity", record));
        }
        let id = self.next_id;
        self.next_id += 1;
        self.leases
            .insert((key.clone(), lease.token()), (id, Role::Holder));
        self.insert_reserved(key, lease, at.saturating_add(ttl), caller.cloned(), at);
        Ok(())
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "each value is one ledger dimension"
    )]
    fn reserve_existing(
        &mut self,
        record: &Record,
        key: &SettlementKey,
        id: u64,
        reconcile: Option<u64>,
        stored_claimant: Option<&ClaimantKey>,
        state: &State,
        actual: &Reservation,
    ) -> Result<bool, Violation> {
        match (state, actual) {
            (State::Reserved, Reservation::InFlight) => Ok(true),
            (
                State::Pending(expected),
                Reservation::Pending {
                    lease,
                    broadcast,
                    claimant,
                },
            ) => {
                if expected != broadcast
                    || lease.key() != key
                    || claimant.as_ref() != stored_claimant
                {
                    return Ok(false);
                }
                self.consistent_reconcile(record, key, lease, id, reconcile)
            }
            (State::Settled(expected), Reservation::Settled { outcome, claimant }) => {
                Ok(expected == outcome && claimant.as_ref() == stored_claimant)
            }
            _ => Ok(false),
        }
    }

    fn consistent_reconcile(
        &mut self,
        record: &Record,
        key: &SettlementKey,
        lease: &Lease,
        id: u64,
        reconcile: Option<u64>,
    ) -> Result<bool, Violation> {
        reconcile.map_or_else(
            || self.register_reconciler(record, key, lease, id),
            |token| Ok(token == lease.token()),
        )
    }

    fn register_reconciler(
        &mut self,
        record: &Record,
        key: &SettlementKey,
        lease: &Lease,
        id: u64,
    ) -> Result<bool, Violation> {
        if self.lease_role(lease).is_some() {
            return Err(Violation::at("ledger: lease token reused", record));
        }
        self.leases
            .insert((key.clone(), lease.token()), (id, Role::Reconciler));
        if let Some(entry) = self.entries.get_mut(key)
            && entry.id == id
        {
            entry.reconcile = Some(lease.token());
        }
        Ok(true)
    }

    fn insert_reserved(
        &mut self,
        key: &SettlementKey,
        lease: &Lease,
        expires: UnixTime,
        claimant: Option<ClaimantKey>,
        since: UnixTime,
    ) {
        if let Some((id, Role::Holder)) = self.lease_role(lease) {
            self.entries.insert(
                key.clone(),
                Entry {
                    id,
                    reconcile: None,
                    expires,
                    claimant,
                    state: State::Reserved,
                    since,
                },
            );
        }
    }

    fn lookup(&mut self, lease: &Lease, at: UnixTime) -> Option<(&mut Entry, Role)> {
        let (id, role) = self.lease_role(lease)?;
        let entry = self
            .entries
            .get_mut(lease.key())
            .filter(|entry| entry.id == id && entry.live(at))?;
        Some((entry, role))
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
            | Event::Release { injected: true, .. }
            | Event::Prepare { .. }
            | Event::Submit { .. }
            | Event::Observe { .. }
            | Event::Done(_)
            | Event::Crashed => Ok(()),
            Event::Reserve {
                key,
                claimant,
                ttl,
                result,
                ..
            } => match result {
                Ok(actual) => self.reserve(record, key, claimant.as_ref(), *ttl, actual),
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
                let expected = match self.lookup(lease, at) {
                    None => Err(LedgerError::LeaseLost),
                    Some((_, Role::Reconciler)) => Err(LedgerError::Conflict),
                    Some((entry, Role::Holder)) => match &entry.state {
                        State::Reserved => {
                            entry.state = State::Pending(broadcast.clone());
                            entry.since = at;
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
                let expected = match self.lookup(lease, at) {
                    None => Err(LedgerError::LeaseLost),
                    Some((entry, _)) => match &entry.state {
                        State::Pending(b) if b.context.is_some() && b != outcome.broadcast() => {
                            Err(LedgerError::Conflict)
                        }
                        State::Reserved | State::Pending(_) => {
                            entry.state = State::Settled(outcome.clone());
                            entry.since = at;
                            Ok(Completion::Stored)
                        }
                        State::Settled(recorded) if recorded == outcome => {
                            Ok(Completion::AlreadyStored)
                        }
                        State::Settled(_) => Err(LedgerError::Conflict),
                    },
                };
                Self::same(record, result, &expected)
            }
            Event::Release { lease, result, .. } => {
                let expected = match self.lookup(lease, at).map(|(entry, role)| {
                    let state = entry.state.clone();
                    (state, role)
                }) {
                    None => Err(LedgerError::LeaseLost),
                    Some((_, Role::Reconciler) | (State::Settled(_), Role::Holder)) => {
                        Err(LedgerError::Conflict)
                    }
                    Some((State::Reserved | State::Pending(_), Role::Holder)) => {
                        self.entries.remove(lease.key());
                        Ok(())
                    }
                };
                Self::same(record, result, &expected)
            }
        }
    }

    /// Applies the effect a ledger call may have had when its answer is
    /// unknown: the caller's process died before the call returned. A
    /// reservation it may have acquired is held under a lease nobody knows
    /// (the dead process never uses it); a reconcile lease it may have been
    /// handed is registered by the next caller that observes it. Injected
    /// and non-ledger events have no effect.
    pub fn apply_unanswered(&mut self, record: &Record) {
        let at = record.at;
        match &record.event {
            Event::Reserve {
                key,
                claimant,
                ttl,
                injected: false,
                ..
            } => {
                let free = self.live(at).all(|(k, _)| k != key);
                let full = self.live(at).filter(|(k, _)| *k != key).count() >= self.capacity;
                if free && !full {
                    let id = self.next_id;
                    self.next_id += 1;
                    self.entries.insert(
                        key.clone(),
                        Entry {
                            id,
                            reconcile: None,
                            expires: at.saturating_add(*ttl),
                            claimant: claimant.clone(),
                            state: State::Reserved,
                            since: at,
                        },
                    );
                }
            }
            Event::RecordBroadcast {
                lease,
                broadcast,
                injected: false,
                ..
            } => {
                if let Some((entry, Role::Holder)) = self.lookup(lease, at)
                    && matches!(entry.state, State::Reserved)
                {
                    entry.state = State::Pending(broadcast.clone());
                    entry.since = at;
                }
            }
            Event::Complete {
                lease,
                outcome,
                injected: false,
                ..
            } => {
                if let Some((entry, _)) = self.lookup(lease, at)
                    && matches!(entry.state, State::Reserved | State::Pending(_))
                {
                    entry.state = State::Settled(outcome.clone());
                    entry.since = at;
                }
            }
            Event::Release {
                lease,
                injected: false,
                ..
            } => {
                if let Some((entry, Role::Holder)) = self.lookup(lease, at)
                    && matches!(entry.state, State::Reserved | State::Pending(_))
                {
                    self.entries.remove(lease.key());
                }
            }
            _ => {}
        }
    }

    /// Counts the live records by state at `at` and the age of the
    /// oldest pending record, exactly as a ledger's `stats` must.
    #[must_use]
    pub fn stats(&self, at: UnixTime) -> LedgerStats {
        let mut stats = LedgerStats::default();
        let mut oldest: Option<UnixTime> = None;
        for (_, entry) in self.live(at) {
            match &entry.state {
                State::Reserved => stats.reserved += 1,
                State::Pending(_) => {
                    stats.pending += 1;
                    oldest = Some(oldest.map_or(entry.since, |oldest| oldest.min(entry.since)));
                }
                State::Settled(_) => stats.settled += 1,
            }
        }
        stats.oldest_pending = oldest.map(|since| at.saturating_since(since));
        stats
    }

    fn same<T: PartialEq>(
        record: &Record,
        actual: &Result<T, LedgerError>,
        expected: &Result<T, LedgerError>,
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
            ..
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

fn rejection_with_tx(network: &Network, code: ErrorCode, broadcast: &Broadcast) -> SettleResponse {
    let mut rejection = Rejection::new(&code);
    if let Some(payer) = &broadcast.payer {
        rejection = rejection.with_payer(payer.clone());
    }
    failure(network, &rejection, broadcast.tx.as_str())
}

fn pending(network: &Network, broadcast: &Broadcast) -> SettleResponse {
    rejection_with_tx(network, ErrorCode::SettlementPending, broadcast)
}

/// The response a non-winning caller must receive for a confirmed settlement.
#[must_use]
pub fn duplicate_response(network: &Network, broadcast: &Broadcast) -> SettleResponse {
    rejection_with_tx(network, ErrorCode::DuplicateSettlement, broadcast)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Claim {
    Own,
    Foreign,
    Open,
}

fn claim_of(stored: Option<&ClaimantKey>, caller: Option<&ClaimantKey>) -> Claim {
    match stored {
        Some(key) if Some(key) == caller => Claim::Own,
        Some(_) => Claim::Foreign,
        None => Claim::Open,
    }
}

const fn acquired_claim(caller: Option<&ClaimantKey>) -> Claim {
    if caller.is_some() {
        Claim::Own
    } else {
        Claim::Open
    }
}

enum Step {
    Start,
    Preparing(Lease, Claim),
    Recording(Lease, Broadcast, Claim),
    Submitting(Lease, Broadcast, Claim),
    Releasing(Lease, Result<SettleResponse, FaultKind>),
    Observing(Lease, Broadcast, Claim),
    Completing(Lease, SettledOutcome, Claim),
    Finished(Result<SettleResponse, FaultKind>),
}

/// Checks the events of one settlement task against rules 1–5 and the
/// write-ahead ordering, and returns the response it must have produced,
/// or `None` when the task crashed before returning.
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
                Step::Observing(_, broadcast, claim) if record.at >= deadline => {
                    Ok(unknown_response(network, &broadcast, claim))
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

const fn ledger_fault_kind(error: &LedgerError) -> FaultKind {
    match error {
        LedgerError::Full => FaultKind::LedgerFull,
        LedgerError::Unavailable(_) | LedgerError::LeaseLost | LedgerError::Conflict => {
            FaultKind::Ledger
        }
    }
}

fn settled_answer(network: &Network, outcome: &SettledOutcome, claim: Claim) -> SettleResponse {
    match outcome {
        SettledOutcome::Failed { .. } => outcome_response(network, outcome),
        SettledOutcome::Confirmed { .. } if claim == Claim::Own => {
            outcome_response(network, outcome)
        }
        SettledOutcome::Confirmed { broadcast, .. } => duplicate_response(network, broadcast),
    }
}

fn completed_answer(
    network: &Network,
    outcome: &SettledOutcome,
    result: &Result<Completion, LedgerError>,
    claim: Claim,
) -> SettleResponse {
    if matches!(result, Err(LedgerError::Conflict | LedgerError::LeaseLost)) {
        return unknown_response(network, outcome.broadcast(), claim);
    }
    let SettledOutcome::Confirmed { broadcast, .. } = outcome else {
        return outcome_response(network, outcome);
    };
    match (claim, result) {
        (Claim::Own, _) | (Claim::Open, Ok(Completion::Stored)) => {
            outcome_response(network, outcome)
        }
        (Claim::Foreign, _) | (Claim::Open, Ok(Completion::AlreadyStored)) => {
            duplicate_response(network, broadcast)
        }
        (Claim::Open, Err(_)) => pending(network, broadcast),
    }
}

fn unknown_response(network: &Network, broadcast: &Broadcast, claim: Claim) -> SettleResponse {
    if claim == Claim::Foreign {
        duplicate_response(network, broadcast)
    } else {
        pending(network, broadcast)
    }
}

fn reserved(
    result: &Result<Reservation, LedgerError>,
    caller: Option<&ClaimantKey>,
    network: &Network,
) -> Step {
    match result {
        Err(LedgerError::Full) => Step::Finished(Err(FaultKind::LedgerFull)),
        Err(_) => Step::Finished(Err(FaultKind::Ledger)),
        Ok(Reservation::Settled {
            outcome,
            claimant: stored,
        }) => Step::Finished(Ok(settled_answer(
            network,
            outcome,
            claim_of(stored.as_ref(), caller),
        ))),
        Ok(Reservation::InFlight) => Step::Finished(Ok(failure(
            network,
            &Rejection::new(&ErrorCode::DuplicateSettlement),
            "",
        ))),
        Ok(Reservation::Pending {
            lease,
            broadcast,
            claimant: stored,
        }) => Step::Observing(
            lease.clone(),
            broadcast.clone(),
            claim_of(stored.as_ref(), caller),
        ),
        Ok(Reservation::Acquired(lease)) => Step::Preparing(lease.clone(), acquired_claim(caller)),
    }
}

fn advance(step: Step, record: &Record, network: &Network) -> Result<Step, Violation> {
    let unexpected = |rule| Err(Violation::at(rule, record));
    match (step, &record.event) {
        (
            Step::Start,
            Event::Reserve {
                result, claimant, ..
            },
        ) => Ok(reserved(result, claimant.as_ref(), network)),
        (Step::Preparing(lease, claim), Event::Prepare { result, .. }) => Ok(match result {
            Err(kind) => Step::Releasing(lease, Err(*kind)),
            Ok(Err(rejection)) => Step::Releasing(lease, Ok(failure(network, rejection, ""))),
            Ok(Ok(PrepareTrace::NoCharge { payer })) => Step::Releasing(
                lease,
                Ok(SettleResponse::no_charge(network.clone(), payer.clone())),
            ),
            Ok(Ok(PrepareTrace::Transaction(broadcast))) => {
                Step::Recording(lease, broadcast.clone(), claim)
            }
        }),
        (
            Step::Recording(lease, broadcast, claim),
            Event::RecordBroadcast {
                lease: used,
                broadcast: recorded,
                result,
                ..
            },
        ) => {
            if *used != lease || *recorded != broadcast {
                return unexpected("rule 4: recorded a different lease or broadcast");
            }
            Ok(match result {
                Ok(()) => Step::Submitting(lease, broadcast, claim),
                Err(error) => Step::Releasing(lease, Err(ledger_fault_kind(error))),
            })
        }
        (Step::Submitting(lease, broadcast, claim), Event::Submit { tx, result, .. }) => {
            if *tx != broadcast.tx {
                return unexpected("write-ahead: submitted a different transaction than recorded");
            }
            Ok(match result {
                Ok(Err(rejection)) => Step::Releasing(lease, Ok(failure(network, rejection, ""))),
                Ok(Ok(())) | Err(_) => Step::Observing(lease, broadcast, claim),
            })
        }
        (Step::Releasing(lease, answer), Event::Release { lease: used, .. }) => {
            if *used == lease {
                Ok(Step::Finished(answer))
            } else {
                unexpected("rule 5: released a different lease")
            }
        }
        (Step::Observing(lease, broadcast, claim), Event::Observe { tx, result }) => {
            if *tx != broadcast.tx {
                return unexpected("rule 4: observed a different transaction");
            }
            let outcome = match result {
                Ok(Observation::Confirmed { amount }) => SettledOutcome::Confirmed {
                    broadcast,
                    amount: amount.clone(),
                },
                Ok(Observation::Failed(rejection) | Observation::FinalizedFailure(rejection)) => {
                    SettledOutcome::Failed {
                        finalized: matches!(result, Ok(Observation::FinalizedFailure(_))),
                        broadcast,
                        rejection: rejection.clone(),
                    }
                }
                Ok(Observation::NotYet) | Err(_) => {
                    return Ok(Step::Observing(lease, broadcast, claim));
                }
            };
            Ok(Step::Completing(lease, outcome, claim))
        }
        (
            Step::Completing(lease, outcome, claim),
            Event::Complete {
                lease: used,
                outcome: stored,
                result,
                ..
            },
        ) => {
            if *used == lease && *stored == outcome {
                Ok(Step::Finished(Ok(completed_answer(
                    network, &outcome, result, claim,
                ))))
            } else {
                unexpected("rule 1: completed a different lease or outcome")
            }
        }
        (
            Step::Submitting(..) | Step::Observing(..) | Step::Completing(..),
            Event::Release { .. },
        ) => unexpected("rule 5: released a transaction that may have been sent"),
        (
            Step::Start
            | Step::Preparing(..)
            | Step::Releasing(..)
            | Step::Recording(..)
            | Step::Observing(..)
            | Step::Completing(..)
            | Step::Finished(_),
            Event::Submit { .. },
        ) => unexpected("write-ahead: submitted without a recorded transaction"),
        (
            Step::Start
            | Step::Releasing(..)
            | Step::Recording(..)
            | Step::Submitting(..)
            | Step::Observing(..)
            | Step::Completing(..)
            | Step::Finished(_),
            Event::Prepare { .. },
        ) => unexpected("rule 1: prepared without holding a fresh reservation"),
        _ => unexpected("event out of order"),
    }
}

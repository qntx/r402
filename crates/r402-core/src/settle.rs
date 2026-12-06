//! The settlement state machine (architecture §4.6).
//!
//! [`settle`] drives one settlement through the ledger and the mechanism's
//! chain steps, in the order reserve, [`prepare`](Settlement::prepare),
//! [`record_broadcast`](SettlementLedger::record_broadcast),
//! [`submit`](Settlement::submit), observe. The transaction reference is
//! written to the ledger before anything is sent (write-ahead): when the
//! record fails, nothing is sent, the reservation is released if possible
//! and the ledger's [`Fault`] is returned.
//!
//! 1. It reserves the payment's key. A settled key replays the stored
//!    outcome, a pending key is reconciled by observing its transaction, a
//!    key in flight answers `duplicate_settlement`, and a ledger failure is
//!    a [`Fault`]: settlement never proceeds without the ledger.
//! 2. The reservation lives until the payment's validity window ends (or
//!    the deadline, whichever is later), never for a fixed time.
//! 3. The deadline is enforced here, on the observation phase. A
//!    settlement must run to completion once it holds a reservation;
//!    [`spawn_settle`] runs it as a detached task so that dropping the
//!    caller's future (client disconnect, HTTP timeout) cannot cancel it
//!    between the record and the send, or before the outcome is stored.
//! 4. After the send it observes with bounded exponential backoff until
//!    the deadline, then answers `settlement_pending` with the transaction
//!    and leaves the pending record for a later call to reconcile.
//! 5. A reservation is released only when nothing can land: after a
//!    rejected or failed `prepare` and after a failed record (nothing was
//!    sent), and after a rejected `submit` (the transaction was certainly
//!    not accepted), so the same payment may be settled again. A failed
//!    `submit` is an unknown outcome: the record stays pending and the
//!    transaction is observed exactly as after a successful send.
//!
//! Failures of the best-effort outcome and release writes are emitted as
//! `tracing` error events; they never change the answer to the caller.
//!
//! A process that dies at any point after the record leaves a pending
//! record: a later call for the same payment observes the recorded
//! transaction and either stores its outcome or answers
//! `settlement_pending`, until the validity window ends; then the key is
//! free again and the chain itself refuses the expired payment. A
//! transaction that was prepared and recorded but never sent therefore
//! answers `settlement_pending` until its payment expires. That is the
//! price of never sending a payment twice and never losing one that was
//! paid.

use std::future::{Future, poll_fn};
use std::pin::{Pin, pin};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use crate::BoxFuture;
use crate::error::{ErrorCode, Fault, FaultKind, Rejection};
use crate::mechanism::FacilitatorMechanism;
use crate::network::Network;
use crate::settlement::{
    Broadcast, Lease, Observation, Reservation, SettleContext, SettledOutcome, Settlement,
    SettlementLedger, TxRef,
};
use crate::time::{Clock, Sleeper, UnixTime};
use crate::wire::{PaymentRequest, SettleResponse};

/// Delays between observations: `initial`, doubling up to `max`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Backoff {
    /// The first delay.
    pub initial: Duration,
    /// The largest delay.
    pub max: Duration,
}

impl Backoff {
    fn next(self, delay: Duration) -> Duration {
        delay.saturating_mul(2).min(self.max)
    }
}

/// Settles `request` through `settlement` and `ledger` (rules 1–5 of the
/// module documentation).
///
/// The future must be driven to completion once it holds a reservation;
/// use [`spawn_settle`] wherever the caller can be cancelled.
///
/// # Errors
///
/// A [`Fault`] when the ledger cannot reserve the key or record the
/// transaction, or when the mechanism's `prepare` failed. Nothing was
/// sent in any of these cases.
pub async fn settle(
    request: &PaymentRequest,
    settlement: &dyn Settlement,
    ledger: &dyn SettlementLedger,
    clock: &dyn Clock,
    sleeper: &dyn Sleeper,
    deadline: UnixTime,
    backoff: Backoff,
) -> Result<SettleResponse, Fault> {
    let network = &request.payment_requirements.network;
    let identity = settlement
        .key(request)
        .and_then(|key| Ok((key, settlement.valid_until(request)?)));
    let (key, valid_until) = match identity {
        Ok(identity) => identity,
        Err(rejection) => return Ok(SettleResponse::failure(network.clone(), &rejection, None)),
    };
    let ttl = valid_until.max(deadline).saturating_since(clock.now());
    let (lease, broadcast) = match ledger.reserve(&key, ttl).await? {
        Reservation::Settled(outcome) => return Ok(outcome_response(network, &outcome)),
        Reservation::InFlight => {
            let duplicate = Rejection::new(&ErrorCode::DuplicateSettlement);
            return Ok(SettleResponse::failure(network.clone(), &duplicate, None));
        }
        Reservation::Pending { lease, broadcast } => (lease, broadcast),
        Reservation::Acquired(lease) => {
            let ctx = SettleContext {
                now: clock.now(),
                deadline,
            };
            let prepared = match settlement.prepare(request, &ctx).await {
                Ok(Ok(prepared)) => prepared,
                Ok(Err(rejection)) => {
                    release(ledger, &lease, None).await;
                    return Ok(SettleResponse::failure(network.clone(), &rejection, None));
                }
                Err(fault) => {
                    release(ledger, &lease, None).await;
                    return Err(fault);
                }
            };
            if let Err(error) = ledger.record_broadcast(&lease, prepared.broadcast()).await {
                release(ledger, &lease, Some(&prepared.broadcast().tx)).await;
                return Err(error.into());
            }
            let submit_ctx = SettleContext {
                now: clock.now(),
                deadline,
            };
            if let Ok(Err(rejection)) = settlement.submit(&prepared, &submit_ctx).await {
                release(ledger, &lease, Some(&prepared.broadcast().tx)).await;
                return Ok(SettleResponse::failure(network.clone(), &rejection, None));
            }
            (lease, prepared.broadcast().clone())
        }
    };
    let Some(observation) =
        observe_until(settlement, &broadcast.tx, clock, sleeper, deadline, backoff).await
    else {
        return Ok(pending_response(network, &broadcast));
    };
    let outcome = match observation {
        Final::Confirmed(amount) => SettledOutcome::Confirmed { broadcast, amount },
        Final::Failed(rejection) => SettledOutcome::Failed {
            broadcast,
            rejection,
        },
    };
    // The chain outcome is the answer even if storing it fails; a later
    // call then reconciles from the pending record or gets
    // `duplicate_settlement` until the TTL ends.
    if let Err(error) = ledger.complete(&lease, &outcome).await {
        tracing::error!(
            key = lease.key().as_str(),
            transaction = transaction_of(&outcome).as_str(),
            error = %error,
            "ledger failed to store a settlement outcome"
        );
    }
    Ok(outcome_response(network, &outcome))
}

const fn transaction_of(outcome: &SettledOutcome) -> &TxRef {
    match outcome {
        SettledOutcome::Confirmed { broadcast, .. } | SettledOutcome::Failed { broadcast, .. } => {
            &broadcast.tx
        }
    }
}

/// Frees a reservation for which nothing can land. A failed release
/// leaves the key reserved or pending until its TTL, which is fail-closed.
async fn release(ledger: &dyn SettlementLedger, lease: &Lease, transaction: Option<&TxRef>) {
    if let Err(error) = ledger.release(lease).await {
        tracing::error!(
            key = lease.key().as_str(),
            transaction = transaction.map(TxRef::as_str),
            error = %error,
            "ledger failed to release a reservation"
        );
    }
}

enum Final {
    Confirmed(Option<crate::amount::Amount>),
    Failed(Rejection),
}

async fn observe_until(
    settlement: &dyn Settlement,
    tx: &TxRef,
    clock: &dyn Clock,
    sleeper: &dyn Sleeper,
    deadline: UnixTime,
    backoff: Backoff,
) -> Option<Final> {
    let mut delay = backoff.initial;
    loop {
        let now = clock.now();
        let remaining = deadline.saturating_since(now);
        if remaining.is_zero() {
            return None;
        }
        let ctx = SettleContext { now, deadline };
        match first(settlement.observe(tx, &ctx), sleeper.sleep(remaining)).await {
            Either::Right(()) => return None,
            Either::Left(Ok(Observation::Confirmed { amount })) => {
                return Some(Final::Confirmed(amount));
            }
            Either::Left(Ok(Observation::Failed(rejection))) => {
                return Some(Final::Failed(rejection));
            }
            Either::Left(Ok(Observation::NotYet) | Err(_)) => {}
        }
        let left = deadline.saturating_since(clock.now());
        if left.is_zero() {
            return None;
        }
        sleeper.sleep(delay.min(left)).await;
        delay = backoff.next(delay);
    }
}

enum Either<L, R> {
    Left(L),
    Right(R),
}

async fn first<L: Future, R: Future>(left: L, right: R) -> Either<L::Output, R::Output> {
    let mut left = pin!(left);
    let mut right = pin!(right);
    poll_fn(|cx| {
        if let Poll::Ready(value) = left.as_mut().poll(cx) {
            return Poll::Ready(Either::Left(value));
        }
        right.as_mut().poll(cx).map(Either::Right)
    })
    .await
}

fn outcome_response(network: &Network, outcome: &SettledOutcome) -> SettleResponse {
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
        } => {
            let mut response =
                SettleResponse::failure(network.clone(), rejection, Some(broadcast.tx.as_str()));
            response.payer = response.payer.or_else(|| broadcast.payer.clone());
            response
        }
    }
}

fn pending_response(network: &Network, broadcast: &Broadcast) -> SettleResponse {
    let mut pending = Rejection::new(&ErrorCode::SettlementPending);
    if let Some(payer) = &broadcast.payer {
        pending = pending.with_payer(payer.clone());
    }
    SettleResponse::failure(network.clone(), &pending, Some(broadcast.tx.as_str()))
}

/// Runs detached tasks; the engine's runtime (`tokio::spawn` in
/// production, the manual executor of `r402-testkit` in tests).
pub trait Spawn: Send + Sync {
    /// Runs `task` to completion independently of the caller.
    fn spawn(&self, task: BoxFuture<'static, ()>);
}

/// Everything a detached settlement owns.
#[derive(Clone)]
pub struct SettleJob {
    /// The request to settle.
    pub request: PaymentRequest,
    /// The mechanism whose [`FacilitatorMechanism::settlement`] steps run.
    pub mechanism: Arc<dyn FacilitatorMechanism>,
    /// The idempotency ledger.
    pub ledger: Arc<dyn SettlementLedger>,
    /// The clock.
    pub clock: Arc<dyn Clock>,
    /// The timer.
    pub sleeper: Arc<dyn Sleeper>,
    /// The settle deadline.
    pub deadline: UnixTime,
    /// Delays between observations.
    pub backoff: Backoff,
}

impl std::fmt::Debug for SettleJob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SettleJob")
            .field("network", &self.request.payment_requirements.network)
            .field("deadline", &self.deadline)
            .finish_non_exhaustive()
    }
}

/// Starts `job` as a detached task and returns a handle to its result.
///
/// Dropping the handle does not cancel the settlement.
#[must_use]
pub fn spawn_settle(spawner: &dyn Spawn, job: SettleJob) -> SettleHandle {
    let slot = Arc::new(Mutex::new(Slot::default()));
    let sender = Sender(Arc::clone(&slot));
    spawner.spawn(Box::pin(async move {
        let result = settle(
            &job.request,
            job.mechanism.settlement(),
            job.ledger.as_ref(),
            job.clock.as_ref(),
            job.sleeper.as_ref(),
            job.deadline,
            job.backoff,
        )
        .await;
        sender.send(result);
    }));
    SettleHandle { slot }
}

#[derive(Default)]
struct Slot {
    result: Option<Result<SettleResponse, Fault>>,
    closed: bool,
    waker: Option<Waker>,
}

struct Sender(Arc<Mutex<Slot>>);

impl Sender {
    fn send(self, result: Result<SettleResponse, Fault>) {
        if let Ok(mut slot) = self.0.lock() {
            slot.result = Some(result);
        }
    }
}

impl Drop for Sender {
    fn drop(&mut self) {
        let waker = self.0.lock().ok().and_then(|mut slot| {
            slot.closed = true;
            slot.waker.take()
        });
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

/// The result of a detached settlement. Resolves to a
/// [`FaultKind::Task`] fault if the task was dropped before finishing.
#[derive(Debug)]
pub struct SettleHandle {
    slot: Arc<Mutex<Slot>>,
}

impl std::fmt::Debug for Slot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Slot")
            .field("ready", &self.result.is_some())
            .field("closed", &self.closed)
            .field("waiting", &self.waker.is_some())
            .finish()
    }
}

impl Future for SettleHandle {
    type Output = Result<SettleResponse, Fault>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let Ok(mut slot) = self.slot.lock() else {
            return Poll::Ready(Err(Fault::bare(FaultKind::Task)));
        };
        if let Some(result) = slot.result.take() {
            return Poll::Ready(result);
        }
        if slot.closed {
            return Poll::Ready(Err(Fault::bare(FaultKind::Task)));
        }
        slot.waker = Some(cx.waker().clone());
        Poll::Pending
    }
}

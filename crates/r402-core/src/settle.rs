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
//! 1. It reserves the payment's key with the caller's optional claimant.
//!    The first reservation stores that claimant. A settled confirmed
//!    outcome is success only for its claimant; every other caller gets
//!    `duplicate_settlement` with the transaction. A keyless outcome is
//!    success only for the call that verifiably stores it; its later calls
//!    get `duplicate_settlement`. A failed outcome is replayed to every
//!    caller. A pending key is reconciled by observing its transaction,
//!    with foreign callers receiving `duplicate_settlement` even when
//!    their reconciliation stores the outcome. A key in flight answers
//!    `duplicate_settlement`, and a ledger failure is a [`Fault`]:
//!    settlement never proceeds without the ledger.
//! 2. The reservation lives until the payment's validity window ends (or
//!    the deadline, whichever is later), never for a fixed time.
//! 3. The deadline is enforced here, on the observation phase. A
//!    settlement must run to completion once it holds a reservation;
//!    [`spawn_settle`] runs it as a detached task so that dropping the
//!    caller's future (client disconnect, HTTP timeout) cannot cancel it
//!    between the record and the send, or before the outcome is stored.
//! 4. After the send it observes with bounded exponential backoff until
//!    the deadline, then answers `settlement_pending` with the transaction
//!    (or `duplicate_settlement` for a foreign claimant) and leaves the
//!    pending record for a later call to reconcile.
//! 5. A reservation is released only when nothing can land: after a
//!    rejected or failed `prepare` and after a failed record (nothing was
//!    sent), and after a rejected `submit` (the transaction was certainly
//!    not accepted), so the same payment may be settled again. A failed
//!    `submit` is an unknown outcome: the record stays pending and the
//!    transaction is observed exactly as after a successful send.
//! 6. A validated [`Prepare::NoCharge`] also releases its reservation and
//!    stores nothing: it answers success with an empty transaction and
//!    zero amount. The reservation still comes first, so an in-flight key
//!    answers `duplicate_settlement` and a stored confirmed outcome keeps
//!    its claimant rule.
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
    Broadcast, ClaimantKey, Completion, Lease, Observation, Prepare, Reservation, SettleContext,
    SettledOutcome, Settlement, SettlementLedger, TxRef,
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
#[allow(
    clippy::too_many_arguments,
    reason = "each argument is an independent seam of the state machine"
)]
pub async fn settle(
    request: &PaymentRequest,
    claimant: Option<&ClaimantKey>,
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
    let (lease, broadcast, claim) = match ledger.reserve(&key, claimant, ttl).await? {
        Reservation::Settled {
            outcome,
            claimant: stored,
        } => {
            if let SettledOutcome::Confirmed { broadcast, .. } = &outcome
                && !settlement.matches_request(request, broadcast)?
            {
                return Ok(duplicate_response(network, broadcast));
            }
            return Ok(settled_response(
                network,
                &outcome,
                claim_of(stored.as_ref(), claimant),
            ));
        }
        Reservation::InFlight => {
            let duplicate = Rejection::new(&ErrorCode::DuplicateSettlement);
            return Ok(SettleResponse::failure(network.clone(), &duplicate, None));
        }
        Reservation::Pending {
            lease,
            broadcast,
            claimant: stored,
        } => {
            if !settlement.matches_request(request, &broadcast)? {
                return Ok(duplicate_response(network, &broadcast));
            }
            (lease, broadcast, claim_of(stored.as_ref(), claimant))
        }
        Reservation::Acquired(lease) => {
            let claim = acquired_claim(claimant);
            match acquire_broadcast(request, settlement, ledger, &lease, clock, deadline).await? {
                Acquire::Broadcast(broadcast) => (lease, broadcast, claim),
                Acquire::Answer(answer) => return Ok(answer),
            }
        }
    };
    let Some(observation) = observe_until(
        settlement, &broadcast, request, clock, sleeper, deadline, backoff,
    )
    .await
    else {
        return Ok(unknown_response(network, &broadcast, claim));
    };
    let outcome = match observation {
        Final::Confirmed(amount) => SettledOutcome::Confirmed { broadcast, amount },
        Final::Failed(rejection, finalized) => SettledOutcome::Failed {
            finalized,
            broadcast,
            rejection,
        },
    };
    let completion = ledger.complete(&lease, &outcome).await;
    if matches!(
        completion,
        Err(crate::settlement::LedgerError::Conflict | crate::settlement::LedgerError::LeaseLost)
    ) {
        return Ok(unknown_response(network, outcome.broadcast(), claim));
    }
    let completion = completion.map_err(|error| {
        tracing::error!(
            key = lease.key().as_str(),
            transaction = transaction_of(&outcome).as_str(),
            error = %error,
            "ledger failed to store a settlement outcome"
        );
    });
    Ok(completed_response(network, &outcome, completion, claim))
}

enum Acquire {
    Broadcast(Broadcast),
    Answer(SettleResponse),
}

async fn acquire_broadcast(
    request: &PaymentRequest,
    settlement: &dyn Settlement,
    ledger: &dyn SettlementLedger,
    lease: &Lease,
    clock: &dyn Clock,
    deadline: UnixTime,
) -> Result<Acquire, Fault> {
    let network = &request.payment_requirements.network;
    let ctx = SettleContext {
        now: clock.now(),
        deadline,
    };
    let prepared = match settlement.prepare(request, &ctx).await {
        Ok(Ok(Prepare::Transaction(prepared))) => prepared,
        Ok(Ok(Prepare::NoCharge { payer })) => {
            release(ledger, lease, None).await;
            return Ok(Acquire::Answer(SettleResponse::no_charge(
                network.clone(),
                payer,
            )));
        }
        Ok(Err(rejection)) => {
            release(ledger, lease, None).await;
            return Ok(Acquire::Answer(SettleResponse::failure(
                network.clone(),
                &rejection,
                None,
            )));
        }
        Err(fault) => {
            release(ledger, lease, None).await;
            return Err(fault);
        }
    };
    if let Err(error) = ledger.record_broadcast(lease, prepared.broadcast()).await {
        release(ledger, lease, Some(&prepared.broadcast().tx)).await;
        return Err(error.into());
    }
    let submit_ctx = SettleContext {
        now: clock.now(),
        deadline,
    };
    if let Ok(Err(rejection)) = settlement.submit(&prepared, &submit_ctx).await {
        release(ledger, lease, Some(&prepared.broadcast().tx)).await;
        return Ok(Acquire::Answer(SettleResponse::failure(
            network.clone(),
            &rejection,
            None,
        )));
    }
    Ok(Acquire::Broadcast(prepared.broadcast().clone()))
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
    Failed(Rejection, bool),
}

async fn observe_until(
    settlement: &dyn Settlement,
    broadcast: &Broadcast,
    request: &PaymentRequest,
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
        match first(
            settlement.observe(broadcast, request, &ctx),
            sleeper.sleep(remaining),
        )
        .await
        {
            Either::Right(()) => return None,
            Either::Left(Ok(Observation::Confirmed { amount })) => {
                return Some(Final::Confirmed(amount));
            }
            Either::Left(Ok(Observation::Failed(rejection))) => {
                return Some(Final::Failed(rejection, false));
            }
            Either::Left(Ok(Observation::FinalizedFailure(rejection))) => {
                return Some(Final::Failed(rejection, true));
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

fn settled_response(network: &Network, outcome: &SettledOutcome, claim: Claim) -> SettleResponse {
    match outcome {
        SettledOutcome::Failed { .. } => outcome_response(network, outcome),
        SettledOutcome::Confirmed { .. } if claim == Claim::Own => {
            outcome_response(network, outcome)
        }
        SettledOutcome::Confirmed { broadcast, .. } => duplicate_response(network, broadcast),
    }
}

fn completed_response(
    network: &Network,
    outcome: &SettledOutcome,
    completion: Result<Completion, ()>,
    claim: Claim,
) -> SettleResponse {
    let SettledOutcome::Confirmed { broadcast, .. } = outcome else {
        return outcome_response(network, outcome);
    };
    match (claim, completion) {
        (Claim::Own, _) | (Claim::Open, Ok(Completion::Stored)) => {
            outcome_response(network, outcome)
        }
        (Claim::Foreign, _) | (Claim::Open, Ok(Completion::AlreadyStored)) => {
            duplicate_response(network, broadcast)
        }
        (Claim::Open, Err(())) => pending_response(network, broadcast),
    }
}

fn unknown_response(network: &Network, broadcast: &Broadcast, claim: Claim) -> SettleResponse {
    if claim == Claim::Foreign {
        duplicate_response(network, broadcast)
    } else {
        pending_response(network, broadcast)
    }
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
            ..
        } => {
            let mut response =
                SettleResponse::failure(network.clone(), rejection, Some(broadcast.tx.as_str()));
            response.payer = response.payer.or_else(|| broadcast.payer.clone());
            response
        }
    }
}

fn rejection_with_tx(network: &Network, code: ErrorCode, broadcast: &Broadcast) -> SettleResponse {
    let mut rejection = Rejection::new(&code);
    if let Some(payer) = &broadcast.payer {
        rejection = rejection.with_payer(payer.clone());
    }
    SettleResponse::failure(network.clone(), &rejection, Some(broadcast.tx.as_str()))
}

fn pending_response(network: &Network, broadcast: &Broadcast) -> SettleResponse {
    rejection_with_tx(network, ErrorCode::SettlementPending, broadcast)
}

fn duplicate_response(network: &Network, broadcast: &Broadcast) -> SettleResponse {
    rejection_with_tx(network, ErrorCode::DuplicateSettlement, broadcast)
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
    /// The claimant of this settle call.
    pub claimant: Option<ClaimantKey>,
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
            job.claimant.as_ref(),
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

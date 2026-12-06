//! A scripted facilitator mechanism and an instrumented ledger wrapper.
//!
//! [`FakeMechanism`] settles requests built by [`request`] according to a
//! per-payment [`ChainScript`]: reject, fault, or broadcast followed by a
//! sequence of observations (not yet, fault, confirmed, failed, hang). Its
//! chain refuses a broadcast once the payment's validity window has ended,
//! like a real chain refuses an expired authorization. Every step yields
//! once to the executor and is written to a [`Trace`].

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use r402_core::BoxFuture;
use r402_core::error::{ErrorCode, Fault, FaultKind, Rejection};
use r402_core::mechanism::{FacilitatorMechanism, Verified, VerifyContext};
use r402_core::network::{Network, NetworkPattern};
use r402_core::scheme::Scheme;
use r402_core::settlement::{
    Broadcast, Lease, LedgerError, Observation, Reservation, SettleContext, SettledOutcome,
    Settlement, SettlementKey, SettlementLedger, TxRef,
};
use r402_core::time::UnixTime;
use r402_core::wire::{
    DecodeError, Message as _, Object, PaymentPayload, PaymentRequest, PaymentRequirements,
};
use serde_json::{Value, json};

use crate::runtime::yield_now;
use crate::trace::{Event, Trace};

/// The network of every fake request.
pub const NETWORK: &str = "fake:1";

/// The payer every fake broadcast reports.
pub const PAYER: &str = "payer";

/// One answer of the fake chain to an observation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObserveStep {
    /// Not final yet.
    NotYet,
    /// The node failed.
    Fault,
    /// Confirmed.
    Confirmed,
    /// Failed on chain with `invalid_transaction_state`.
    Failed,
    /// Never answers.
    Hang,
}

/// How the fake chain treats one payment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChainScript {
    /// The broadcast is refused with `insufficient_funds`; nothing is sent.
    Reject,
    /// The broadcast fails in an unknown state.
    Fault,
    /// The transaction is sent, then observed with these answers in
    /// order; the last answer repeats.
    Send(Vec<ObserveStep>),
}

/// A payment request for the fake mechanism, identified by `nonce` and
/// valid until `valid_until`.
///
/// # Errors
///
/// A [`DecodeError`] when `nonce` makes the request exceed a decode limit.
pub fn request(nonce: &str, valid_until: UnixTime) -> Result<PaymentRequest, DecodeError> {
    let requirements = json!({
        "scheme": "fake", "network": NETWORK, "amount": "1000", "asset": "FAKE",
        "payTo": "merchant", "maxTimeoutSeconds": 60
    });
    let payload = json!({
        "x402Version": 2, "accepted": requirements,
        "payload": {"nonce": nonce, "validBefore": valid_until.as_secs().to_string()}
    });
    let body =
        json!({"x402Version": 2, "paymentPayload": payload, "paymentRequirements": requirements});
    PaymentRequest::from_json(body.to_string().as_bytes())
}

fn field<'a>(payload: &'a PaymentPayload, name: &str) -> Option<&'a str> {
    payload.payload.get(name).and_then(Value::as_str)
}

#[derive(Debug, Default)]
struct ChainState {
    broadcasts: BTreeMap<String, u32>,
    observed: BTreeMap<String, usize>,
}

/// A scripted [`FacilitatorMechanism`] and [`Settlement`].
pub struct FakeMechanism {
    scheme: Scheme,
    family: NetworkPattern,
    scripts: BTreeMap<String, ChainScript>,
    trace: Arc<Trace>,
    state: Mutex<ChainState>,
}

impl std::fmt::Debug for FakeMechanism {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FakeMechanism")
            .field("scripts", &self.scripts)
            .finish_non_exhaustive()
    }
}

impl FakeMechanism {
    /// A mechanism answering each nonce with its script; unknown nonces
    /// are confirmed on the first observation.
    ///
    /// # Errors
    ///
    /// Never in practice; see [`requirements`].
    pub fn new(
        scripts: BTreeMap<String, ChainScript>,
        trace: Arc<Trace>,
    ) -> Result<Self, DecodeError> {
        let requirements = requirements()?;
        Ok(Self {
            family: NetworkPattern::from(requirements.network),
            scheme: requirements.scheme,
            scripts,
            trace,
            state: Mutex::new(ChainState::default()),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ChainState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// How many transactions were sent for `nonce`.
    #[must_use]
    pub fn sent(&self, nonce: &str) -> u32 {
        self.lock()
            .broadcasts
            .get(nonce)
            .copied()
            .unwrap_or_default()
    }

    fn nonce(request: &PaymentRequest) -> Result<&str, Rejection> {
        field(&request.payment_payload, "nonce")
            .ok_or_else(|| Rejection::new(&ErrorCode::InvalidPayload))
    }

    fn script(&self, nonce: &str) -> ChainScript {
        self.scripts
            .get(nonce)
            .cloned()
            .unwrap_or_else(|| ChainScript::Send(vec![ObserveStep::Confirmed]))
    }

    fn do_broadcast(
        &self,
        request: &PaymentRequest,
        now: UnixTime,
    ) -> Result<Result<Broadcast, Rejection>, Fault> {
        let nonce = Self::nonce(request).map_err(|_| Fault::bare(FaultKind::Network))?;
        let valid_until = self
            .valid_until(request)
            .map_err(|_| Fault::bare(FaultKind::Network))?;
        if now >= valid_until {
            return Ok(Err(Rejection::new(
                &ErrorCode::InvalidExactEvmPayloadAuthorizationValidBefore,
            )));
        }
        match self.script(nonce) {
            ChainScript::Reject => Ok(Err(
                Rejection::new(&ErrorCode::InsufficientFunds).with_payer(PAYER)
            )),
            ChainScript::Fault => Err(Fault::bare(FaultKind::Network)),
            ChainScript::Send(_) => {
                let count = {
                    let mut state = self.lock();
                    let count = state.broadcasts.entry(nonce.to_owned()).or_default();
                    *count += 1;
                    let count = *count;
                    drop(state);
                    count
                };
                let tx = TxRef::new(format!("tx-{nonce}-{count}"));
                Ok(Ok(Broadcast {
                    tx,
                    payer: Some(PAYER.to_owned()),
                }))
            }
        }
    }

    fn step(&self, tx: &TxRef) -> ObserveStep {
        let nonce = tx.as_str().split('-').nth(1).unwrap_or_default().to_owned();
        let ChainScript::Send(steps) = self.script(&nonce) else {
            return ObserveStep::Fault;
        };
        let mut state = self.lock();
        let index = state.observed.entry(tx.as_str().to_owned()).or_default();
        let step = steps
            .get(*index)
            .or_else(|| steps.last())
            .copied()
            .unwrap_or(ObserveStep::Confirmed);
        *index += 1;
        drop(state);
        step
    }
}

impl Settlement for FakeMechanism {
    fn key(&self, request: &PaymentRequest) -> Result<SettlementKey, Rejection> {
        Self::nonce(request).map(|nonce| SettlementKey::new(format!("fake:{nonce}")))
    }

    fn valid_until(&self, request: &PaymentRequest) -> Result<UnixTime, Rejection> {
        field(&request.payment_payload, "validBefore")
            .and_then(|s| s.parse().ok())
            .map(UnixTime::from_secs)
            .ok_or_else(|| Rejection::new(&ErrorCode::InvalidPayload))
    }

    fn broadcast<'a>(
        &'a self,
        request: &'a PaymentRequest,
        ctx: &'a SettleContext,
    ) -> BoxFuture<'a, Result<Result<Broadcast, Rejection>, Fault>> {
        Box::pin(async move {
            yield_now().await;
            let result = self.do_broadcast(request, ctx.now);
            let key = self.key(request).unwrap_or_else(|_| SettlementKey::new(""));
            let traced = match &result {
                Ok(outcome) => Ok(outcome.clone()),
                Err(fault) => Err(fault.kind()),
            };
            self.trace.record(Event::Broadcast {
                key,
                result: traced,
            });
            result
        })
    }

    fn observe<'a>(
        &'a self,
        tx: &'a TxRef,
        _ctx: &'a SettleContext,
    ) -> BoxFuture<'a, Result<Observation, Fault>> {
        Box::pin(async move {
            yield_now().await;
            let result = match self.step(tx) {
                ObserveStep::NotYet => Ok(Observation::NotYet),
                ObserveStep::Fault => Err(FaultKind::Network),
                ObserveStep::Confirmed => Ok(Observation::Confirmed { amount: None }),
                ObserveStep::Failed => Ok(Observation::Failed(Rejection::new(
                    &ErrorCode::InvalidTransactionState,
                ))),
                ObserveStep::Hang => std::future::pending().await,
            };
            self.trace.record(Event::Observe {
                tx: tx.clone(),
                result: result.clone(),
            });
            result.map_err(Fault::bare)
        })
    }
}

impl FacilitatorMechanism for FakeMechanism {
    fn scheme(&self) -> &Scheme {
        &self.scheme
    }

    fn family(&self) -> &NetworkPattern {
        &self.family
    }

    fn kind_extra(&self, _network: &Network) -> Option<Object> {
        None
    }

    fn signers(&self, _network: &Network) -> Vec<String> {
        Vec::new()
    }

    fn verify<'a>(
        &'a self,
        request: &'a PaymentRequest,
        _ctx: &'a VerifyContext,
    ) -> BoxFuture<'a, Result<Result<Verified, Rejection>, Fault>> {
        let verified = Self::nonce(request).map(|_| Verified {
            payer: Some(PAYER.to_owned()),
        });
        Box::pin(std::future::ready(Ok(verified)))
    }

    fn settlement(&self) -> &dyn Settlement {
        self
    }
}

/// A [`SettlementLedger`] wrapper that yields before every call, injects
/// `Unavailable` errors on chosen calls and writes every call to a
/// [`Trace`].
pub struct InstrumentedLedger {
    inner: Arc<dyn SettlementLedger>,
    trace: Arc<Trace>,
    faults: BTreeSet<usize>,
    calls: Mutex<usize>,
}

impl std::fmt::Debug for InstrumentedLedger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InstrumentedLedger")
            .field("faults", &self.faults)
            .finish_non_exhaustive()
    }
}

impl InstrumentedLedger {
    /// Wraps `inner`; the calls whose zero-based index is in `faults` fail
    /// with [`LedgerError::Unavailable`] without reaching `inner`.
    #[must_use]
    pub fn new(
        inner: Arc<dyn SettlementLedger>,
        trace: Arc<Trace>,
        faults: BTreeSet<usize>,
    ) -> Self {
        Self {
            inner,
            trace,
            faults,
            calls: Mutex::new(0),
        }
    }

    fn inject(&self) -> bool {
        let index = {
            let mut calls = self
                .calls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let index = *calls;
            *calls += 1;
            index
        };
        self.faults.contains(&index)
    }
}

fn injected<T>() -> Result<T, LedgerError> {
    Err(LedgerError::Unavailable("injected".to_owned()))
}

impl SettlementLedger for InstrumentedLedger {
    fn reserve<'a>(
        &'a self,
        key: &'a SettlementKey,
        ttl: Duration,
    ) -> BoxFuture<'a, Result<Reservation, LedgerError>> {
        Box::pin(async move {
            yield_now().await;
            let injected_now = self.inject();
            let result = if injected_now {
                injected()
            } else {
                self.inner.reserve(key, ttl).await
            };
            self.trace.record(Event::Reserve {
                key: key.clone(),
                ttl,
                injected: injected_now,
                result: result.clone(),
            });
            result
        })
    }

    fn record_broadcast<'a>(
        &'a self,
        lease: &'a Lease,
        broadcast: &'a Broadcast,
    ) -> BoxFuture<'a, Result<(), LedgerError>> {
        Box::pin(async move {
            yield_now().await;
            let injected_now = self.inject();
            let result = if injected_now {
                injected()
            } else {
                self.inner.record_broadcast(lease, broadcast).await
            };
            self.trace.record(Event::RecordBroadcast {
                lease: lease.clone(),
                broadcast: broadcast.clone(),
                injected: injected_now,
                result: result.clone(),
            });
            result
        })
    }

    fn complete<'a>(
        &'a self,
        lease: &'a Lease,
        outcome: &'a SettledOutcome,
    ) -> BoxFuture<'a, Result<(), LedgerError>> {
        Box::pin(async move {
            yield_now().await;
            let injected_now = self.inject();
            let result = if injected_now {
                injected()
            } else {
                self.inner.complete(lease, outcome).await
            };
            self.trace.record(Event::Complete {
                lease: lease.clone(),
                outcome: outcome.clone(),
                injected: injected_now,
                result: result.clone(),
            });
            result
        })
    }

    fn release<'a>(&'a self, lease: &'a Lease) -> BoxFuture<'a, Result<(), LedgerError>> {
        Box::pin(async move {
            yield_now().await;
            let injected_now = self.inject();
            let result = if injected_now {
                injected()
            } else {
                self.inner.release(lease).await
            };
            self.trace.record(Event::Release {
                lease: lease.clone(),
                injected: injected_now,
                result: result.clone(),
            });
            result
        })
    }
}

/// The requirements every fake request carries.
///
/// # Errors
///
/// Never in practice; the literal request decodes.
pub fn requirements() -> Result<PaymentRequirements, DecodeError> {
    request("0", UnixTime::from_secs(1)).map(|r| r.payment_requirements)
}

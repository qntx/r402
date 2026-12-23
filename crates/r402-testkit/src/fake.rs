//! A scripted facilitator mechanism, an instrumented settlement wrapper
//! and an instrumented ledger wrapper.
//!
//! [`FakeMechanism`] settles requests built by [`request`] according to a
//! per-payment [`ChainScript`]: a prepare step (sign, reject, fault), a
//! sequence of submit answers indexed by submit attempt (accept, reject,
//! fault after landing, fault without landing) and a sequence of
//! observation answers per transaction. Its chain refuses a transaction
//! once the payment's validity window has ended, like a real chain
//! refuses an expired authorization, and a transaction it never accepted
//! is never observed. The mechanism itself neither yields nor writes a
//! [`Trace`]: [`InstrumentedSettlement`] does both, so the same fake can
//! serve the conformance tests uninstrumented.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use r402_core::BoxFuture;
use r402_core::amount::Amount;
use r402_core::error::{ErrorCode, Fault, FaultKind, Rejection};
use r402_core::flow::{FlowDeclaration, FlowError, MethodFlows, PaymentFlow};
use r402_core::mechanism::{
    AmountRule, ClientMechanism, CreatePayloadError, FacilitatorMechanism, PayloadContext,
    RequirementsError, SchemePayload, ServerMechanism, Verified, VerifyContext,
};
use r402_core::network::{Network, NetworkPattern};
use r402_core::price::{AssetAmount, Price, PriceError};
use r402_core::scheme::Scheme;
use r402_core::settlement::{
    Broadcast, ClaimantKey, Completion, Lease, LedgerError, LedgerStats, Observation, Prepare,
    Prepared, Reservation, SettleContext, SettledOutcome, Settlement, SettlementKey,
    SettlementLedger, TxRef,
};
use r402_core::time::UnixTime;
use r402_core::wire::{
    DecodeError, Message as _, Object, PaymentPayload, PaymentRequest, PaymentRequirements,
    SupportedKind,
};
use serde_json::{Value, json};

use crate::differential::ScriptedChain;
use crate::runtime::yield_now;
use crate::trace::{Event, PrepareTrace, Trace};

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

/// What the fake chain does with a payment in `prepare`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrepareStep {
    /// Builds and signs the transaction; sends nothing.
    Sign,
    /// Refuses with `insufficient_funds`.
    Reject,
    /// Fails in an unknown state.
    Fault,
}

/// What the fake chain does with one `submit` attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubmitStep {
    /// Accepts the transaction; it can land.
    Accept,
    /// Refuses it with `unexpected_settle_error`; nothing was accepted.
    Reject,
    /// Accepts it but reports an unknown outcome; the transaction landed.
    FaultLanded,
    /// Reports an unknown outcome; the transaction never left the chain's
    /// edge and cannot land.
    FaultLost,
}

/// How the fake chain treats one payment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChainScript {
    /// The prepare step.
    pub prepare: PrepareStep,
    /// The submit answers in attempt order; the last repeats and an
    /// empty list accepts.
    pub submit: Vec<SubmitStep>,
    /// The observation answers of a landed transaction in order; the
    /// last repeats and an empty list confirms.
    pub observe: Vec<ObserveStep>,
}

impl ChainScript {
    /// Signs, accepts and observes with `observe`.
    #[must_use]
    pub fn send(observe: &[ObserveStep]) -> Self {
        Self {
            prepare: PrepareStep::Sign,
            submit: vec![SubmitStep::Accept],
            observe: observe.to_vec(),
        }
    }

    /// Signs, accepts and confirms on the first observation.
    #[must_use]
    pub fn confirmed() -> Self {
        Self::send(&[ObserveStep::Confirmed])
    }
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

/// A fake request whose settlement-time requirements carry `amount` while
/// its payload still authorizes the maximum of `1000`, as `upto` does.
///
/// # Errors
///
/// A [`DecodeError`] when `nonce` makes the request exceed a decode limit.
pub fn request_with_settle_amount(
    nonce: &str,
    valid_until: UnixTime,
    amount: Amount,
) -> Result<PaymentRequest, DecodeError> {
    let mut request = request(nonce, valid_until)?;
    request.payment_requirements.amount = amount;
    Ok(request)
}

fn field<'a>(payload: &'a PaymentPayload, name: &str) -> Option<&'a str> {
    payload.payload.get(name).and_then(Value::as_str)
}

/// The payload of a prepared fake transaction, read back in `submit`.
struct FakeTx {
    nonce: String,
    valid_until: UnixTime,
}

#[derive(Debug, Default)]
struct ChainState {
    prepared: BTreeMap<String, u32>,
    submits: BTreeMap<String, usize>,
    landed: BTreeMap<String, String>,
    observed: BTreeMap<String, usize>,
}

/// A scripted [`FacilitatorMechanism`] and [`Settlement`]; see the module
/// documentation for the chain contract.
pub struct FakeMechanism {
    scheme: Scheme,
    family: NetworkPattern,
    scripts: BTreeMap<String, ChainScript>,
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
    pub fn new(scripts: BTreeMap<String, ChainScript>) -> Result<Self, DecodeError> {
        let requirements = requirements()?;
        Ok(Self {
            family: NetworkPattern::from(requirements.network),
            scheme: requirements.scheme,
            scripts,
            state: Mutex::new(ChainState::default()),
        })
    }

    /// A mechanism whose payment `i` follows `scripts[i]`; out-of-range
    /// payments are confirmed on the first observation.
    ///
    /// # Errors
    ///
    /// Never in practice; see [`requirements`].
    pub fn scripted(scripts: &[ChainScript]) -> Result<Self, DecodeError> {
        let scripts = scripts
            .iter()
            .enumerate()
            .map(|(i, script)| (i.to_string(), script.clone()))
            .collect();
        Self::new(scripts)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ChainState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// How many transactions were prepared for `nonce`.
    #[must_use]
    pub fn prepared(&self, nonce: &str) -> u32 {
        self.lock().prepared.get(nonce).copied().unwrap_or_default()
    }

    /// How many transactions of `nonce` the chain accepted.
    #[must_use]
    pub fn landed(&self, nonce: &str) -> u32 {
        let prefix = format!("tx-{nonce}-");
        let count = self
            .lock()
            .landed
            .keys()
            .filter(|tx| tx.starts_with(&prefix))
            .count();
        u32::try_from(count).unwrap_or(u32::MAX)
    }

    fn nonce(request: &PaymentRequest) -> Result<&str, Rejection> {
        field(&request.payment_payload, "nonce")
            .ok_or_else(|| Rejection::new(&ErrorCode::InvalidPayload))
    }

    fn script(&self, nonce: &str) -> ChainScript {
        self.scripts
            .get(nonce)
            .cloned()
            .unwrap_or_else(ChainScript::confirmed)
    }

    fn do_prepare(
        &self,
        request: &PaymentRequest,
        now: UnixTime,
    ) -> Result<Result<Prepare, Rejection>, Fault> {
        let nonce = Self::nonce(request).map_err(|_| Fault::bare(FaultKind::Network))?;
        let valid_until = self
            .valid_until(request)
            .map_err(|_| Fault::bare(FaultKind::Network))?;
        if now >= valid_until {
            return Ok(Err(Rejection::new(
                &ErrorCode::InvalidExactEvmPayloadAuthorizationValidBefore,
            )));
        }
        if request.payment_requirements.amount.is_zero() {
            return Ok(Ok(Prepare::NoCharge {
                payer: Some(PAYER.to_owned()),
            }));
        }
        match self.script(nonce).prepare {
            PrepareStep::Reject => Ok(Err(
                Rejection::new(&ErrorCode::InsufficientFunds).with_payer(PAYER)
            )),
            PrepareStep::Fault => Err(Fault::bare(FaultKind::Network)),
            PrepareStep::Sign => {
                let count = {
                    let mut state = self.lock();
                    let count = state.prepared.entry(nonce.to_owned()).or_default();
                    *count += 1;
                    let count = *count;
                    drop(state);
                    count
                };
                let Ok(tx) = TxRef::new(format!("tx-{nonce}-{count}")) else {
                    return Ok(Err(Rejection::new(&ErrorCode::InvalidPayload)));
                };
                let payload = FakeTx {
                    nonce: nonce.to_owned(),
                    valid_until,
                };
                Ok(Ok(Prepare::Transaction(Prepared::new(
                    Broadcast {
                        context: None,
                        tx,
                        payer: Some(PAYER.to_owned()),
                    },
                    payload,
                ))))
            }
        }
    }

    fn do_submit(
        &self,
        prepared: &Prepared,
        now: UnixTime,
    ) -> Result<Result<(), Rejection>, Fault> {
        let Some(fake) = prepared.payload::<FakeTx>() else {
            return Ok(Err(Rejection::new(&ErrorCode::UnexpectedSettleError)));
        };
        if now >= fake.valid_until {
            return Ok(Err(Rejection::new(
                &ErrorCode::InvalidExactEvmPayloadAuthorizationValidBefore,
            )));
        }
        let step = {
            let mut state = self.lock();
            let index = state.submits.entry(fake.nonce.clone()).or_default();
            let steps = &self.script(&fake.nonce).submit;
            let step = steps
                .get(*index)
                .or_else(|| steps.last())
                .copied()
                .unwrap_or(SubmitStep::Accept);
            *index += 1;
            drop(state);
            step
        };
        let tx = prepared.broadcast().tx.as_str().to_owned();
        match step {
            SubmitStep::Accept => {
                self.lock().landed.insert(tx, fake.nonce.clone());
                Ok(Ok(()))
            }
            SubmitStep::Reject => Ok(Err(Rejection::new(&ErrorCode::UnexpectedSettleError)
                .with_message("fee payer out of gas"))),
            SubmitStep::FaultLanded => {
                self.lock().landed.insert(tx, fake.nonce.clone());
                Err(Fault::bare(FaultKind::Network))
            }
            SubmitStep::FaultLost => Err(Fault::bare(FaultKind::Network)),
        }
    }

    fn step(&self, tx: &TxRef) -> ObserveStep {
        let mut state = self.lock();
        let Some(nonce) = state.landed.get(tx.as_str()).cloned() else {
            drop(state);
            return ObserveStep::NotYet;
        };
        let steps = self.script(&nonce).observe;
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

    fn prepare<'a>(
        &'a self,
        request: &'a PaymentRequest,
        ctx: &'a SettleContext,
    ) -> BoxFuture<'a, Result<Result<Prepare, Rejection>, Fault>> {
        Box::pin(std::future::ready(self.do_prepare(request, ctx.now)))
    }

    fn submit<'a>(
        &'a self,
        prepared: &'a Prepared,
        ctx: &'a SettleContext,
    ) -> BoxFuture<'a, Result<Result<(), Rejection>, Fault>> {
        Box::pin(std::future::ready(self.do_submit(prepared, ctx.now)))
    }

    fn observe<'a>(
        &'a self,
        tx: &'a Broadcast,
        _request: &'a PaymentRequest,
        _ctx: &'a SettleContext,
    ) -> BoxFuture<'a, Result<Observation, Fault>> {
        Box::pin(async move {
            match self.step(&tx.tx) {
                ObserveStep::NotYet => Ok(Observation::NotYet),
                ObserveStep::Fault => Err(Fault::bare(FaultKind::Network)),
                ObserveStep::Confirmed => Ok(Observation::Confirmed { amount: None }),
                ObserveStep::Failed => Ok(Observation::Failed(Rejection::new(
                    &ErrorCode::InvalidTransactionState,
                ))),
                ObserveStep::Hang => std::future::pending().await,
            }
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

impl ScriptedChain for FakeMechanism {
    fn mechanism(&self) -> &dyn FacilitatorMechanism {
        self
    }

    fn request(
        &self,
        index: usize,
        valid_until: UnixTime,
        settle_amount: Option<u64>,
    ) -> Result<PaymentRequest, DecodeError> {
        let mut request = request(&index.to_string(), valid_until)?;
        if let Some(amount) = settle_amount {
            request.payment_requirements.amount = Amount::from(amount);
        }
        Ok(request)
    }

    fn landed(&self, tx: &TxRef) -> bool {
        self.lock().landed.contains_key(tx.as_str())
    }
}

/// A fake buyer mechanism building unique fake payloads.
pub struct FakeClient {
    scheme: Scheme,
    next: AtomicUsize,
    fail: bool,
}

impl std::fmt::Debug for FakeClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FakeClient").finish_non_exhaustive()
    }
}

impl FakeClient {
    /// A client that signs every fake payment.
    ///
    /// # Errors
    ///
    /// Never in practice; see [`requirements`].
    pub fn new() -> Result<Self, DecodeError> {
        Self::with_failure(false)
    }

    /// A client whose payload creation always fails.
    ///
    /// # Errors
    ///
    /// Never in practice; see [`requirements`].
    pub fn failing() -> Result<Self, DecodeError> {
        Self::with_failure(true)
    }

    fn with_failure(fail: bool) -> Result<Self, DecodeError> {
        requirements().map(|requirements| Self {
            scheme: requirements.scheme,
            next: AtomicUsize::new(0),
            fail,
        })
    }
}

impl ClientMechanism for FakeClient {
    fn scheme(&self) -> &Scheme {
        &self.scheme
    }

    fn supports(&self, requirements: &PaymentRequirements) -> bool {
        if requirements.scheme.as_str() != self.scheme.as_str()
            || requirements.network.as_str() != NETWORK
        {
            return false;
        }
        let method_supported = match requirements
            .extra
            .as_ref()
            .and_then(|extra| extra.get("assetTransferMethod"))
        {
            None => true,
            Some(Value::String(method)) => method == "fake",
            Some(_) => false,
        };
        method_supported
            && requirements
                .payment_flow()
                .is_ok_and(|flow| matches!(flow, PaymentFlow::Authorization | PaymentFlow::Upfront))
    }

    fn create_payload<'a>(
        &'a self,
        requirements: &'a PaymentRequirements,
        ctx: &'a PayloadContext<'a>,
    ) -> BoxFuture<'a, Result<SchemePayload, CreatePayloadError>> {
        Box::pin(std::future::ready(if !self.supports(requirements) {
            Err(CreatePayloadError::Unsupported {
                reason: "cannot pay these fake requirements".to_owned(),
            })
        } else if self.fail {
            Err(CreatePayloadError::Unsupported {
                reason: "injected client failure".to_owned(),
            })
        } else {
            let nonce = self.next.fetch_add(1, Ordering::SeqCst);
            let valid_until = ctx
                .now
                .saturating_add(Duration::from_secs(requirements.max_timeout_seconds));
            let mut payload = Object::new();
            payload.insert("nonce".to_owned(), Value::from(format!("client-{nonce}")));
            payload.insert(
                "validBefore".to_owned(),
                Value::from(valid_until.as_secs().to_string()),
            );
            Ok(SchemePayload {
                payload,
                extensions: None,
            })
        }))
    }
}

/// Why the fake server mechanism could not be built.
#[derive(Debug, thiserror::Error)]
pub enum FakeServerError {
    /// The fixed fake requirements did not decode.
    #[error("fake requirements: {0}")]
    Requirements(#[from] DecodeError),
    /// The fixed flow declaration is inconsistent.
    #[error("flow declaration: {0}")]
    Flow(#[from] FlowError),
}

/// A fake resource-server mechanism.
pub struct FakeServer {
    scheme: Scheme,
    flows: FlowDeclaration,
    amount_rule: AmountRule,
}

impl std::fmt::Debug for FakeServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FakeServer").finish_non_exhaustive()
    }
}

impl FakeServer {
    /// A server mechanism for the fake scheme.
    ///
    /// # Errors
    ///
    /// Never in practice: both fixed declarations are valid.
    pub fn new() -> Result<Self, FakeServerError> {
        Self::with_amount_rule(AmountRule::Fixed)
    }

    /// A server mechanism whose amount is a settle-time maximum.
    ///
    /// # Errors
    ///
    /// Never in practice: both fixed declarations are valid.
    pub fn upto() -> Result<Self, FakeServerError> {
        Self::with_amount_rule(AmountRule::UpTo)
    }

    fn with_amount_rule(amount_rule: AmountRule) -> Result<Self, FakeServerError> {
        let flows = FlowDeclaration::new(
            "fake",
            vec![MethodFlows {
                method: "fake",
                supported: &[PaymentFlow::Authorization, PaymentFlow::Upfront],
                default: PaymentFlow::Authorization,
            }],
        )?;
        Ok(Self {
            scheme: requirements()?.scheme,
            flows,
            amount_rule,
        })
    }
}

impl ServerMechanism for FakeServer {
    fn scheme(&self) -> &Scheme {
        &self.scheme
    }

    fn flows(&self) -> &FlowDeclaration {
        &self.flows
    }

    fn amount_rule(&self) -> AmountRule {
        self.amount_rule
    }

    fn parse_price(&self, price: &Price, _network: &Network) -> Result<AssetAmount, PriceError> {
        match price {
            Price::Money(money) => Ok(AssetAmount {
                asset: "FAKE".to_owned(),
                amount: money.to_atomic(3)?,
            }),
            Price::Asset(asset) => Ok(asset.clone()),
        }
    }

    fn finish_requirements(
        &self,
        mut draft: PaymentRequirements,
        kind: &SupportedKind,
    ) -> Result<PaymentRequirements, RequirementsError> {
        if draft.extra.is_some() || kind.extra.is_some() {
            let mut extra = draft.extra.unwrap_or_default();
            merge_kind_extra(&mut extra, kind);
            draft.extra = Some(extra);
        }
        Ok(draft)
    }
}

fn merge_kind_extra(extra: &mut Object, kind: &SupportedKind) {
    if let Some(kind_extra) = &kind.extra {
        for (key, value) in kind_extra {
            extra.entry(key.clone()).or_insert_with(|| value.clone());
        }
    }
}

/// A [`Settlement`] and [`FacilitatorMechanism`] wrapper over a
/// [`ScriptedChain`]'s mechanism.
///
/// It yields once before every chain step and records every `prepare`,
/// `submit` and `observe` in a [`Trace`], including whether the chain
/// accepted each submitted transaction.
pub struct InstrumentedSettlement<C> {
    chain: Arc<C>,
    trace: Arc<Trace>,
}

impl<C> std::fmt::Debug for InstrumentedSettlement<C> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InstrumentedSettlement")
            .finish_non_exhaustive()
    }
}

impl<C: ScriptedChain> InstrumentedSettlement<C> {
    /// Wraps `chain`, writing events to `trace`.
    #[must_use]
    pub const fn new(chain: Arc<C>, trace: Arc<Trace>) -> Self {
        Self { chain, trace }
    }

    /// The wrapped chain.
    #[must_use]
    pub const fn chain(&self) -> &Arc<C> {
        &self.chain
    }

    fn settlement(&self) -> &dyn Settlement {
        self.chain.mechanism().settlement()
    }
}

impl<C: ScriptedChain> Settlement for InstrumentedSettlement<C> {
    fn key(&self, request: &PaymentRequest) -> Result<SettlementKey, Rejection> {
        self.settlement().key(request)
    }

    fn matches_request(
        &self,
        request: &PaymentRequest,
        broadcast: &Broadcast,
    ) -> Result<bool, Fault> {
        self.settlement().matches_request(request, broadcast)
    }

    fn valid_until(&self, request: &PaymentRequest) -> Result<UnixTime, Rejection> {
        self.settlement().valid_until(request)
    }

    fn prepare<'a>(
        &'a self,
        request: &'a PaymentRequest,
        ctx: &'a SettleContext,
    ) -> BoxFuture<'a, Result<Result<Prepare, Rejection>, Fault>> {
        Box::pin(async move {
            yield_now().await;
            let result = self.settlement().prepare(request, ctx).await;
            let key = self
                .settlement()
                .key(request)
                .unwrap_or_else(|_| SettlementKey::new(""));
            let traced = match &result {
                Ok(Ok(Prepare::Transaction(prepared))) => {
                    Ok(Ok(PrepareTrace::Transaction(prepared.broadcast().clone())))
                }
                Ok(Ok(Prepare::NoCharge { payer })) => Ok(Ok(PrepareTrace::NoCharge {
                    payer: payer.clone(),
                })),
                Ok(Err(rejection)) => Ok(Err(rejection.clone())),
                Err(fault) => Err(fault.kind()),
            };
            self.trace.record(Event::Prepare {
                key,
                result: traced,
            });
            result
        })
    }

    fn submit<'a>(
        &'a self,
        prepared: &'a Prepared,
        ctx: &'a SettleContext,
    ) -> BoxFuture<'a, Result<Result<(), Rejection>, Fault>> {
        Box::pin(async move {
            yield_now().await;
            let result = self.settlement().submit(prepared, ctx).await;
            let tx = prepared.broadcast().tx.clone();
            let traced = match &result {
                Ok(outcome) => Ok(outcome.clone()),
                Err(fault) => Err(fault.kind()),
            };
            self.trace.record(Event::Submit {
                landed: self.chain.landed(&tx),
                tx,
                result: traced,
            });
            result
        })
    }

    fn observe<'a>(
        &'a self,
        tx: &'a Broadcast,
        request: &'a PaymentRequest,
        ctx: &'a SettleContext,
    ) -> BoxFuture<'a, Result<Observation, Fault>> {
        Box::pin(async move {
            yield_now().await;
            let result = self.settlement().observe(tx, request, ctx).await;
            let tx = &tx.tx;
            let traced = match &result {
                Ok(observation) => Ok(observation.clone()),
                Err(fault) => Err(fault.kind()),
            };
            self.trace.record(Event::Observe {
                tx: tx.clone(),
                result: traced,
            });
            result
        })
    }
}

impl<C: ScriptedChain> FacilitatorMechanism for InstrumentedSettlement<C> {
    fn scheme(&self) -> &Scheme {
        self.chain.mechanism().scheme()
    }

    fn family(&self) -> &NetworkPattern {
        self.chain.mechanism().family()
    }

    fn kind_extra(&self, network: &Network) -> Option<Object> {
        self.chain.mechanism().kind_extra(network)
    }

    fn signers(&self, network: &Network) -> Vec<String> {
        self.chain.mechanism().signers(network)
    }

    fn verify<'a>(
        &'a self,
        request: &'a PaymentRequest,
        ctx: &'a VerifyContext,
    ) -> BoxFuture<'a, Result<Result<Verified, Rejection>, Fault>> {
        self.chain.mechanism().verify(request, ctx)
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
        claimant: Option<&'a ClaimantKey>,
        ttl: Duration,
    ) -> BoxFuture<'a, Result<Reservation, LedgerError>> {
        Box::pin(async move {
            yield_now().await;
            let injected_now = self.inject();
            let result = if injected_now {
                injected()
            } else {
                self.inner.reserve(key, claimant, ttl).await
            };
            self.trace.record(Event::Reserve {
                key: key.clone(),
                claimant: claimant.cloned(),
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
    ) -> BoxFuture<'a, Result<Completion, LedgerError>> {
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

    fn stats(&self) -> BoxFuture<'_, Result<LedgerStats, LedgerError>> {
        self.inner.stats()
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

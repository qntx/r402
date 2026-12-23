//! Resource-server engine tests.

#![allow(
    unused_crate_dependencies,
    reason = "each test binary uses a subset of the dependencies"
)]
#![allow(clippy::tests_outside_test_module, reason = "integration test file")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::missing_assert_message,
    clippy::clone_on_ref_ptr,
    clippy::shadow_unrelated,
    clippy::excessive_nesting,
    clippy::cognitive_complexity,
    clippy::too_many_lines,
    clippy::redundant_clone,
    clippy::print_stdout,
    reason = "test assertions"
)]

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use r402_core::BoxFuture;
use r402_core::amount::Amount;
use r402_core::entropy::Entropy;
use r402_core::error::{ErrorCode, Fault, FaultKind, Rejection};
use r402_core::flow::{FlowDeclaration, MethodFlows, PaymentFlow};
use r402_core::mechanism::{FacilitatorMechanism, RequirementsError, ServerMechanism};
use r402_core::network::Network;
use r402_core::price::{AssetAmount, Price, PriceError};
use r402_core::scheme::Scheme;
use r402_core::settle::Spawn;
use r402_core::settlement::ClaimantKey;
use r402_core::time::{Clock, Sleeper, UnixTime};
use r402_core::version::X402Version;
use r402_core::wire::{
    Extensions, Object, PaymentPayload, PaymentRequest, PaymentRequired, PaymentRequirements,
    ResourceInfo, SettleResponse, SupportedKind, SupportedResponse, VerifyResponse,
};
use r402_facilitator::{Facilitator, FacilitatorBuilder, Reply, Runtime};
use r402_server::{
    Authorized, Begin, BuildError, CacheConfig, FacilitatorPort, Offer, Presented, ResourceServer,
    Route, ServerConfig, SettleAmountError, Settlement,
};
use r402_testkit::fake::{FakeMechanism, FakeServer, NETWORK, request};
use r402_testkit::runtime::{ManualRuntime, yield_now};
use r402_testkit::time::ManualClock;
use serde_json::{Value, json};

const START: UnixTime = UnixTime::from_secs(1_000);

fn network() -> Network {
    NETWORK.parse().unwrap()
}

fn scheme() -> Scheme {
    "fake".parse().unwrap()
}

fn resource() -> ResourceInfo {
    ResourceInfo {
        url: "https://example.test/r".to_owned(),
        description: None,
        mime_type: None,
        service_name: None,
        tags: None,
        icon_url: None,
    }
}

fn offer(flow: PaymentFlow) -> Offer {
    let extra = (flow == PaymentFlow::Upfront)
        .then(|| Object::from_iter([("paymentFlow".to_owned(), Value::from("upfront"))]));
    Offer {
        scheme: scheme(),
        network: network(),
        price: "1".parse::<Price>().unwrap(),
        pay_to: "merchant".to_owned(),
        max_timeout_seconds: 60,
        extra,
    }
}

fn route(flow: PaymentFlow) -> Route {
    Route {
        resource: resource(),
        offers: vec![offer(flow)],
        extensions: None,
        streaming: false,
    }
}

fn supported() -> SupportedResponse {
    SupportedResponse {
        kinds: vec![SupportedKind {
            x402_version: X402Version,
            scheme: scheme(),
            network: network(),
            extra: None,
        }],
        extensions: Vec::new(),
        signers: BTreeMap::new(),
    }
}

fn valid_verify() -> VerifyResponse {
    VerifyResponse {
        is_valid: true,
        invalid_reason: None,
        invalid_message: None,
        payer: Some("payer".to_owned()),
        extensions: None,
        extra: None,
    }
}

fn settle_success() -> SettleResponse {
    SettleResponse {
        success: true,
        error_reason: None,
        error_message: None,
        payer: Some("payer".to_owned()),
        transaction: "tx".to_owned(),
        network: network(),
        amount: None,
        extensions: None,
        extra: None,
    }
}

fn settle_failure(code: ErrorCode) -> SettleResponse {
    let mut response = SettleResponse::failure(network(), &Rejection::new(&code), None);
    if code == ErrorCode::SettlementPending {
        "tx-pending".clone_into(&mut response.transaction);
    }
    response
}

#[derive(Default)]
struct TestEntropy {
    next: Mutex<u8>,
}

impl Entropy for TestEntropy {
    fn fill(&self, out: &mut [u8]) -> Result<(), Fault> {
        let byte = {
            let mut next = self
                .next
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *next = next.wrapping_add(1);
            *next
        };
        out.fill(byte);
        Ok(())
    }
}

fn entropy() -> Arc<dyn Entropy> {
    Arc::new(TestEntropy::default())
}

struct FailingEntropy;

impl Entropy for FailingEntropy {
    fn fill(&self, _out: &mut [u8]) -> Result<(), Fault> {
        Err(Fault::bare(FaultKind::Randomness))
    }
}

enum Step<T> {
    Value(T),
    YieldValue(T),
    Fault(FaultKind),
    Hang,
}

struct Port {
    supported: Mutex<VecDeque<Step<SupportedResponse>>>,
    verify: Mutex<VecDeque<Step<VerifyResponse>>>,
    settle: Mutex<VecDeque<Step<SettleResponse>>>,
    supported_calls: AtomicUsize,
    verify_calls: AtomicUsize,
    settle_calls: AtomicUsize,
    settle_times: Mutex<Vec<UnixTime>>,
    settle_keys: Mutex<Vec<String>>,
    settle_requests: Mutex<Vec<PaymentRequest>>,
    clock: Arc<ManualClock>,
}

impl Port {
    const fn new(clock: Arc<ManualClock>) -> Self {
        Self {
            supported: Mutex::new(VecDeque::new()),
            verify: Mutex::new(VecDeque::new()),
            settle: Mutex::new(VecDeque::new()),
            supported_calls: AtomicUsize::new(0),
            verify_calls: AtomicUsize::new(0),
            settle_calls: AtomicUsize::new(0),
            settle_times: Mutex::new(Vec::new()),
            settle_keys: Mutex::new(Vec::new()),
            settle_requests: Mutex::new(Vec::new()),
            clock,
        }
    }

    fn push_supported(&self, step: Step<SupportedResponse>) {
        self.supported.lock().unwrap().push_back(step);
    }

    fn push_verify(&self, step: Step<VerifyResponse>) {
        self.verify.lock().unwrap().push_back(step);
    }

    fn push_settle(&self, step: Step<SettleResponse>) {
        self.settle.lock().unwrap().push_back(step);
    }
}

async fn answer<T: Clone>(step: Option<Step<T>>, default: T) -> Result<T, Fault> {
    match step.unwrap_or(Step::Value(default)) {
        Step::Value(value) => Ok(value),
        Step::YieldValue(value) => {
            yield_now().await;
            Ok(value)
        }
        Step::Fault(kind) => Err(Fault::bare(kind)),
        Step::Hang => std::future::pending().await,
    }
}

impl FacilitatorPort for Port {
    fn verify<'a>(
        &'a self,
        _request: &'a PaymentRequest,
    ) -> BoxFuture<'a, Result<VerifyResponse, Fault>> {
        self.verify_calls.fetch_add(1, Ordering::SeqCst);
        let step = self.verify.lock().unwrap().pop_front();
        Box::pin(answer(step, valid_verify()))
    }

    fn settle<'a>(
        &'a self,
        request: &'a PaymentRequest,
        claimant: &'a ClaimantKey,
    ) -> BoxFuture<'a, Result<SettleResponse, Fault>> {
        self.settle_calls.fetch_add(1, Ordering::SeqCst);
        self.settle_times.lock().unwrap().push(self.clock.now());
        self.settle_keys
            .lock()
            .unwrap()
            .push(claimant.as_str().to_owned());
        self.settle_requests.lock().unwrap().push(request.clone());
        let step = self.settle.lock().unwrap().pop_front();
        Box::pin(answer(step, settle_success()))
    }

    fn supported(&self) -> BoxFuture<'_, Result<SupportedResponse, Fault>> {
        self.supported_calls.fetch_add(1, Ordering::SeqCst);
        let step = self.supported.lock().unwrap().pop_front();
        Box::pin(answer(step, supported()))
    }
}

struct Fixture {
    server: ResourceServer,
    port: Arc<Port>,
    runtime: Arc<ManualRuntime>,
    clock: Arc<ManualClock>,
}

fn make_fixture(route: Route) -> Fixture {
    fixture_with_config(route, ServerConfig::default())
}

fn fixture_with_config(route: Route, config: ServerConfig) -> Fixture {
    fixture_with_mechanism(route, config, Arc::new(FakeServer::new().unwrap()))
}

fn fixture_with_mechanism(
    route: Route,
    config: ServerConfig,
    mechanism: Arc<dyn ServerMechanism>,
) -> Fixture {
    let clock = Arc::new(ManualClock::new(START));
    let runtime = ManualRuntime::new(clock.clone());
    let port = Arc::new(Port::new(clock.clone()));
    let server = ResourceServer::builder(port.clone(), clock.clone(), clock.clone(), entropy())
        .config(config)
        .mechanism(mechanism)
        .route("r", route)
        .build()
        .unwrap();
    Fixture {
        server,
        port,
        runtime,
        clock,
    }
}

fn payload(nonce: &str) -> PaymentPayload {
    request(nonce, START.saturating_add(Duration::from_secs(60)))
        .unwrap()
        .payment_payload
}

fn begin(fixture: &Fixture, presented: Presented) -> Begin {
    let server = fixture.server.clone();
    fixture
        .runtime
        .block_on(async move { server.begin("r", presented).await })
}

fn matched_payload(fixture: &Fixture, nonce: &str) -> PaymentPayload {
    let server = fixture.server.clone();
    let required = fixture
        .runtime
        .block_on(async move { server.payment_required("r").await })
        .unwrap();
    let mut payload = payload(nonce);
    payload.accepted = required.accepts[0].clone();
    payload
}

fn required_offer(begin: Begin) -> PaymentRequired {
    match begin {
        Begin::Required(required) => required,
        other => panic!("unexpected begin {other:?}"),
    }
}

fn required_error(begin: Begin) -> (String, PaymentRequired) {
    match begin {
        Begin::Required(required) | Begin::Malformed(required) => {
            (required.error.clone().unwrap(), required)
        }
        Begin::Refused { required, code, .. } => {
            assert_eq!(required.error.as_deref(), Some(code.as_str()));
            (code, required)
        }
        other => panic!("unexpected begin {other:?}"),
    }
}

#[test]
fn build_validation_rejects_each_invalid_shape() {
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(START));
    let sleeper_clock = Arc::new(ManualClock::new(START));
    let sleeper: Arc<dyn Sleeper> = sleeper_clock;
    let port: Arc<dyn FacilitatorPort> = Arc::new(Port::new(Arc::new(ManualClock::new(START))));
    let mechanism = || -> Arc<dyn ServerMechanism> { Arc::new(FakeServer::new().unwrap()) };
    let build = |route: Route| {
        ResourceServer::builder(port.clone(), clock.clone(), sleeper.clone(), entropy())
            .mechanism(mechanism())
            .route("r", route)
            .build()
    };
    let mut bad_resource = route(PaymentFlow::Authorization);
    bad_resource.resource.service_name = Some(String::new());
    assert!(matches!(
        build(bad_resource),
        Err(BuildError::InvalidResource { .. })
    ));
    let mut empty = route(PaymentFlow::Authorization);
    empty.offers.clear();
    assert!(matches!(build(empty), Err(BuildError::EmptyOffers { .. })));
    let mut many = route(PaymentFlow::Authorization);
    many.offers = vec![offer(PaymentFlow::Authorization); 257];
    assert!(matches!(build(many), Err(BuildError::TooManyOffers { .. })));
    let mut unregistered = route(PaymentFlow::Authorization);
    unregistered.offers[0].scheme = "other".parse().unwrap();
    assert!(matches!(
        build(unregistered),
        Err(BuildError::UnregisteredScheme { .. })
    ));
    let mut flow = route(PaymentFlow::Authorization);
    flow.offers[0].extra = Some(Object::from_iter([(
        "paymentFlow".to_owned(),
        Value::from("mystery"),
    )]));
    assert!(matches!(build(flow), Err(BuildError::InvalidFlow { .. })));
    let mut streaming = route(PaymentFlow::Authorization);
    streaming.streaming = true;
    assert!(matches!(
        build(streaming),
        Err(BuildError::StreamingRequiresUpfront { .. })
    ));
    let mut extensions = route(PaymentFlow::Authorization);
    extensions.extensions = Some(Extensions(Object::from_iter([(
        "bad".to_owned(),
        json!({"info":{}}),
    )])));
    assert!(matches!(
        build(extensions),
        Err(BuildError::InvalidExtensions { .. })
    ));

    assert!(matches!(
        ResourceServer::builder(port.clone(), clock.clone(), sleeper.clone(), entropy())
            .mechanism(mechanism())
            .mechanism(mechanism())
            .route("r", route(PaymentFlow::Authorization))
            .build(),
        Err(BuildError::DuplicateMechanism { .. })
    ));
    assert!(matches!(
        ResourceServer::builder(port.clone(), clock.clone(), sleeper.clone(), entropy())
            .mechanism(mechanism())
            .route("r", route(PaymentFlow::Authorization))
            .route("r", route(PaymentFlow::Authorization))
            .build(),
        Err(BuildError::DuplicateRoute { .. })
    ));
    assert!(matches!(
        ResourceServer::builder(port.clone(), clock.clone(), sleeper.clone(), entropy())
            .mechanism(Arc::new(BadPriceServer {
                inner: FakeServer::new().unwrap(),
            }))
            .route("r", route(PaymentFlow::Authorization))
            .build(),
        Err(BuildError::InvalidPrice { .. })
    ));
}

struct EscrowServer {
    inner: FakeServer,
    flows: FlowDeclaration,
}

impl ServerMechanism for EscrowServer {
    fn scheme(&self) -> &Scheme {
        self.inner.scheme()
    }
    fn flows(&self) -> &FlowDeclaration {
        &self.flows
    }
    fn parse_price(&self, price: &Price, network: &Network) -> Result<AssetAmount, PriceError> {
        self.inner.parse_price(price, network)
    }
    fn finish_requirements(
        &self,
        draft: PaymentRequirements,
        kind: &SupportedKind,
    ) -> Result<PaymentRequirements, RequirementsError> {
        self.inner.finish_requirements(draft, kind)
    }
}

struct BadPriceServer {
    inner: FakeServer,
}

impl ServerMechanism for BadPriceServer {
    fn scheme(&self) -> &Scheme {
        self.inner.scheme()
    }
    fn flows(&self) -> &FlowDeclaration {
        self.inner.flows()
    }
    fn parse_price(&self, _price: &Price, _network: &Network) -> Result<AssetAmount, PriceError> {
        Err(PriceError::Unsupported {
            reason: "test asset missing".to_owned(),
        })
    }
    fn finish_requirements(
        &self,
        draft: PaymentRequirements,
        kind: &SupportedKind,
    ) -> Result<PaymentRequirements, RequirementsError> {
        self.inner.finish_requirements(draft, kind)
    }
}

#[test]
fn build_rejects_escrow_and_streaming_is_allowed_when_every_offer_is_upfront() {
    let clock = Arc::new(ManualClock::new(START));
    let sleeper_clock = Arc::new(ManualClock::new(START));
    let sleeper: Arc<dyn Sleeper> = sleeper_clock;
    let port: Arc<dyn FacilitatorPort> = Arc::new(Port::new(clock.clone()));
    let flows = FlowDeclaration::new(
        "fake",
        vec![MethodFlows {
            method: "fake",
            supported: &[PaymentFlow::Escrow],
            default: PaymentFlow::Escrow,
        }],
    )
    .unwrap();
    let result = ResourceServer::builder(port.clone(), clock.clone(), sleeper.clone(), entropy())
        .mechanism(Arc::new(EscrowServer {
            inner: FakeServer::new().unwrap(),
            flows,
        }))
        .route("r", route(PaymentFlow::Authorization))
        .build();
    assert!(matches!(result, Err(BuildError::EscrowUnsupported { .. })));

    let mut streaming = route(PaymentFlow::Upfront);
    streaming.streaming = true;
    let fixture = make_fixture(streaming);
    assert!(matches!(
        begin(&fixture, Presented::Missing),
        Begin::Required(_)
    ));
}

#[test]
fn requirements_are_built_and_unsupported_offers_are_left_out() {
    let fixture = make_fixture(route(PaymentFlow::Upfront));
    let required = required_offer(begin(&fixture, Presented::Missing));
    assert_eq!(required.accepts.len(), 1);
    assert_eq!(required.accepts[0].amount.as_str(), "1000");
    assert_eq!(
        required.accepts[0].extra.as_ref().unwrap()["paymentFlow"],
        Value::from("upfront")
    );

    let fixture = make_fixture(route(PaymentFlow::Authorization));
    let required = required_offer(begin(&fixture, Presented::Missing));
    assert!(
        !required.accepts[0]
            .extra
            .as_ref()
            .is_some_and(|extra| extra.contains_key("paymentFlow"))
    );

    let port = fixture.port.clone();
    port.push_supported(Step::Value(SupportedResponse::default()));
    fixture.server.invalidate();
    let out = begin(&fixture, Presented::Missing);
    assert!(matches!(out, Begin::Fault(_)));
}

#[test]
fn missing_malformed_and_mismatch_ranking_have_the_right_errors() {
    let fixture = make_fixture(route(PaymentFlow::Authorization));
    let missing = required_offer(begin(&fixture, Presented::Missing));
    assert_eq!(missing.error, None);

    let (error, _) = required_error(begin(
        &fixture,
        Presented::Malformed(ErrorCode::InvalidX402Version),
    ));
    assert_eq!(error, "invalid_x402_version");

    let mut wrong_scheme = payload("mismatch");
    wrong_scheme.accepted.scheme = "other".parse().unwrap();
    let (code, _) = required_error(begin(&fixture, Presented::Payload(wrong_scheme)));
    assert_eq!(code, "unsupported_scheme");
    assert_eq!(fixture.port.verify_calls.load(Ordering::SeqCst), 0);

    let mut wrong_amount = payload("mismatch");
    wrong_amount.accepted.amount = "999".parse().unwrap();
    let (code, _) = required_error(begin(&fixture, Presented::Payload(wrong_amount)));
    assert_eq!(code, "invalid_payment_requirements");
    assert_eq!(fixture.port.verify_calls.load(Ordering::SeqCst), 0);
}

#[test]
fn authorization_verify_outcomes_and_authorized_lifecycle() {
    let fixture = make_fixture(route(PaymentFlow::Authorization));
    fixture.port.push_verify(Step::Value(VerifyResponse {
        is_valid: false,
        invalid_reason: Some("insufficient_funds".to_owned()),
        invalid_message: None,
        payer: None,
        extensions: None,
        extra: None,
    }));
    let (code, _) = required_error(begin(&fixture, Presented::Payload(payload("invalid"))));
    assert_eq!(code, "insufficient_funds");

    fixture.port.push_verify(Step::Value(VerifyResponse {
        is_valid: false,
        invalid_reason: Some("permit2_allowance_required".to_owned()),
        invalid_message: None,
        payer: None,
        extensions: None,
        extra: None,
    }));
    let (code, _) = required_error(begin(&fixture, Presented::Payload(payload("permit"))));
    assert_eq!(code, "permit2_allowance_required");

    let server = fixture.server.clone();
    let outcome = fixture.runtime.block_on(async move {
        let begin = server.begin("r", Presented::Payload(payload("ok"))).await;
        let Begin::Authorized(authorized) = begin else {
            panic!("expected authorized");
        };
        assert_eq!(authorized.requirements().amount.as_str(), "1000");
        let settlement = authorized.settle(None).await;
        assert!(matches!(settlement, Ok(Settlement::Settled(_))));
        server
            .begin("r", Presented::Payload(payload("abandon")))
            .await
    });
    let Begin::Authorized(authorized) = outcome else {
        panic!("expected authorized");
    };
    let calls = fixture.port.settle_calls.load(Ordering::SeqCst);
    authorized.abandon();
    assert_eq!(fixture.port.settle_calls.load(Ordering::SeqCst), calls);

    let server = fixture.server.clone();
    let authorized = fixture.runtime.block_on(async move {
        let begin = server.begin("r", Presented::Payload(payload("drop"))).await;
        let Begin::Authorized(authorized) = begin else {
            panic!("expected authorized");
        };
        authorized
    });
    let calls = fixture.port.settle_calls.load(Ordering::SeqCst);
    drop(authorized);
    assert_eq!(fixture.port.settle_calls.load(Ordering::SeqCst), calls);
}

fn authorized_begin(fixture: &Fixture, nonce: &str) -> Authorized {
    let server = fixture.server.clone();
    let payment = matched_payload(fixture, nonce);
    fixture.runtime.block_on(async move {
        let begin = server.begin("r", Presented::Payload(payment)).await;
        let Begin::Authorized(authorized) = begin else {
            panic!("expected authorized");
        };
        authorized
    })
}

#[test]
fn authorized_settle_none_charges_the_matched_maximum() {
    let fixture = make_fixture(route(PaymentFlow::Authorization));
    let authorized = authorized_begin(&fixture, "settle-maximum");
    let settlement = fixture
        .runtime
        .block_on(async move { authorized.settle(None).await })
        .unwrap();
    assert!(matches!(settlement, Settlement::Settled(_)));
    let requests = fixture.port.settle_requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].payment_requirements.amount.as_str(), "1000");
    assert_eq!(requests[0].payment_payload.accepted.amount.as_str(), "1000");
}

/// req: SCHEME-UPTO-016, SCHEME-UPTO-019, SCHEME-UPTO-EVM-091, SCHEME-UPTO-EVM-106, SCHEME-UPTO-EVM-115
#[test]
fn upto_settle_amount_reaches_the_facilitator_and_the_retry_reuses_it() {
    let fixture = fixture_with_mechanism(
        route(PaymentFlow::Authorization),
        ServerConfig::default(),
        Arc::new(FakeServer::upto().unwrap()),
    );
    fixture
        .port
        .push_settle(Step::Value(settle_failure(ErrorCode::SettlementPending)));
    let authorized = authorized_begin(&fixture, "settle-amount");
    let settlement = fixture
        .runtime
        .block_on(async move { authorized.settle(Some(Amount::from(250_u64))).await })
        .unwrap();
    assert!(matches!(settlement, Settlement::Settled(_)));
    let requests = fixture.port.settle_requests.lock().unwrap();
    assert_eq!(requests.len(), 2, "the pending answer is reconciled once");
    assert_eq!(
        requests[0], requests[1],
        "the retry reuses the same request"
    );
    for request in requests.iter() {
        assert_eq!(request.payment_requirements.amount.as_str(), "250");
        assert_eq!(request.payment_payload.accepted.amount.as_str(), "1000");
    }
}

/// req: SCHEME-UPTO-012, SCHEME-UPTO-013
#[test]
fn invalid_settle_amounts_error_before_any_facilitator_call() {
    let fixed = make_fixture(route(PaymentFlow::Authorization));
    let authorized = authorized_begin(&fixed, "fixed-amount");
    let error = fixed
        .runtime
        .block_on(async move { authorized.settle(Some(Amount::from(1_u64))).await })
        .unwrap_err();
    assert_eq!(error, SettleAmountError::NotUpTo);
    assert_eq!(fixed.port.settle_calls.load(Ordering::SeqCst), 0);

    let upto = fixture_with_mechanism(
        route(PaymentFlow::Authorization),
        ServerConfig::default(),
        Arc::new(FakeServer::upto().unwrap()),
    );
    let authorized = authorized_begin(&upto, "above-maximum");
    let requested: Amount = "01001".parse().unwrap();
    let requested_input = requested.clone();
    let error = upto
        .runtime
        .block_on(async move { authorized.settle(Some(requested_input)).await })
        .unwrap_err();
    assert_eq!(
        error,
        SettleAmountError::AboveMaximum {
            maximum: Amount::from(1000_u64),
            requested,
        }
    );
    assert_eq!(upto.port.settle_calls.load(Ordering::SeqCst), 0);
}

#[test]
fn claimant_keys_are_lowercase_hex_and_unique_per_request() {
    let fixture = make_fixture(route(PaymentFlow::Upfront));
    for nonce in ["first-key", "second-key"] {
        let outcome = begin(
            &fixture,
            Presented::Payload(matched_payload(&fixture, nonce)),
        );
        assert!(matches!(outcome, Begin::Settled(_)));
    }
    let keys = fixture.port.settle_keys.lock().unwrap();
    assert_eq!(keys.len(), 2);
    assert_ne!(keys[0], keys[1]);
    for key in keys.iter() {
        assert_eq!(key.len(), 32);
        assert!(
            key.bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        );
    }
}

#[test]
fn randomness_failure_is_a_fault_before_any_settlement_call() {
    let clock = Arc::new(ManualClock::new(START));
    let runtime = ManualRuntime::new(clock.clone());
    let port = Arc::new(Port::new(clock.clone()));
    let entropy: Arc<dyn Entropy> = Arc::new(FailingEntropy);
    let server = ResourceServer::builder(port.clone(), clock.clone(), clock.clone(), entropy)
        .mechanism(Arc::new(FakeServer::new().unwrap()))
        .route("r", route(PaymentFlow::Upfront))
        .build()
        .unwrap();
    let payment = runtime.block_on({
        let server = server.clone();
        async move {
            let required = server.payment_required("r").await.unwrap();
            let mut payment = payload("randomness");
            payment.accepted = required.accepts[0].clone();
            payment
        }
    });
    let supported_before = port.supported_calls.load(Ordering::SeqCst);
    let outcome =
        runtime.block_on(async move { server.begin("r", Presented::Payload(payment)).await });
    let Begin::Fault(fault) = outcome else {
        panic!("randomness failure must be a fault")
    };
    assert_eq!(fault.kind(), FaultKind::Randomness);
    assert_eq!(
        port.supported_calls.load(Ordering::SeqCst),
        supported_before,
        "the matched begin uses the warm cache and makes no port call"
    );
    assert_eq!(port.verify_calls.load(Ordering::SeqCst), 0);
    assert_eq!(port.settle_calls.load(Ordering::SeqCst), 0);
}

/// req: FAC-006
#[test]
fn upfront_never_verifies_and_maps_settlement_outcomes() {
    let fixture = make_fixture(route(PaymentFlow::Upfront));
    let outcome = begin(
        &fixture,
        Presented::Payload(matched_payload(&fixture, "upfront")),
    );
    assert!(matches!(outcome, Begin::Settled(_)));
    assert_eq!(fixture.port.verify_calls.load(Ordering::SeqCst), 0);

    fixture
        .port
        .push_settle(Step::Value(settle_failure(ErrorCode::InsufficientFunds)));
    let outcome = begin(
        &fixture,
        Presented::Payload(matched_payload(&fixture, "refused")),
    );
    let Begin::Refused {
        code, settlement, ..
    } = outcome
    else {
        panic!("expected refusal");
    };
    assert_eq!(code, "insufficient_funds");
    assert!(settlement.is_some());
}

#[test]
fn audit_evm_1_pending_is_reconciled_once_after_a_delay() {
    let config = ServerConfig {
        reconcile_delay: Duration::from_secs(7),
        ..ServerConfig::default()
    };
    let fixture = fixture_with_config(route(PaymentFlow::Upfront), config);
    fixture
        .port
        .push_settle(Step::Value(settle_failure(ErrorCode::SettlementPending)));
    fixture.port.push_settle(Step::Value(settle_success()));
    let outcome = begin(
        &fixture,
        Presented::Payload(matched_payload(&fixture, "retry")),
    );
    assert!(matches!(outcome, Begin::Settled(_)));
    assert_eq!(fixture.port.settle_calls.load(Ordering::SeqCst), 2);
    let times = fixture.port.settle_times.lock().unwrap();
    assert_eq!(times[1].saturating_since(times[0]), Duration::from_secs(7));
    drop(times);
    let keys = fixture.port.settle_keys.lock().unwrap();
    assert_eq!(keys[0], keys[1], "the reconcile reuses the claimant key");
    drop(keys);

    fixture
        .port
        .push_settle(Step::Value(settle_failure(ErrorCode::SettlementPending)));
    fixture
        .port
        .push_settle(Step::Value(settle_failure(ErrorCode::SettlementPending)));
    let outcome = begin(
        &fixture,
        Presented::Payload(matched_payload(&fixture, "pending")),
    );
    let Begin::Refused { code, .. } = outcome else {
        panic!("expected refusal");
    };
    assert_eq!(code, "settlement_pending");

    fixture.port.push_settle(Step::Fault(FaultKind::Network));
    fixture.port.push_settle(Step::Value(settle_success()));
    let outcome = begin(
        &fixture,
        Presented::Payload(matched_payload(&fixture, "fault-retry")),
    );
    assert!(matches!(outcome, Begin::Settled(_)));

    let before = fixture.port.settle_calls.load(Ordering::SeqCst);
    fixture
        .port
        .push_settle(Step::Value(settle_failure(ErrorCode::DuplicateSettlement)));
    let outcome = begin(
        &fixture,
        Presented::Payload(matched_payload(&fixture, "duplicate")),
    );
    assert!(matches!(outcome, Begin::Refused { .. }));
    assert_eq!(fixture.port.settle_calls.load(Ordering::SeqCst), before + 1);
}

#[test]
fn error_message_is_stripped_and_invalid_requirements_invalidate_cache() {
    let fixture = make_fixture(route(PaymentFlow::Upfront));
    let mut failure = settle_failure(ErrorCode::InvalidPaymentRequirements);
    failure.error_message = Some("operator diagnostic".to_owned());
    fixture.port.push_settle(Step::Value(failure));
    let before = fixture.port.supported_calls.load(Ordering::SeqCst);
    let outcome = begin(
        &fixture,
        Presented::Payload(matched_payload(&fixture, "invalidate")),
    );
    let Begin::Refused { settlement, .. } = outcome else {
        panic!("expected refusal");
    };
    assert_eq!(settlement.unwrap().error_message, None);
    assert!(
        fixture.port.supported_calls.load(Ordering::SeqCst) > before,
        "the next begin must refetch supported after invalidation"
    );
}

#[test]
fn cache_ttl_stale_failure_and_max_stale_are_enforced() {
    let config = ServerConfig {
        cache: CacheConfig {
            ttl: Duration::from_secs(5),
            max_stale: Duration::from_secs(20),
            wait: Duration::from_secs(3),
        },
        ..ServerConfig::default()
    };
    let fixture = fixture_with_config(route(PaymentFlow::Authorization), config);
    assert!(matches!(
        begin(&fixture, Presented::Missing),
        Begin::Required(_)
    ));
    assert_eq!(fixture.port.supported_calls.load(Ordering::SeqCst), 1);
    fixture.clock.advance(Duration::from_secs(4));
    assert!(matches!(
        begin(&fixture, Presented::Missing),
        Begin::Required(_)
    ));
    assert_eq!(fixture.port.supported_calls.load(Ordering::SeqCst), 1);

    fixture.clock.advance(Duration::from_secs(2));
    fixture.port.push_supported(Step::Fault(FaultKind::Network));
    assert!(matches!(
        begin(&fixture, Presented::Missing),
        Begin::Required(_)
    ));
    assert_eq!(fixture.port.supported_calls.load(Ordering::SeqCst), 2);

    fixture.clock.advance(Duration::from_secs(21));
    fixture.port.push_supported(Step::Fault(FaultKind::Network));
    assert!(matches!(
        begin(&fixture, Presented::Missing),
        Begin::Fault(_)
    ));
}

#[test]
fn audit_arch_8_supported_refresh_is_single_flight() {
    let fixture = make_fixture(route(PaymentFlow::Authorization));
    fixture.port.push_supported(Step::YieldValue(supported()));
    let outcomes = Arc::new(Mutex::new(0usize));
    for _ in 0..8 {
        let server = fixture.server.clone();
        let outcomes = outcomes.clone();
        fixture.runtime.spawn(Box::pin(async move {
            if matches!(
                server.begin("r", Presented::Missing).await,
                Begin::Required(_)
            ) {
                *outcomes.lock().unwrap() += 1;
            }
        }));
    }
    fixture.runtime.run_until_idle();
    assert_eq!(*outcomes.lock().unwrap(), 8);
    assert_eq!(fixture.port.supported_calls.load(Ordering::SeqCst), 1);
}

#[test]
fn stale_value_is_served_while_one_refresh_is_in_flight() {
    let config = ServerConfig {
        cache: CacheConfig {
            ttl: Duration::from_secs(5),
            max_stale: Duration::from_secs(20),
            wait: Duration::from_secs(3),
        },
        ..ServerConfig::default()
    };
    let fixture = fixture_with_config(route(PaymentFlow::Authorization), config);
    assert!(matches!(
        begin(&fixture, Presented::Missing),
        Begin::Required(_)
    ));
    fixture.clock.advance(Duration::from_secs(6));
    fixture.port.push_supported(Step::Hang);
    let server = fixture.server.clone();
    fixture.runtime.spawn(Box::pin(async move {
        let _ = server.begin("r", Presented::Missing).await;
    }));
    assert!(fixture.runtime.step());
    assert_eq!(fixture.port.supported_calls.load(Ordering::SeqCst), 2);
    assert!(matches!(
        begin(&fixture, Presented::Missing),
        Begin::Required(_)
    ));
}

#[test]
fn dropped_refreshing_future_does_not_wedge_the_cache() {
    use std::future::Future;
    use std::task::{Context, Poll, Waker};

    let fixture = make_fixture(route(PaymentFlow::Authorization));
    fixture.port.push_supported(Step::Hang);
    let server = fixture.server.clone();
    let mut future = Box::pin(async move { server.payment_required("r").await });
    let waker = Waker::noop().clone();
    let mut cx = Context::from_waker(&waker);
    assert!(matches!(future.as_mut().poll(&mut cx), Poll::Pending));
    drop(future);
    fixture.port.push_supported(Step::Value(supported()));
    let server = fixture.server.clone();
    let result = fixture
        .runtime
        .block_on(async move { server.payment_required("r").await });
    assert!(result.is_ok());
}

struct CountingServer {
    inner: FakeServer,
    finish: AtomicUsize,
}

impl ServerMechanism for CountingServer {
    fn scheme(&self) -> &Scheme {
        self.inner.scheme()
    }
    fn flows(&self) -> &FlowDeclaration {
        self.inner.flows()
    }
    fn parse_price(&self, price: &Price, network: &Network) -> Result<AssetAmount, PriceError> {
        self.inner.parse_price(price, network)
    }
    fn finish_requirements(
        &self,
        draft: PaymentRequirements,
        kind: &SupportedKind,
    ) -> Result<PaymentRequirements, RequirementsError> {
        self.finish.fetch_add(1, Ordering::SeqCst);
        self.inner.finish_requirements(draft, kind)
    }
}

#[test]
fn audit_layer_payment_required_is_built_once_per_supported_snapshot() {
    let clock = Arc::new(ManualClock::new(START));
    let runtime = ManualRuntime::new(clock.clone());
    let port = Arc::new(Port::new(clock.clone()));
    let mechanism = Arc::new(CountingServer {
        inner: FakeServer::new().unwrap(),
        finish: AtomicUsize::new(0),
    });
    let counting = mechanism.clone();
    let server = ResourceServer::builder(port.clone(), clock.clone(), clock.clone(), entropy())
        .mechanism(mechanism)
        .route("r", route(PaymentFlow::Authorization))
        .build()
        .unwrap();
    let server2 = server.clone();
    runtime.block_on(async move {
        server2.payment_required("r").await.unwrap();
        server2.payment_required("r").await.unwrap();
    });
    assert_eq!(counting.finish.load(Ordering::SeqCst), 1);
    server.invalidate();
    runtime.block_on(async move {
        server.payment_required("r").await.unwrap();
    });
    assert_eq!(counting.finish.load(Ordering::SeqCst), 2);
}

#[test]
fn matching_picks_the_matching_entry_and_ranks_the_longest_prefix() {
    let mut route = route(PaymentFlow::Authorization);
    let mut second = offer(PaymentFlow::Authorization);
    second.network = "fake:2".parse().unwrap();
    second.price = "2".parse().unwrap();
    route.offers.push(second);
    let fixture = make_fixture(route);

    let server = fixture.server.clone();
    let required = fixture
        .runtime
        .block_on(async move { server.payment_required("r").await })
        .unwrap();
    assert_eq!(required.accepts.len(), 1);
    assert_eq!(required.accepts[0].amount.as_str(), "1000");

    let mut supported_two = supported();
    supported_two.kinds.push(SupportedKind {
        x402_version: X402Version,
        scheme: scheme(),
        network: "fake:2".parse().unwrap(),
        extra: None,
    });
    fixture.port.push_supported(Step::Value(supported_two));
    fixture.server.invalidate();
    let server = fixture.server.clone();
    let required = fixture
        .runtime
        .block_on(async move { server.payment_required("r").await })
        .unwrap();
    assert_eq!(required.accepts.len(), 2);

    let mut payment = payload("second");
    payment.accepted = required.accepts[1].clone();
    let outcome = begin(&fixture, Presented::Payload(payment));
    let Begin::Authorized(authorized) = outcome else {
        panic!("expected authorized");
    };
    assert_eq!(authorized.requirements().amount.as_str(), "2000");
    authorized.abandon();

    let mut wrong_amount = payload("ranking");
    wrong_amount.accepted = required.accepts[0].clone();
    wrong_amount.accepted.amount = "999".parse().unwrap();
    let (code, _) = required_error(begin(&fixture, Presented::Payload(wrong_amount)));
    assert_eq!(code, "invalid_payment_requirements");
}

#[test]
fn verify_invalid_payment_requirements_invalidates_the_cache() {
    let fixture = make_fixture(route(PaymentFlow::Authorization));
    fixture.port.push_verify(Step::Value(VerifyResponse {
        is_valid: false,
        invalid_reason: Some("invalid_payment_requirements".to_owned()),
        invalid_message: None,
        payer: None,
        extensions: None,
        extra: None,
    }));
    let before = fixture.port.supported_calls.load(Ordering::SeqCst);
    let outcome = begin(&fixture, Presented::Payload(payload("verify-invalid")));
    assert!(matches!(outcome, Begin::Refused { .. }));
    assert!(fixture.port.supported_calls.load(Ordering::SeqCst) > before);
    assert_eq!(fixture.port.settle_calls.load(Ordering::SeqCst), 0);
}

#[test]
fn waiter_times_out_when_no_usable_supported_value_arrives() {
    let config = ServerConfig {
        cache: CacheConfig {
            ttl: Duration::from_secs(5),
            max_stale: Duration::from_secs(20),
            wait: Duration::from_secs(3),
        },
        ..ServerConfig::default()
    };
    let fixture = fixture_with_config(route(PaymentFlow::Authorization), config);
    fixture.port.push_supported(Step::Hang);
    let server = fixture.server.clone();
    fixture.runtime.spawn(Box::pin(async move {
        let _ = server.begin("r", Presented::Missing).await;
    }));
    assert!(fixture.runtime.step());
    let start = fixture.clock.now();
    assert!(matches!(
        begin(&fixture, Presented::Missing),
        Begin::Fault(_)
    ));
    assert_eq!(
        fixture.clock.now().saturating_since(start),
        Duration::from_secs(3)
    );
}

struct EnginePort {
    facilitator: Facilitator,
}

impl FacilitatorPort for EnginePort {
    fn verify<'a>(
        &'a self,
        request: &'a PaymentRequest,
    ) -> BoxFuture<'a, Result<VerifyResponse, Fault>> {
        Box::pin(async move { Ok(self.facilitator.verify(request).await.body) })
    }
    fn settle<'a>(
        &'a self,
        request: &'a PaymentRequest,
        claimant: &'a ClaimantKey,
    ) -> BoxFuture<'a, Result<SettleResponse, Fault>> {
        Box::pin(async move {
            let reply: Reply<_> = self
                .facilitator
                .settle(request.clone(), Some(claimant.clone()))
                .await;
            Ok(reply.body)
        })
    }
    fn supported(&self) -> BoxFuture<'_, Result<SupportedResponse, Fault>> {
        Box::pin(std::future::ready(Ok(self
            .facilitator
            .handle_supported()
            .body)))
    }
}

#[test]
fn real_facilitator_engine_shape_matches_the_port() {
    let clock = Arc::new(ManualClock::new(START));
    let runtime = ManualRuntime::new(clock.clone());
    let mechanism: Arc<dyn FacilitatorMechanism> = Arc::new(FakeMechanism::scripted(&[]).unwrap());
    let engine = FacilitatorBuilder::new(
        Runtime {
            clock: clock.clone(),
            sleeper: clock.clone(),
            spawn: runtime.clone(),
        },
        Arc::new(r402_core::ledger::MemoryLedger::new(8, clock.clone())),
    )
    .register([network().into()], mechanism)
    .build()
    .unwrap();
    let port: Arc<dyn FacilitatorPort> = Arc::new(EnginePort {
        facilitator: engine,
    });
    let server = ResourceServer::builder(port, clock.clone(), clock.clone(), entropy())
        .mechanism(Arc::new(FakeServer::new().unwrap()))
        .route("r", route(PaymentFlow::Upfront))
        .build()
        .unwrap();
    let outcome = runtime.block_on(async move {
        let required = server.payment_required("r").await.unwrap();
        let mut payment = payload("real");
        payment.accepted = required.accepts[0].clone();
        server.begin("r", Presented::Payload(payment)).await
    });
    assert!(matches!(outcome, Begin::Settled(_)));
}

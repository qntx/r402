//! The facilitator engine contract.

#![allow(
    unused_crate_dependencies,
    reason = "each test binary uses a subset of the dependencies"
)]
#![allow(
    clippy::tests_outside_test_module,
    reason = "requirement-linked test file"
)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::missing_assert_message,
    clippy::clone_on_ref_ptr,
    clippy::shadow_unrelated,
    clippy::items_after_statements,
    clippy::too_many_lines,
    clippy::significant_drop_tightening,
    reason = "test assertions"
)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use r402_core::BoxFuture;
use r402_core::amount::Amount;
use r402_core::error::{ErrorCode, Fault, FaultKind, Rejection};
use r402_core::ledger::MemoryLedger;
use r402_core::limits::{MAX_JSON_BYTES, MAX_JSON_DEPTH, MAX_KINDS};
use r402_core::mechanism::{FacilitatorMechanism, Verified, VerifyContext};
use r402_core::network::{Network, NetworkPattern};
use r402_core::scheme::Scheme;
use r402_core::settle::{Backoff, Spawn};
use r402_core::settlement::{ClaimantKey, Reservation, SettlementKey, SettlementLedger};
use r402_core::time::{Clock, UnixTime};
use r402_core::wire::{Object, PaymentRequest};
use r402_facilitator::{
    BuildError, Config, Facilitator, FacilitatorBuilder, Observer, Operation, Outcome, Runtime,
    Status, TooLarge,
};
use r402_testkit::fake::{ChainScript, FakeMechanism, NETWORK, ObserveStep, request};
use r402_testkit::runtime::ManualRuntime;
use r402_testkit::time::ManualClock;
use serde_json::Value;

const START: UnixTime = UnixTime::from_secs(1_000_000);

fn network(text: &str) -> Network {
    text.parse().unwrap()
}

fn pattern(text: &str) -> NetworkPattern {
    text.parse().unwrap()
}

const fn valid_until() -> UnixTime {
    START.saturating_add(Duration::from_secs(60))
}

fn payment(nonce: &str) -> PaymentRequest {
    request(nonce, valid_until()).unwrap()
}

fn bytes(request: &PaymentRequest) -> Vec<u8> {
    serde_json::to_vec(request).unwrap()
}

struct Fixture {
    executor: Arc<ManualRuntime>,
    ledger: Arc<MemoryLedger>,
    mechanism: Arc<FakeMechanism>,
    facilitator: Facilitator,
}

fn fixture(scripts: &[ChainScript]) -> Fixture {
    fixture_with_config(scripts, Config::default(), usize::MAX)
}

fn fixture_with_config(scripts: &[ChainScript], config: Config, ledger_capacity: usize) -> Fixture {
    let clock = Arc::new(ManualClock::new(START));
    let executor = ManualRuntime::new(Arc::clone(&clock));
    let runtime = Runtime {
        clock: clock.clone(),
        sleeper: clock.clone(),
        spawn: executor.clone(),
    };
    let ledger_clock: Arc<dyn Clock> = clock;
    let ledger = Arc::new(MemoryLedger::new(ledger_capacity, ledger_clock));
    let mechanism = Arc::new(FakeMechanism::scripted(scripts).unwrap());
    let dyn_mechanism: Arc<dyn FacilitatorMechanism> = mechanism.clone();
    let facilitator = FacilitatorBuilder::new(runtime, ledger.clone())
        .config(config)
        .register([pattern(NETWORK)], dyn_mechanism)
        .build()
        .unwrap();
    Fixture {
        executor,
        ledger,
        mechanism,
        facilitator,
    }
}

fn verify_bytes(
    fixture: &Fixture,
    body: Vec<u8>,
) -> r402_facilitator::Reply<r402_core::wire::VerifyResponse> {
    let facilitator = fixture.facilitator.clone();
    fixture
        .executor
        .block_on(async move { facilitator.handle_verify(Ok(&body), |_, _| Ok(())).await })
}

fn settle_bytes(
    fixture: &Fixture,
    body: Vec<u8>,
) -> r402_facilitator::Reply<r402_core::wire::SettleResponse> {
    let facilitator = fixture.facilitator.clone();
    fixture.executor.block_on(async move {
        facilitator
            .handle_settle(Ok(&body), &[], |_, _| Ok(()))
            .await
    })
}

fn verify(
    fixture: &Fixture,
    request: PaymentRequest,
) -> r402_facilitator::Reply<r402_core::wire::VerifyResponse> {
    let facilitator = fixture.facilitator.clone();
    fixture
        .executor
        .block_on(async move { facilitator.verify(&request).await })
}

fn settle(
    fixture: &Fixture,
    request: PaymentRequest,
) -> r402_facilitator::Reply<r402_core::wire::SettleResponse> {
    let facilitator = fixture.facilitator.clone();
    fixture
        .executor
        .block_on(async move { facilitator.settle(request, None).await })
}

fn settle_with(
    fixture: &Fixture,
    request: PaymentRequest,
    claimant: Option<ClaimantKey>,
) -> r402_facilitator::Reply<r402_core::wire::SettleResponse> {
    let facilitator = fixture.facilitator.clone();
    fixture
        .executor
        .block_on(async move { facilitator.settle(request, claimant).await })
}

#[derive(Clone, Copy)]
enum VerifyMode {
    Delegate,
    Reject,
    Fault,
    Hang,
    Payer(&'static str),
}

struct TestMechanism {
    inner: Arc<FakeMechanism>,
    verify_mode: VerifyMode,
    family: Option<NetworkPattern>,
    signers: Vec<String>,
    extra: Option<Object>,
}

impl TestMechanism {
    fn new() -> Self {
        Self {
            inner: Arc::new(FakeMechanism::scripted(&[]).unwrap()),
            verify_mode: VerifyMode::Delegate,
            family: None,
            signers: Vec::new(),
            extra: None,
        }
    }
}

impl FacilitatorMechanism for TestMechanism {
    fn scheme(&self) -> &Scheme {
        self.inner.scheme()
    }

    fn family(&self) -> &NetworkPattern {
        self.family.as_ref().unwrap_or_else(|| self.inner.family())
    }

    fn kind_extra(&self, network: &Network) -> Option<Object> {
        self.extra
            .clone()
            .or_else(|| self.inner.kind_extra(network))
    }

    fn signers(&self, network: &Network) -> Vec<String> {
        if self.signers.is_empty() {
            self.inner.signers(network)
        } else {
            self.signers.clone()
        }
    }

    fn verify<'a>(
        &'a self,
        request: &'a PaymentRequest,
        ctx: &'a VerifyContext,
    ) -> BoxFuture<'a, Result<Result<Verified, Rejection>, Fault>> {
        match self.verify_mode {
            VerifyMode::Delegate => self.inner.verify(request, ctx),
            VerifyMode::Reject => Box::pin(std::future::ready(Ok(Err(Rejection::new(
                &ErrorCode::InvalidPayload,
            ))))),
            VerifyMode::Fault => Box::pin(std::future::ready(Err(Fault::bare(FaultKind::Network)))),
            VerifyMode::Hang => Box::pin(std::future::pending()),
            VerifyMode::Payer(payer) => Box::pin(std::future::ready(Ok(Ok(Verified {
                payer: Some(payer.to_owned()),
            })))),
        }
    }

    fn settlement(&self) -> &dyn r402_core::settlement::Settlement {
        self.inner.settlement()
    }
}

fn builder() -> (Runtime, Arc<MemoryLedger>, Arc<ManualRuntime>) {
    let clock = Arc::new(ManualClock::new(START));
    let executor = ManualRuntime::new(Arc::clone(&clock));
    let ledger_clock: Arc<dyn Clock> = clock.clone();
    (
        Runtime {
            clock: clock.clone(),
            sleeper: clock,
            spawn: executor.clone(),
        },
        Arc::new(MemoryLedger::new(16, ledger_clock)),
        executor,
    )
}

#[test]
fn registry_rejects_duplicate_registrations_including_the_same_arc() {
    let (runtime, ledger, _) = builder();
    let one: Arc<dyn FacilitatorMechanism> = Arc::new(FakeMechanism::scripted(&[]).unwrap());
    let two: Arc<dyn FacilitatorMechanism> = Arc::new(FakeMechanism::scripted(&[]).unwrap());
    let patterns = [pattern(NETWORK)];
    let duplicate = FacilitatorBuilder::new(runtime.clone(), ledger.clone())
        .register(patterns.clone(), one.clone())
        .register(patterns.clone(), two)
        .build();
    assert!(matches!(duplicate, Err(BuildError::Duplicate { .. })));
    let same = FacilitatorBuilder::new(runtime, ledger)
        .register(patterns.clone(), one.clone())
        .register(patterns, one)
        .build();
    assert!(matches!(same, Err(BuildError::Duplicate { .. })));
}

#[test]
fn registry_lookup_prefers_exact_over_wildcard() {
    let (runtime, ledger, _) = builder();
    let mut exact_inner = TestMechanism::new();
    exact_inner.verify_mode = VerifyMode::Payer("exact-payer");
    let mut wildcard_inner = TestMechanism::new();
    wildcard_inner.verify_mode = VerifyMode::Payer("wildcard-payer");
    let exact: Arc<dyn FacilitatorMechanism> = Arc::new(exact_inner);
    let wildcard: Arc<dyn FacilitatorMechanism> = Arc::new(wildcard_inner);
    let facilitator = FacilitatorBuilder::new(runtime, ledger)
        .register([pattern(NETWORK)], exact)
        .register([pattern("fake:*")], wildcard)
        .build()
        .unwrap();
    let clock = Arc::new(ManualClock::new(START));
    let executor = ManualRuntime::new(clock);
    let exact_request = payment("exact");
    let mut wildcard_request = payment("wild");
    wildcard_request.payment_requirements.network = network("fake:2");
    wildcard_request.payment_payload.accepted.network = network("fake:2");
    let replies = executor.block_on(async move {
        let exact_reply = facilitator.verify(&exact_request).await;
        let wildcard_reply = facilitator.verify(&wildcard_request).await;
        (exact_reply, wildcard_reply)
    });
    assert_eq!(replies.0.body.payer.as_deref(), Some("exact-payer"));
    assert_eq!(replies.1.body.payer.as_deref(), Some("wildcard-payer"));
}

/// req: FAC-022
#[test]
fn supported_omits_wildcards_groups_signers_and_sorts_extensions() {
    let (runtime, ledger, _) = builder();
    let mut first = TestMechanism::new();
    first.signers = vec!["z".to_owned(), "a".to_owned(), "a".to_owned()];
    first.family = Some(pattern("fake:*"));
    let mut second = TestMechanism::new();
    second.signers = vec!["m".to_owned(), "a".to_owned()];
    second.family = Some(pattern("fake:*"));
    let first: Arc<dyn FacilitatorMechanism> = Arc::new(first);
    let second: Arc<dyn FacilitatorMechanism> = Arc::new(second);
    let facilitator = FacilitatorBuilder::new(runtime, ledger)
        .register([pattern(NETWORK)], first)
        .register([pattern("fake:2")], second)
        .register([pattern("fake:*")], Arc::new(TestMechanism::new()))
        .extension("z-extension")
        .extension("a-extension")
        .extension("a-extension")
        .build()
        .unwrap();
    let reply = facilitator.handle_supported();
    assert_eq!(reply.status, Status::Ok);
    assert_eq!(reply.body.kinds.len(), 2);
    assert!(
        reply
            .body
            .kinds
            .iter()
            .all(|kind| kind.network.as_str() != "fake:*")
    );
    assert_eq!(
        reply.body.extensions,
        vec!["a-extension".to_owned(), "z-extension".to_owned()]
    );
    let signers = reply.body.signers.get(&pattern("fake:*")).unwrap();
    assert_eq!(
        signers,
        &vec!["a".to_owned(), "m".to_owned(), "z".to_owned()]
    );
}

#[test]
fn builder_rejects_empty_zero_and_too_many_registries() {
    let (runtime, ledger, _) = builder();
    assert!(matches!(
        FacilitatorBuilder::new(runtime.clone(), ledger.clone()).build(),
        Err(BuildError::Empty)
    ));
    let wildcard_only = FacilitatorBuilder::new(runtime.clone(), ledger.clone())
        .register([pattern("fake:*")], Arc::new(TestMechanism::new()))
        .build();
    assert!(matches!(wildcard_only, Err(BuildError::Empty)));
    let zero_limit = Config {
        max_in_flight: 0,
        ..Config::default()
    };
    let zero = FacilitatorBuilder::new(runtime.clone(), ledger.clone())
        .config(zero_limit)
        .register([pattern(NETWORK)], Arc::new(TestMechanism::new()))
        .build();
    assert!(matches!(zero, Err(BuildError::ZeroLimit)));
    let zero_timeout = Config {
        verify_timeout: Duration::ZERO,
        ..Config::default()
    };
    let timeout = FacilitatorBuilder::new(runtime.clone(), ledger.clone())
        .config(zero_timeout)
        .register([pattern(NETWORK)], Arc::new(TestMechanism::new()))
        .build();
    assert!(matches!(timeout, Err(BuildError::ZeroTimeout)));
    let many = (0..=MAX_KINDS)
        .map(|index| pattern(&format!("fake:n{index}")))
        .collect::<Vec<_>>();
    let too_many = FacilitatorBuilder::new(runtime, ledger)
        .register(many, Arc::new(TestMechanism::new()))
        .build();
    assert!(matches!(too_many, Err(BuildError::TooManyKinds)));
}

/// req: FAC-004
#[test]
fn valid_verify_returns_200_valid_and_payer() {
    let fixture = fixture(&[]);
    let reply = verify(&fixture, payment("valid"));
    assert_eq!(reply.status, Status::Ok);
    assert_eq!(reply.outcome, Outcome::Accepted);
    assert!(reply.body.is_valid);
    assert_eq!(reply.body.payer.as_deref(), Some(r402_testkit::fake::PAYER));
}

#[test]
fn too_large_is_413_before_any_parsing() {
    let fixture = fixture(&[]);
    let mut body = vec![b'{'; MAX_JSON_BYTES + 1];
    body[MAX_JSON_BYTES] = b' ';
    let verify = verify_bytes(&fixture, body.clone());
    let settle = settle_bytes(&fixture, body);
    assert_eq!(verify.status, Status::PayloadTooLarge);
    assert_eq!(settle.status, Status::PayloadTooLarge);
    assert_eq!(
        verify.body.invalid_reason.as_deref(),
        Some("invalid_payload")
    );
    assert_eq!(settle.body.error_reason.as_deref(), Some("invalid_payload"));
    assert_eq!(verify.outcome, Outcome::Malformed);
    assert_eq!(settle.outcome, Outcome::Malformed);
}

#[test]
fn transport_too_large_is_413() {
    let fixture = fixture(&[]);
    let facilitator = fixture.facilitator.clone();
    let (verify, settle) = fixture.executor.block_on(async move {
        (
            facilitator
                .handle_verify(Err(TooLarge), |_, _| Ok(()))
                .await,
            facilitator
                .handle_settle(Err(TooLarge), &[], |_, _| Ok(()))
                .await,
        )
    });
    assert_eq!(verify.status, Status::PayloadTooLarge);
    assert_eq!(settle.status, Status::PayloadTooLarge);
}

#[test]
fn malformed_json_is_400_invalid_payload() {
    let fixture = fixture(&[]);
    let reply = verify_bytes(&fixture, b"{".to_vec());
    assert_eq!(reply.status, Status::BadRequest);
    assert_eq!(
        reply.body.invalid_reason.as_deref(),
        Some("invalid_payload")
    );
    let reply = settle_bytes(&fixture, b"{".to_vec());
    assert_eq!(reply.status, Status::BadRequest);
    assert_eq!(reply.body.error_reason.as_deref(), Some("invalid_payload"));
}

#[test]
fn malformed_requirements_are_400_invalid_payment_requirements() {
    let fixture = fixture(&[]);
    let mut value: Value = serde_json::from_slice(&bytes(&payment("badreq"))).unwrap();
    value["paymentRequirements"]["maxTimeoutSeconds"] = Value::from(0);
    let body = serde_json::to_vec(&value).unwrap();
    let verify = verify_bytes(&fixture, body.clone());
    let settle = settle_bytes(&fixture, body);
    assert_eq!(verify.status, Status::BadRequest);
    assert_eq!(settle.status, Status::BadRequest);
    assert_eq!(
        verify.body.invalid_reason.as_deref(),
        Some("invalid_payment_requirements")
    );
    assert_eq!(
        settle.body.error_reason.as_deref(),
        Some("invalid_payment_requirements")
    );
}

#[test]
fn wrong_x402_version_is_a_200_rejection() {
    let fixture = fixture(&[]);
    let mut value: Value = serde_json::from_slice(&bytes(&payment("version"))).unwrap();
    value["x402Version"] = Value::from(1);
    let body = serde_json::to_vec(&value).unwrap();
    let verify = verify_bytes(&fixture, body.clone());
    let settle = settle_bytes(&fixture, body);
    assert_eq!(verify.status, Status::Ok);
    assert_eq!(settle.status, Status::Ok);
    assert_eq!(
        verify.body.invalid_reason.as_deref(),
        Some("invalid_x402_version")
    );
    assert_eq!(
        settle.body.error_reason.as_deref(),
        Some("invalid_x402_version")
    );
}

#[test]
fn deep_json_is_400() {
    let fixture = fixture(&[]);
    let depth = MAX_JSON_DEPTH + 1;
    let body = format!("{}0{}", "[".repeat(depth), "]".repeat(depth)).into_bytes();
    let reply = verify_bytes(&fixture, body);
    assert_eq!(reply.status, Status::BadRequest);
    assert_eq!(
        reply.body.invalid_reason.as_deref(),
        Some("invalid_payload")
    );
}

#[test]
fn shutdown_rejects_new_verify_and_settle_with_503() {
    let fixture = fixture(&[]);
    let facilitator = fixture.facilitator.clone();
    fixture.executor.block_on(async move {
        facilitator.shutdown(Duration::ZERO).await;
    });
    let verify = verify(&fixture, payment("shut-v"));
    let settle = settle(&fixture, payment("shut-s"));
    assert_eq!(verify.status, Status::ServiceUnavailable);
    assert_eq!(settle.status, Status::ServiceUnavailable);
    assert_eq!(verify.outcome, Outcome::Unavailable);
    assert_eq!(settle.outcome, Outcome::Unavailable);
    assert_eq!(
        verify.body.invalid_reason.as_deref(),
        Some("unexpected_verify_error")
    );
    assert_eq!(
        settle.body.error_reason.as_deref(),
        Some("unexpected_settle_error")
    );
}

#[test]
fn unknown_scheme_and_unserved_network_are_200_rejections() {
    let fixture = fixture(&[]);
    let mut unknown = payment("unknown");
    unknown.payment_requirements.scheme = "other".parse().unwrap();
    unknown.payment_payload.accepted.scheme = "other".parse().unwrap();
    let reply = verify(&fixture, unknown);
    assert_eq!(reply.status, Status::Ok);
    assert_eq!(
        reply.body.invalid_reason.as_deref(),
        Some("unsupported_scheme")
    );

    let mut unserved = payment("unserved");
    unserved.payment_requirements.network = network("fake:2");
    unserved.payment_payload.accepted.network = network("fake:2");
    let reply = verify(&fixture, unserved);
    assert_eq!(reply.status, Status::Ok);
    assert_eq!(
        reply.body.invalid_reason.as_deref(),
        Some("invalid_network")
    );
}

#[test]
fn accepted_mismatches_are_rejected_before_the_mechanism() {
    let fixture = fixture(&[]);
    fn mutate_asset(r: &mut PaymentRequest) {
        r.payment_payload.accepted.asset = "OTHER".to_owned();
    }
    fn mutate_pay_to(r: &mut PaymentRequest) {
        r.payment_payload.accepted.pay_to = "other".to_owned();
    }
    fn mutate_network(r: &mut PaymentRequest) {
        r.payment_payload.accepted.network = network("fake:2");
    }
    for mutate in [mutate_asset, mutate_pay_to, mutate_network] {
        let mut request = payment("mismatch");
        mutate(&mut request);
        let verify = verify(&fixture, request.clone());
        let settle = settle(&fixture, request);
        assert_eq!(verify.status, Status::Ok);
        assert_eq!(settle.status, Status::Ok);
        assert!(!verify.body.is_valid);
        assert!(!settle.body.success);
    }
    let mut scheme = payment("scheme-mismatch");
    scheme.payment_payload.accepted.scheme = "other".parse().unwrap();
    let reply = verify(&fixture, scheme);
    assert_eq!(
        reply.body.invalid_reason.as_deref(),
        Some("unsupported_scheme")
    );
}

/// req: FAC-011
#[test]
fn verify_rejects_an_amount_mismatch() {
    let fixture = fixture(&[]);
    let mut request = payment("amount-verify");
    request.payment_payload.accepted.amount = "999".parse().unwrap();
    let reply = verify(&fixture, request);
    assert_eq!(reply.status, Status::Ok);
    assert!(!reply.body.is_valid);
    assert_eq!(
        reply.body.invalid_reason.as_deref(),
        Some("invalid_payment_requirements")
    );
}

/// req: FAC-012
#[test]
fn settle_owns_the_amount_check_and_does_not_reject_amount_mismatch() {
    let fixture = fixture(&[]);
    let mut request = payment("amount-settle");
    request.payment_payload.accepted.amount = "999".parse().unwrap();
    let reply = settle(&fixture, request);
    assert_eq!(reply.status, Status::Ok);
    assert!(
        reply.body.success,
        "settle amount mismatch must not be an engine rejection"
    );
    assert_eq!(
        fixture.mechanism.prepared("amount-settle"),
        1,
        "the differing settle amount reached the mechanism"
    );
}

#[test]
fn zero_settle_amount_reaches_no_charge_without_an_engine_special_case() {
    let fixture = fixture(&[]);
    let mut request = payment("zero-settle");
    request.payment_requirements.amount = Amount::from(0_u64);
    let reply = settle(&fixture, request);
    assert_eq!(reply.status, Status::Ok);
    assert!(reply.body.success, "{:?}", reply.body);
    assert_eq!(reply.body.transaction, "", "no transaction is sent");
    assert_eq!(reply.body.amount, Some(Amount::from(0_u64)));
    assert_eq!(reply.body.payer.as_deref(), Some(r402_testkit::fake::PAYER));
    assert_eq!(fixture.mechanism.prepared("zero-settle"), 0);
    assert_eq!(fixture.mechanism.landed("zero-settle"), 0);
}

#[test]
fn verify_rejection_is_200_with_the_mechanism_code() {
    let (runtime, ledger, _) = builder();
    let mut mechanism = TestMechanism::new();
    mechanism.verify_mode = VerifyMode::Reject;
    let facilitator = FacilitatorBuilder::new(runtime, ledger)
        .register([pattern(NETWORK)], Arc::new(mechanism))
        .build()
        .unwrap();
    let clock = Arc::new(ManualClock::new(START));
    let executor = ManualRuntime::new(clock);
    let request = payment("reject-v");
    let reply = executor.block_on(async move { facilitator.verify(&request).await });
    assert_eq!(reply.status, Status::Ok);
    assert_eq!(reply.outcome, Outcome::Rejected);
    assert_eq!(
        reply.body.invalid_reason.as_deref(),
        Some("invalid_payload")
    );
}

#[test]
fn verify_fault_and_timeout_are_500_without_diagnostics() {
    for (mode, timeout) in [
        (VerifyMode::Fault, Duration::from_secs(10)),
        (VerifyMode::Hang, Duration::from_secs(1)),
    ] {
        let (runtime, ledger, executor) = builder();
        let mut mechanism = TestMechanism::new();
        mechanism.verify_mode = mode;
        let config = Config {
            verify_timeout: timeout,
            ..Config::default()
        };
        let facilitator = FacilitatorBuilder::new(runtime, ledger)
            .config(config)
            .register([pattern(NETWORK)], Arc::new(mechanism))
            .build()
            .unwrap();
        let request = payment("verify-fault");
        let reply = executor.block_on(async move { facilitator.verify(&request).await });
        assert_eq!(reply.status, Status::InternalError);
        assert!(matches!(reply.outcome, Outcome::Fault(_)));
        assert_eq!(
            reply.body.invalid_reason.as_deref(),
            Some("unexpected_verify_error")
        );
        assert_eq!(reply.body.invalid_message, None);
    }
}

/// req: FAC-005
#[test]
fn verify_never_prepares_submits_or_touches_the_ledger() {
    let fixture = fixture(&[]);
    let request = payment("readonly");
    let reply = verify(&fixture, request);
    assert!(reply.body.is_valid);
    assert_eq!(fixture.mechanism.prepared("readonly"), 0);
    let ledger = fixture.ledger.clone();
    fixture.executor.block_on(async move {
        let key = SettlementKey::new("fake:readonly");
        let reservation = ledger
            .reserve(&key, None, Duration::from_secs(60))
            .await
            .unwrap();
        assert!(matches!(reservation, Reservation::Acquired(_)));
    });
}

#[test]
fn handle_settle_accepts_none_or_one_valid_claimant_key() {
    let fixture = fixture(&[]);
    let request = payment("valid-key");
    let body = bytes(&request);
    let key = ClaimantKey::new("caller-a").unwrap();
    let facilitator = fixture.facilitator.clone();
    let reply = fixture.executor.block_on(async move {
        facilitator
            .handle_settle(Ok(&body), &[key.as_str().as_bytes()], |_, _| Ok(()))
            .await
    });
    assert_eq!(reply.status, Status::Ok);
    assert!(reply.body.success);

    let reply = settle(&fixture, payment("keyless"));
    assert_eq!(reply.status, Status::Ok);
    assert!(reply.body.success);
}

#[test]
fn handle_settle_rejects_a_malformed_key_before_reserving() {
    let fixture = fixture(&[]);
    let body = bytes(&payment("malformed-key"));
    let facilitator = fixture.facilitator.clone();
    let reply = fixture.executor.block_on(async move {
        facilitator
            .handle_settle(Ok(&body), &[b"not visible ascii"], |_, _| Ok(()))
            .await
    });
    assert_eq!(reply.status, Status::BadRequest);
    assert_eq!(reply.outcome, Outcome::Malformed);
    assert_eq!(reply.body.error_reason.as_deref(), Some("invalid_payload"));
    let ledger = fixture.ledger.clone();
    fixture.executor.block_on(async move {
        let key = SettlementKey::new("fake:malformed-key");
        let reservation = ledger
            .reserve(&key, None, Duration::from_secs(60))
            .await
            .unwrap();
        assert!(matches!(reservation, Reservation::Acquired(_)));
    });
}

#[test]
fn handle_settle_rejects_repeated_keys_before_reserving() {
    let fixture = fixture(&[]);
    let body = bytes(&payment("repeated-key"));
    let facilitator = fixture.facilitator.clone();
    let reply = fixture.executor.block_on(async move {
        facilitator
            .handle_settle(Ok(&body), &[b"one", b"two"], |_, _| Ok(()))
            .await
    });
    assert_eq!(reply.status, Status::BadRequest);
    assert_eq!(reply.outcome, Outcome::Malformed);
    assert_eq!(reply.body.error_reason.as_deref(), Some("invalid_payload"));
    let ledger = fixture.ledger.clone();
    fixture.executor.block_on(async move {
        let key = SettlementKey::new("fake:repeated-key");
        let reservation = ledger
            .reserve(&key, None, Duration::from_secs(60))
            .await
            .unwrap();
        assert!(matches!(reservation, Reservation::Acquired(_)));
    });
}

/// req: SCHEME-EXACT-025
#[test]
fn typed_settle_passes_the_claimant_to_the_engine() {
    let fixture = fixture(&[]);
    let claimant = ClaimantKey::new("caller-a").unwrap();
    let other = ClaimantKey::new("caller-b").unwrap();
    let first = settle_with(&fixture, payment("claimed"), Some(claimant.clone()));
    assert!(first.body.success);
    let claimant = settle_with(&fixture, payment("claimed"), Some(claimant));
    assert!(claimant.body.success);
    let foreign = settle_with(&fixture, payment("claimed"), Some(other));
    assert!(!foreign.body.success);
    assert_eq!(
        foreign.body.error_reason.as_deref(),
        Some("duplicate_settlement")
    );
    assert_eq!(foreign.body.transaction, first.body.transaction);
    assert_eq!(fixture.mechanism.landed("claimed"), 1);
}

#[test]
fn settle_success_is_200_with_the_core_response() {
    let fixture = fixture(&[]);
    let reply = settle(&fixture, payment("success"));
    assert_eq!(reply.status, Status::Ok);
    assert_eq!(reply.outcome, Outcome::Accepted);
    assert!(reply.body.success);
    assert_eq!(reply.body.transaction, "tx-success-1");
}

#[test]
fn settle_pending_is_200_with_pending_outcome() {
    let config = Config {
        settle_timeout: Duration::from_secs(1),
        backoff: Backoff {
            initial: Duration::from_secs(2),
            max: Duration::from_secs(2),
        },
        ..Config::default()
    };
    let fixture = fixture_with_config(
        &[ChainScript::send(&[ObserveStep::NotYet])],
        config,
        usize::MAX,
    );
    let reply = settle(&fixture, payment("0"));
    assert_eq!(reply.status, Status::Ok);
    assert_eq!(reply.outcome, Outcome::Pending);
    assert!(!reply.body.success);
    assert_eq!(
        reply.body.error_reason.as_deref(),
        Some("settlement_pending")
    );
    assert_ne!(reply.body.transaction, "");
}

#[test]
fn settle_mechanism_rejection_is_200_rejected() {
    let fixture = fixture(&[ChainScript {
        prepare: r402_testkit::fake::PrepareStep::Reject,
        submit: vec![],
        observe: vec![],
    }]);
    let reply = settle(&fixture, payment("0"));
    assert_eq!(reply.status, Status::Ok);
    assert_eq!(reply.outcome, Outcome::Rejected);
    assert!(!reply.body.success);
    assert_eq!(
        reply.body.error_reason.as_deref(),
        Some("insufficient_funds")
    );
    assert_eq!(reply.body.transaction, "");
}

#[test]
fn settle_fault_is_500_without_diagnostics() {
    let fixture = fixture(&[ChainScript {
        prepare: r402_testkit::fake::PrepareStep::Fault,
        submit: vec![],
        observe: vec![],
    }]);
    let reply = settle(&fixture, payment("0"));
    assert_eq!(reply.status, Status::InternalError);
    assert_eq!(reply.outcome, Outcome::Fault(FaultKind::Network));
    assert_eq!(
        reply.body.error_reason.as_deref(),
        Some("unexpected_settle_error")
    );
    assert_eq!(reply.body.error_message, None);
}

#[test]
fn overload_is_503_and_nothing_is_reserved_for_the_rejected_call() {
    let config = Config {
        max_in_flight: 1,
        ..Config::default()
    };
    let fixture = fixture_with_config(
        &[ChainScript::send(&[ObserveStep::Hang])],
        config,
        usize::MAX,
    );
    let facilitator = fixture.facilitator.clone();
    fixture.executor.spawn(Box::pin(async move {
        let _ = facilitator.settle(payment("0"), None).await;
    }));
    for _ in 0..5 {
        fixture.executor.step();
    }
    let reply = settle(&fixture, payment("other"));
    assert_eq!(reply.status, Status::ServiceUnavailable);
    assert_eq!(reply.outcome, Outcome::Unavailable);
    assert_eq!(
        reply.body.error_reason.as_deref(),
        Some("unexpected_settle_error")
    );
    assert_eq!(
        reply.body.error_message.as_deref(),
        Some("facilitator overloaded")
    );
    assert_eq!(fixture.mechanism.prepared("other"), 0);
    let ledger = fixture.ledger.clone();
    fixture.executor.block_on(async move {
        let key = SettlementKey::new("fake:other");
        let reservation = ledger
            .reserve(&key, None, Duration::from_secs(60))
            .await
            .unwrap();
        assert!(matches!(reservation, Reservation::Acquired(_)));
    });
}

#[test]
fn shutdown_waits_for_a_finishing_settlement_and_reports_empty() {
    let fixture = fixture(&[ChainScript::send(&[
        ObserveStep::NotYet,
        ObserveStep::Confirmed,
    ])]);
    let facilitator = fixture.facilitator.clone();
    fixture.executor.spawn(Box::pin(async move {
        let _ = facilitator.settle(payment("0"), None).await;
    }));
    let report = fixture
        .executor
        .block_on(async move { fixture.facilitator.shutdown(Duration::from_secs(30)).await });
    assert_eq!(report.pending, Vec::new());
}

#[test]
fn shutdown_reports_a_still_running_settlement_key_after_grace() {
    let fixture = fixture(&[ChainScript::send(&[ObserveStep::Hang])]);
    let facilitator = fixture.facilitator.clone();
    fixture.executor.spawn(Box::pin(async move {
        let _ = facilitator.settle(payment("0"), None).await;
    }));
    for _ in 0..5 {
        fixture.executor.step();
    }
    let report = fixture
        .executor
        .block_on(async move { fixture.facilitator.shutdown(Duration::from_secs(1)).await });
    assert_eq!(report.pending, vec![SettlementKey::new("fake:0")]);
}

type FinishedEvents = Mutex<Vec<(Operation, Option<Scheme>, Option<NetworkPattern>, Outcome)>>;

#[derive(Default)]
struct Events {
    started: Mutex<Vec<Operation>>,
    finished: FinishedEvents,
}

impl Observer for Events {
    fn started(&self, operation: Operation) {
        self.started.lock().unwrap().push(operation);
    }

    fn finished(&self, event: &r402_facilitator::Finished<'_>) {
        self.finished.lock().unwrap().push((
            event.operation,
            event.scheme.cloned(),
            event.network.cloned(),
            event.outcome,
        ));
    }
}

fn events() -> (Arc<Events>, Arc<dyn Observer>) {
    let events = Arc::new(Events::default());
    let observer: Arc<dyn Observer> = events.clone();
    (events, observer)
}

fn fake_scheme() -> Scheme {
    "fake".parse().unwrap()
}

fn exact_network() -> NetworkPattern {
    pattern(NETWORK)
}

fn observed_fixture(
    scripts: &[ChainScript],
    observer: Arc<dyn Observer>,
) -> (Fixture, Arc<ManualRuntime>) {
    let clock = Arc::new(ManualClock::new(START));
    let executor = ManualRuntime::new(Arc::clone(&clock));
    let runtime = Runtime {
        clock: clock.clone(),
        sleeper: clock.clone(),
        spawn: executor.clone(),
    };
    let ledger_clock: Arc<dyn Clock> = clock;
    let ledger = Arc::new(MemoryLedger::new(usize::MAX, ledger_clock));
    let mechanism = Arc::new(FakeMechanism::scripted(scripts).unwrap());
    let dyn_mechanism: Arc<dyn FacilitatorMechanism> = mechanism.clone();
    let facilitator = FacilitatorBuilder::new(runtime, ledger.clone())
        .observer(observer)
        .register([pattern(NETWORK)], dyn_mechanism)
        .build()
        .unwrap();
    let owned = executor.clone();
    (
        Fixture {
            executor,
            ledger,
            mechanism,
            facilitator,
        },
        owned,
    )
}

#[test]
fn observer_reports_the_exact_finished_fields() {
    use r402_facilitator::Denial;

    let (events, observer) = events();
    let (fixture, _) = observed_fixture(
        &[
            ChainScript::confirmed(),
            ChainScript {
                prepare: r402_testkit::fake::PrepareStep::Reject,
                submit: vec![],
                observe: vec![],
            },
            ChainScript {
                prepare: r402_testkit::fake::PrepareStep::Fault,
                submit: vec![],
                observe: vec![],
            },
        ],
        observer.clone(),
    );
    let facilitator = fixture.facilitator.clone();
    fixture.executor.block_on(async move {
        facilitator.handle_verify(Ok(b"{"), |_, _| Ok(())).await;
        let mut unknown = payment("obs-unknown");
        unknown.payment_requirements.scheme = "other".parse().unwrap();
        unknown.payment_payload.accepted.scheme = "other".parse().unwrap();
        facilitator.verify(&unknown).await;
        let mut unserved = payment("obs-unserved");
        unserved.payment_requirements.network = network("fake:2");
        unserved.payment_payload.accepted.network = network("fake:2");
        facilitator.verify(&unserved).await;
        facilitator.verify(&payment("obs-ok")).await;
        let mut mismatch = payment("obs-mismatch");
        mismatch.payment_payload.accepted.amount = "999".parse().unwrap();
        facilitator.verify(&mismatch).await;
        facilitator
            .handle_verify(Ok(&bytes(&payment("obs-denied"))), |_, _| {
                Err(Denial::Forbidden("forbidden_network"))
            })
            .await;
        facilitator.settle(payment("0"), None).await;
        facilitator.settle(payment("1"), None).await;
        facilitator.settle(payment("2"), None).await;
        assert_eq!(facilitator.handle_supported().outcome, Outcome::Accepted);
        facilitator.shutdown(Duration::ZERO).await;
        facilitator.verify(&payment("obs-shutdown")).await;
    });

    // Fault and pending need their own facilitators.
    {
        let (runtime, ledger, executor) = builder();
        let mut mechanism = TestMechanism::new();
        mechanism.verify_mode = VerifyMode::Fault;
        let facilitator = FacilitatorBuilder::new(runtime, ledger)
            .observer(observer.clone())
            .register([pattern(NETWORK)], Arc::new(mechanism))
            .build()
            .unwrap();
        let request = payment("obs-fault");
        executor.block_on(async move { facilitator.verify(&request).await });
    }
    let pending_config = Config {
        settle_timeout: Duration::from_secs(1),
        backoff: Backoff {
            initial: Duration::from_secs(2),
            max: Duration::from_secs(2),
        },
        ..Config::default()
    };
    let clock = Arc::new(ManualClock::new(START));
    let executor = ManualRuntime::new(Arc::clone(&clock));
    let runtime = Runtime {
        clock: clock.clone(),
        sleeper: clock.clone(),
        spawn: executor.clone(),
    };
    let ledger_clock: Arc<dyn Clock> = clock;
    let ledger = Arc::new(MemoryLedger::new(usize::MAX, ledger_clock));
    let mechanism: Arc<dyn FacilitatorMechanism> =
        Arc::new(FakeMechanism::scripted(&[ChainScript::send(&[ObserveStep::NotYet])]).unwrap());
    let pending_facilitator = FacilitatorBuilder::new(runtime, ledger)
        .config(pending_config)
        .observer(observer)
        .register([pattern(NETWORK)], mechanism)
        .build()
        .unwrap();
    executor.block_on(async move { pending_facilitator.settle(payment("0"), None).await });

    let some_scheme = Some(fake_scheme());
    let some_network = Some(exact_network());
    assert_eq!(
        *events.finished.lock().unwrap(),
        vec![
            (Operation::Verify, None, None, Outcome::Malformed),
            (Operation::Verify, None, None, Outcome::Rejected),
            (
                Operation::Verify,
                some_scheme.clone(),
                None,
                Outcome::Rejected
            ),
            (
                Operation::Verify,
                some_scheme.clone(),
                some_network.clone(),
                Outcome::Accepted
            ),
            (
                Operation::Verify,
                some_scheme.clone(),
                some_network.clone(),
                Outcome::Rejected
            ),
            (
                Operation::Verify,
                some_scheme.clone(),
                some_network.clone(),
                Outcome::Denied
            ),
            (
                Operation::Settle,
                some_scheme.clone(),
                some_network.clone(),
                Outcome::Accepted
            ),
            (
                Operation::Settle,
                some_scheme.clone(),
                some_network.clone(),
                Outcome::Rejected
            ),
            (
                Operation::Settle,
                some_scheme.clone(),
                some_network.clone(),
                Outcome::Fault(FaultKind::Network)
            ),
            (Operation::Supported, None, None, Outcome::Accepted),
            (Operation::Verify, None, None, Outcome::Unavailable),
            (
                Operation::Verify,
                some_scheme.clone(),
                some_network.clone(),
                Outcome::Fault(FaultKind::Network)
            ),
            (
                Operation::Settle,
                some_scheme,
                some_network,
                Outcome::Pending
            ),
        ]
    );
    let started = events.started.lock().unwrap();
    let finished = events.finished.lock().unwrap();
    assert_eq!(
        started.len(),
        finished.len(),
        "every started is paired with exactly one finished"
    );
}

#[test]
fn observer_never_sees_request_text_on_a_wildcard_registration() {
    let (events, observer) = events();
    let (runtime, ledger, executor) = builder();
    let mechanism: Arc<dyn FacilitatorMechanism> = Arc::new(FakeMechanism::scripted(&[]).unwrap());
    let facilitator = FacilitatorBuilder::new(runtime, ledger)
        .observer(observer)
        .register([pattern(NETWORK)], Arc::new(TestMechanism::new()))
        .register([pattern("fake:*")], mechanism)
        .build()
        .unwrap();
    let mut wildcard = payment("obs-wildcard");
    wildcard.payment_requirements.network = network("fake:999999");
    wildcard.payment_payload.accepted.network = network("fake:999999");
    executor.block_on(async move { facilitator.verify(&wildcard).await });
    let finished = events.finished.lock().unwrap();
    assert_eq!(finished.len(), 1);
    let (_, scheme, network, _) = &finished[0];
    assert_eq!(*scheme, Some(fake_scheme()));
    assert_eq!(
        *network,
        Some(pattern("fake:*")),
        "the event names the registration, never the request's network"
    );
}

#[test]
fn dropping_a_verify_future_reports_abandoned_with_the_resolution() {
    use std::future::Future;
    use std::task::{Context, Poll, Waker};

    let (events, observer) = events();
    let (runtime, ledger, executor) = builder();
    let mut mechanism = TestMechanism::new();
    mechanism.verify_mode = VerifyMode::Hang;
    let facilitator = FacilitatorBuilder::new(runtime, ledger)
        .observer(observer)
        .register([pattern(NETWORK)], Arc::new(mechanism))
        .build()
        .unwrap();
    let body = bytes(&payment("abandon-verify"));
    let mut future =
        Box::pin(async move { facilitator.handle_verify(Ok(&body), |_, _| Ok(())).await });
    let waker = Waker::noop().clone();
    let mut cx = Context::from_waker(&waker);
    assert!(matches!(future.as_mut().poll(&mut cx), Poll::Pending));
    drop(future);
    drop(executor);
    let finished = events.finished.lock().unwrap();
    assert_eq!(
        *finished,
        vec![(
            Operation::Verify,
            Some(fake_scheme()),
            Some(exact_network()),
            Outcome::Abandoned
        )]
    );
}

#[test]
fn dropping_a_settle_future_reports_abandoned_with_the_resolution() {
    use std::future::Future;
    use std::task::{Context, Poll, Waker};

    let (events, observer) = events();
    let (fixture, _) = observed_fixture(
        &[ChainScript::send(&[
            ObserveStep::NotYet,
            ObserveStep::Confirmed,
        ])],
        observer,
    );
    let facilitator = fixture.facilitator.clone();
    let body = bytes(&payment("0"));
    let mut future = Box::pin(async move {
        facilitator
            .handle_settle(Ok(&body), &[], |_, _| Ok(()))
            .await
    });
    let waker = Waker::noop().clone();
    let mut cx = Context::from_waker(&waker);
    assert!(matches!(future.as_mut().poll(&mut cx), Poll::Pending));
    for _ in 0..5 {
        fixture.executor.step();
    }
    drop(future);
    let finished = events.finished.lock().unwrap();
    assert_eq!(
        *finished,
        vec![(
            Operation::Settle,
            Some(fake_scheme()),
            Some(exact_network()),
            Outcome::Abandoned
        )]
    );
}

#[test]
fn in_flight_counts_a_parked_verify_and_a_detached_settle() {
    use std::future::Future;
    use std::task::{Context, Poll, Waker};

    let (runtime, ledger, executor) = builder();
    let mut mechanism = TestMechanism::new();
    mechanism.verify_mode = VerifyMode::Hang;
    let config = Config {
        verify_timeout: Duration::from_secs(100),
        ..Config::default()
    };
    let facilitator = FacilitatorBuilder::new(runtime, ledger)
        .config(config)
        .register([pattern(NETWORK)], Arc::new(mechanism))
        .build()
        .unwrap();
    assert_eq!(
        facilitator.in_flight(),
        r402_facilitator::InFlight::default()
    );
    let request = payment("parked");
    let parked = facilitator.clone();
    let mut future = Box::pin(async move { parked.verify(&request).await });
    let waker = Waker::noop().clone();
    let mut cx = Context::from_waker(&waker);
    assert!(matches!(future.as_mut().poll(&mut cx), Poll::Pending));
    assert_eq!(facilitator.in_flight().verify, 1);
    drop(future);
    assert_eq!(
        facilitator.in_flight(),
        r402_facilitator::InFlight::default(),
        "dropping the future ends the verify count"
    );
    drop(executor);
}

#[test]
fn in_flight_counts_a_settlement_until_its_detached_task_ends() {
    use std::future::Future;
    use std::task::{Context, Poll, Waker};

    let fixture = fixture(&[ChainScript::send(&[
        ObserveStep::NotYet,
        ObserveStep::Confirmed,
    ])]);
    assert_eq!(
        fixture.facilitator.in_flight(),
        r402_facilitator::InFlight::default()
    );
    let facilitator = fixture.facilitator.clone();
    let mut future = Box::pin(async move { facilitator.settle(payment("0"), None).await });
    let waker = Waker::noop().clone();
    let mut cx = Context::from_waker(&waker);
    assert!(matches!(future.as_mut().poll(&mut cx), Poll::Pending));
    for _ in 0..3 {
        fixture.executor.step();
    }
    assert_eq!(
        fixture.facilitator.in_flight().settle,
        1,
        "the running settlement holds a slot"
    );
    drop(future);
    assert_eq!(
        fixture.facilitator.in_flight().settle,
        1,
        "a dropped caller future does not end the count"
    );
    fixture.executor.run_until_idle();
    assert_eq!(
        fixture.facilitator.in_flight(),
        r402_facilitator::InFlight::default(),
        "the count returns to zero when the task ends"
    );
}

#[test]
fn admission_denial_replies_with_its_status_and_the_x402_body() {
    use r402_facilitator::Denial;

    let fixture = fixture(&[]);
    let facilitator = fixture.facilitator.clone();
    let (verify, settle) = fixture.executor.block_on(async move {
        let verify = facilitator
            .handle_verify(Ok(&bytes(&payment("denied-v"))), |_, _| {
                Err(Denial::Forbidden("forbidden_network"))
            })
            .await;
        let settle = facilitator
            .handle_settle(Ok(&bytes(&payment("denied-s"))), &[], |_, _| {
                Err(Denial::TooManyRequests("allowance_exhausted"))
            })
            .await;
        (verify, settle)
    });
    assert_eq!(verify.status, Status::Forbidden);
    assert_eq!(verify.status.code(), 403);
    assert_eq!(verify.outcome, Outcome::Denied);
    assert_eq!(
        verify.body.invalid_reason.as_deref(),
        Some("unexpected_verify_error")
    );
    assert_eq!(
        verify.body.invalid_message.as_deref(),
        Some("forbidden_network")
    );
    assert_eq!(settle.status, Status::TooManyRequests);
    assert_eq!(settle.status.code(), 429);
    assert_eq!(settle.outcome, Outcome::Denied);
    assert_eq!(
        settle.body.error_reason.as_deref(),
        Some("unexpected_settle_error")
    );
    assert_eq!(
        settle.body.error_message.as_deref(),
        Some("allowance_exhausted")
    );
    assert_eq!(settle.body.network, network(NETWORK));
}

#[test]
fn admission_is_called_once_after_resolution_and_neither_prepares_nor_reserves() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use r402_facilitator::Denial;

    let fixture = fixture(&[]);
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let facilitator = fixture.facilitator.clone();
    let (count, seen_networks) = (calls.clone(), seen.clone());
    fixture.executor.block_on(async move {
        facilitator
            .handle_settle(
                Ok(&bytes(&payment("admit-count"))),
                &[],
                move |network, scheme| {
                    count.fetch_add(1, Ordering::SeqCst);
                    seen_networks
                        .lock()
                        .unwrap()
                        .push((network.clone(), scheme.clone()));
                    Err(Denial::Forbidden("no"))
                },
            )
            .await;
    });
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "admit is called exactly once"
    );
    assert_eq!(
        *seen.lock().unwrap(),
        vec![(network(NETWORK), fake_scheme())],
        "admit receives the request's network and scheme"
    );
    assert_eq!(fixture.mechanism.prepared("admit-count"), 0);
    let ledger = fixture.ledger.clone();
    fixture.executor.block_on(async move {
        let key = SettlementKey::new("fake:admit-count");
        let reservation = ledger
            .reserve(&key, None, Duration::from_secs(60))
            .await
            .unwrap();
        assert!(
            matches!(reservation, Reservation::Acquired(_)),
            "a denied settle never reaches the ledger"
        );
    });
}

#[test]
fn admission_is_not_called_for_malformed_unknown_unserved_or_shutdown() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use r402_facilitator::Denial;

    let first_fixture = fixture(&[]);
    let calls = Arc::new(AtomicUsize::new(0));
    let facilitator = first_fixture.facilitator.clone();
    let count = calls.clone();
    let admit = move || {
        let count = count.clone();
        move |_: &Network, _: &Scheme| -> Result<(), Denial> {
            count.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    };
    first_fixture.executor.block_on(async move {
        facilitator.handle_verify(Ok(b"{"), admit()).await;
        facilitator.handle_verify(Ok(b"{"), admit()).await;
        facilitator.shutdown(Duration::ZERO).await;
        facilitator
            .handle_verify(Ok(&bytes(&payment("admit-shutdown"))), admit())
            .await;
    });
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // Unknown scheme and unserved network decode fine but resolve no mechanism.
    let unserved_fixture = fixture(&[]);
    let calls = Arc::new(AtomicUsize::new(0));
    let facilitator = unserved_fixture.facilitator.clone();
    let count = calls.clone();
    let admit = move || {
        let count = count.clone();
        move |_: &Network, _: &Scheme| -> Result<(), Denial> {
            count.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    };
    unserved_fixture.executor.block_on(async move {
        let mut unknown = payment("admit-unknown");
        unknown.payment_requirements.scheme = "other".parse().unwrap();
        unknown.payment_payload.accepted.scheme = "other".parse().unwrap();
        facilitator
            .handle_verify(Ok(&bytes(&unknown)), admit())
            .await;
        let mut unserved = payment("admit-unserved");
        unserved.payment_requirements.network = network("fake:2");
        unserved.payment_payload.accepted.network = network("fake:2");
        facilitator
            .handle_verify(Ok(&bytes(&unserved)), admit())
            .await;
    });
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

/// req: FAC-007
#[test]
fn audit_fac_1_a_dropped_settle_request_never_cancels_the_settlement() {
    use std::future::Future;
    use std::task::{Context, Poll, Waker};

    let fixture = fixture(&[ChainScript::send(&[
        ObserveStep::NotYet,
        ObserveStep::Confirmed,
    ])]);
    let facilitator = fixture.facilitator.clone();
    let mut future = Box::pin(async move { facilitator.settle(payment("0"), None).await });
    let waker = Waker::noop().clone();
    let mut cx = Context::from_waker(&waker);
    assert!(matches!(future.as_mut().poll(&mut cx), Poll::Pending));
    for _ in 0..20 {
        fixture.executor.step();
        if fixture.mechanism.landed("0") == 1 {
            break;
        }
    }
    assert_eq!(
        fixture.mechanism.landed("0"),
        1,
        "the settlement must be recorded and submitted"
    );
    drop(future);
    fixture.executor.run_until_idle();
    let ledger = fixture.ledger.clone();
    fixture.executor.block_on(async move {
        let key = SettlementKey::new("fake:0");
        let reservation = ledger
            .reserve(&key, None, Duration::from_secs(60))
            .await
            .unwrap();
        assert!(
            matches!(reservation, Reservation::Settled { .. }),
            "ledger must end settled"
        );
    });
}

#[test]
fn settle_response_network_fallbacks_follow_the_documented_order() {
    let fixture = fixture(&[]);
    let mut requirements_network: Value =
        serde_json::from_slice(&bytes(&payment("fallback1"))).unwrap();
    requirements_network["paymentRequirements"]["maxTimeoutSeconds"] = Value::from(0);
    let body = serde_json::to_vec(&requirements_network).unwrap();
    let reply = settle_bytes(&fixture, body);
    assert_eq!(reply.body.network, network(NETWORK));

    let mut accepted_network: Value =
        serde_json::from_slice(&bytes(&payment("fallback2"))).unwrap();
    accepted_network["paymentRequirements"]["network"] = Value::from("not a network");
    accepted_network["paymentPayload"]["accepted"]["network"] = Value::from("abc:9");
    let body = serde_json::to_vec(&accepted_network).unwrap();
    let reply = settle_bytes(&fixture, body);
    assert_eq!(reply.body.network, network("abc:9"));

    let mut neither: Value = serde_json::from_slice(&bytes(&payment("fallback3"))).unwrap();
    neither["paymentRequirements"]["network"] = Value::from("not a network");
    neither["paymentPayload"]["accepted"]["network"] = Value::from("also not a network");
    let body = serde_json::to_vec(&neither).unwrap();
    let reply = settle_bytes(&fixture, body);
    assert_eq!(reply.body.network, network(NETWORK));
}

//! Facilitator settlement-step behaviour.

#![allow(
    unused_crate_dependencies,
    reason = "each test binary uses a subset of the dependencies"
)]
#![allow(clippy::tests_outside_test_module, reason = "single test file")]
#![allow(
    clippy::unwrap_used,
    clippy::missing_assert_message,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::shadow_unrelated,
    clippy::type_complexity,
    reason = "test assertions and builders"
)]

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{
    Ctx, FakeProvider, FakeSubmitter, SendAnswer, assemble, devnet, encoded, good_instructions,
    good_payment_request, limit, parsed_transfer_group, payment_request, price,
    successful_simulation, wrapper_instruction,
};
use r402_core::error::ErrorCode;
use r402_core::settlement::{
    Broadcast, Observation, Prepare, Prepared, SettleContext, Settlement, TxRef,
};
use r402_core::time::{Clock, UnixTime};
use r402_svm::error::SvmErrorCode;
use r402_svm::programs::TOKEN_PROGRAM;
use r402_svm::provider::{
    ChainError, Commitment, LatestBlockhash, Provider, SignatureStatus, Submitter,
};
use r402_svm::settle::{ExactSvmSettlement, LANDING_WINDOW, SignedTx};
use r402_svm::verify::{Policy, SmartWalletPolicy, Verifier};
use r402_testkit::time::ManualClock;
use solana_hash::Hash;
use solana_signature::Signature;

struct Fixture {
    ctx: Ctx,
    provider: Arc<FakeProvider>,
    submitter: Arc<FakeSubmitter>,
    settlement: Arc<ExactSvmSettlement>,
    clock: Arc<ManualClock>,
    request: r402_core::wire::PaymentRequest,
}

const START: u64 = 1_000;

fn fixture_parts(
    ctx: Ctx,
    request: r402_core::wire::PaymentRequest,
    send: SendAnswer,
    policy: Policy,
) -> Fixture {
    let fee = ctx.fee.insecure_clone();
    let provider = FakeProvider::new(LatestBlockhash {
        blockhash: Hash::new_from_array([9; 32]),
        last_valid_block_height: 100,
    });
    provider.add_happy_accounts(&ctx);
    let provider = Arc::new(provider);
    let mut submitter = FakeSubmitter::new(fee);
    submitter.send = send;
    let submitter = Arc::new(submitter);
    let clock = Arc::new(ManualClock::new(UnixTime::from_secs(START)));
    let provider_trait: Arc<dyn Provider> = Arc::<FakeProvider>::clone(&provider);
    let verifier = Arc::new(Verifier::new(
        devnet(),
        Arc::clone(&provider_trait),
        vec![ctx.fee_address()],
        policy,
    ));
    let submitter_trait: Arc<dyn Submitter> = Arc::<FakeSubmitter>::clone(&submitter);
    let clock_trait: Arc<dyn Clock> = Arc::<ManualClock>::clone(&clock);
    let settlement = Arc::new(ExactSvmSettlement::new(
        verifier,
        provider_trait,
        submitter_trait,
        clock_trait,
        Commitment::Confirmed,
    ));
    Fixture {
        ctx,
        provider,
        submitter,
        settlement,
        clock,
        request,
    }
}

fn fixture_with_send(send: SendAnswer) -> Fixture {
    let ctx = Ctx::new();
    let request = good_payment_request(&ctx);
    fixture_parts(ctx, request, send, Policy::default())
}

fn smart_fixture_with(
    make_simulation: impl FnOnce(&Ctx) -> r402_svm::provider::Simulation,
) -> Fixture {
    let ctx = Ctx::new();
    let wallet = SmartWalletPolicy::default().allowed_programs[0];
    let instructions = vec![
        limit(100_000),
        price(1),
        wrapper_instruction(&ctx, wallet),
        ctx.memo(),
    ];
    let simulation = make_simulation(&ctx);
    let transaction = encoded(&ctx, &instructions, true);
    let request = payment_request(&ctx, transaction);
    let policy = Policy {
        smart_wallet: Some(SmartWalletPolicy::default()),
        ..Policy::default()
    };
    let fixture = fixture_parts(ctx, request, SendAnswer::Accepted, policy);
    fixture.provider.set_unsigned_simulation(simulation);
    fixture
}

fn smart_fixture() -> Fixture {
    smart_fixture_with(|ctx| {
        successful_simulation(vec![parsed_transfer_group(
            2,
            TOKEN_PROGRAM,
            ctx.payer_ata(),
            ctx.mint,
            ctx.merchant_ata(),
            ctx.payer_address(),
            ctx.amount,
        )])
    })
}

fn unique_signature(byte: u8) -> Signature {
    Signature::from([byte; 64])
}

fn fixture() -> Fixture {
    fixture_with_send(SendAnswer::Accepted)
}

const fn context(now: u64) -> SettleContext {
    SettleContext {
        now: UnixTime::from_secs(now),
        deadline: UnixTime::from_secs(now + 60),
    }
}

async fn prepared(fixture: &Fixture) -> Prepared {
    let prepare = fixture
        .settlement
        .prepare(&fixture.request, &context(START))
        .await
        .unwrap()
        .unwrap();
    let Prepare::Transaction(prepared) = prepare else {
        panic!("exact SVM always prepares a transaction")
    };
    prepared
}

fn prepared_signature(prepared: &Prepared) -> Signature {
    prepared.broadcast().tx.as_str().parse().unwrap()
}

async fn observe(fixture: &Fixture, tx: &TxRef) -> Observation {
    fixture
        .settlement
        .observe(tx, &fixture.request, &context(START))
        .await
        .unwrap()
}

/// req: SCHEME-EXACT-SVM-215
#[tokio::test]
async fn same_message_same_key_and_key_contains_network() {
    let fixture = fixture();
    let first = fixture.settlement.key(&fixture.request).unwrap();
    assert_eq!(first, fixture.settlement.key(&fixture.request).unwrap());
    assert!(
        first
            .as_str()
            .starts_with(&format!("exact:{}:", devnet().as_str()))
    );
}

#[tokio::test]
async fn changed_or_zeroed_buyer_signature_bytes_have_the_same_key() {
    let fixture = fixture();
    let original_key = fixture.settlement.key(&fixture.request).unwrap();
    let mut tx = assemble(&fixture.ctx, &good_instructions(&fixture.ctx), true);
    tx.signatures[1] = Signature::default();
    let zeroed = payment_request(
        &fixture.ctx,
        base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            wincode::serialize(&tx).unwrap(),
        ),
    );
    assert_eq!(original_key, fixture.settlement.key(&zeroed).unwrap());
    tx.signatures[1] = unique_signature(3);
    let changed = payment_request(
        &fixture.ctx,
        base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            wincode::serialize(&tx).unwrap(),
        ),
    );
    assert_eq!(original_key, fixture.settlement.key(&changed).unwrap());
}

#[tokio::test]
async fn any_message_byte_change_produces_a_different_key() {
    let fixture = fixture();
    let original_key = fixture.settlement.key(&fixture.request).unwrap();
    let instructions = vec![
        limit(100_000),
        price(2),
        fixture
            .ctx
            .transfer(fixture.ctx.amount, fixture.ctx.decimals),
        fixture.ctx.memo(),
    ];
    let changed = payment_request(&fixture.ctx, encoded(&fixture.ctx, &instructions, true));
    assert_ne!(original_key, fixture.settlement.key(&changed).unwrap());
}

#[tokio::test]
async fn valid_until_is_now_plus_the_landing_window() {
    let fixture = fixture();
    let valid_until = fixture.settlement.valid_until(&fixture.request).unwrap();
    assert_eq!(valid_until.as_secs(), START + LANDING_WINDOW.as_secs());
    assert_eq!(fixture.clock.now().as_secs(), START);
}

/// req: SCHEME-EXACT-SVM-016
/// req: SCHEME-EXACT-SVM-070
/// req: SCHEME-EXACT-SVM-097
#[tokio::test]
async fn prepare_signs_and_simulates_but_sends_nothing() {
    let fixture = fixture();
    let prepared = prepared(&fixture).await;
    assert_eq!(fixture.submitter.sign_calls(), 1);
    assert_eq!(fixture.submitter.send_calls(), 0);
    assert!(
        fixture
            .provider
            .calls()
            .iter()
            .any(|call| call == "simulate:true:false")
    );
    let signature = prepared_signature(&prepared);
    assert_eq!(prepared.broadcast().tx.as_str(), signature.to_string());
    let signed = prepared.payload::<SignedTx>().unwrap();
    let decoded: solana_transaction::versioned::VersionedTransaction =
        wincode::deserialize(&signed.wire).unwrap();
    assert_eq!(decoded.signatures[0], signature);
    assert!(prepared.broadcast().payer.is_some());
}

/// req: SCHEME-EXACT-SVM-016
#[tokio::test]
async fn submit_accepts_sends_once() {
    let fixture = fixture();
    let prepared = prepared(&fixture).await;
    fixture
        .settlement
        .submit(&prepared, &context(START))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(fixture.submitter.send_calls(), 1);
}

#[tokio::test]
async fn submit_refused_is_transaction_failed() {
    let fixture = fixture_with_send(SendAnswer::Refused);
    let prepared = prepared(&fixture).await;
    let rejection = fixture
        .settlement
        .submit(&prepared, &context(START))
        .await
        .unwrap()
        .unwrap_err();
    assert!(rejection.is(&SvmErrorCode::TransactionFailed));
}

#[tokio::test]
async fn submit_fault_is_returned_as_a_fault() {
    let fixture = fixture_with_send(SendAnswer::Fault);
    let prepared = prepared(&fixture).await;
    let result = fixture.settlement.submit(&prepared, &context(START)).await;
    assert!(result.is_err());
}

#[tokio::test]
async fn wrong_payload_type_is_unexpected_settle_error() {
    let fixture = fixture();
    let prepared = Prepared::new(
        Broadcast {
            tx: TxRef::new(unique_signature(3).to_string()).unwrap(),
            payer: None,
        },
        (),
    );
    let rejection = fixture
        .settlement
        .submit(&prepared, &context(START))
        .await
        .unwrap()
        .unwrap_err();
    assert!(rejection.is(&ErrorCode::UnexpectedSettleError));
}

#[tokio::test]
async fn observe_confirmed_below_commitment_is_not_yet() {
    let fixture = fixture();
    let prepared = prepared(&fixture).await;
    let signature = prepared_signature(&prepared);
    fixture.provider.set_status(
        signature,
        Some(SignatureStatus {
            commitment: Commitment::Processed,
            error: None,
        }),
    );
    assert_eq!(
        observe(&fixture, &prepared.broadcast().tx).await,
        Observation::NotYet
    );
}

#[tokio::test]
async fn observe_no_status_at_or_before_bound_is_not_yet() {
    let fixture = fixture();
    let prepared = prepared(&fixture).await;
    fixture.provider.set_height(Commitment::Finalized, 250);
    assert_eq!(
        observe(&fixture, &prepared.broadcast().tx).await,
        Observation::NotYet
    );
}

#[tokio::test]
async fn observe_no_status_after_bound_is_transaction_failed() {
    let fixture = fixture();
    let prepared = prepared(&fixture).await;
    fixture.provider.set_height(Commitment::Finalized, 251);
    let Observation::Failed(rejection) = observe(&fixture, &prepared.broadcast().tx).await else {
        panic!("expected failure");
    };
    assert!(rejection.is(&SvmErrorCode::TransactionFailed));
}

#[tokio::test]
async fn observe_reads_height_before_status() {
    let fixture = fixture();
    let prepared = prepared(&fixture).await;
    let signature = prepared_signature(&prepared);
    fixture.provider.set_height(Commitment::Finalized, 100);
    fixture.provider.set_status(
        signature,
        Some(SignatureStatus {
            commitment: Commitment::Confirmed,
            error: None,
        }),
    );
    assert!(matches!(
        observe(&fixture, &prepared.broadcast().tx).await,
        Observation::Confirmed { .. }
    ));
    let calls = fixture.provider.calls();
    let height = calls
        .iter()
        .position(|call| call == "height:Finalized")
        .unwrap();
    let status = calls
        .iter()
        .position(|call| call == &format!("status:{signature}"))
        .unwrap();
    assert!(height < status, "{calls:?}");
}

#[tokio::test]
async fn observe_unknown_signature_is_not_yet_without_a_height_read() {
    let fixture = fixture();
    let _prepared = prepared(&fixture).await;
    let before = fixture.provider.calls().len();
    let unknown = TxRef::new(unique_signature(3).to_string()).unwrap();
    assert_eq!(observe(&fixture, &unknown).await, Observation::NotYet);
    let calls = fixture.provider.calls();
    assert!(
        !calls[before..]
            .iter()
            .any(|call| call.starts_with("height:"))
    );
}

#[tokio::test]
async fn observe_non_signature_txref_is_not_yet_and_needs_no_chain_call() {
    let fixture = fixture();
    let before = fixture.provider.calls().len();
    let tx = TxRef::new("not-a-signature").unwrap();
    assert_eq!(observe(&fixture, &tx).await, Observation::NotYet);
    assert_eq!(fixture.provider.calls().len(), before);
}

#[tokio::test]
async fn observe_on_chain_error_status_is_transaction_failed() {
    let fixture = fixture();
    let prepared = prepared(&fixture).await;
    let signature = prepared_signature(&prepared);
    fixture.provider.set_status(
        signature,
        Some(SignatureStatus {
            commitment: Commitment::Confirmed,
            error: Some(ChainError::Other),
        }),
    );
    let Observation::Failed(rejection) = observe(&fixture, &prepared.broadcast().tx).await else {
        panic!("expected failure");
    };
    assert!(rejection.is(&SvmErrorCode::TransactionFailed));
}

#[tokio::test]
async fn the_mechanism_has_no_confirmation_loop() {
    let fixture = fixture();
    let prepared = prepared(&fixture).await;
    let signature = prepared_signature(&prepared);
    fixture.provider.set_height(Commitment::Finalized, 100);
    fixture.provider.set_status(signature, None);
    let before = fixture.provider.calls().len();
    assert_eq!(
        observe(&fixture, &prepared.broadcast().tx).await,
        Observation::NotYet
    );
    let calls = fixture.provider.calls();
    assert_eq!(calls.len() - before, 2, "{calls:?}");

    let hanging = fixture_with_send(SendAnswer::Accepted);
    hanging.provider.set_hang_status(true);
    let ledger = fixture_ledger(&hanging);
    let response = run_core_settle(&hanging, ledger, UnixTime::from_secs(START + 5));
    assert_eq!(
        response.error_reason.as_deref(),
        Some(ErrorCode::SettlementPending.as_str())
    );
    assert_ne!(response.transaction, "");
    let status_rounds = hanging
        .provider
        .calls()
        .iter()
        .filter(|call| call.starts_with("status:"))
        .count();
    assert!(status_rounds <= 3, "unbounded observation: {status_rounds}");
}

use r402_core::ledger::MemoryLedger;
use r402_core::mechanism::FacilitatorMechanism;
use r402_core::settle::{self, Backoff, SettleJob};
use r402_core::settlement::{ClaimantKey, Reservation, SettlementLedger};
use r402_core::wire::SettleResponse;
use r402_svm::facilitator::{ExactSvmFacilitator, FacilitatorConfig};
use r402_testkit::runtime::ManualRuntime;

const fn backoff() -> Backoff {
    Backoff {
        initial: Duration::from_secs(1),
        max: Duration::from_secs(2),
    }
}

fn run_core_settle(
    fixture: &Fixture,
    ledger: Arc<MemoryLedger>,
    deadline: UnixTime,
) -> SettleResponse {
    let runtime = ManualRuntime::new(Arc::<ManualClock>::clone(&fixture.clock));
    let request = fixture.request.clone();
    let settlement = Arc::clone(&fixture.settlement);
    let clock = Arc::<ManualClock>::clone(&fixture.clock);
    runtime.block_on(async move {
        let claimant = ClaimantKey::new("svm-core-settle").unwrap();
        settle::settle(
            &request,
            Some(&claimant),
            settlement.as_ref(),
            ledger.as_ref(),
            clock.as_ref(),
            clock.as_ref(),
            deadline,
            backoff(),
        )
        .await
        .unwrap()
    })
}

fn fixture_ledger(fixture: &Fixture) -> Arc<MemoryLedger> {
    let clock: Arc<dyn Clock> = Arc::<ManualClock>::clone(&fixture.clock);
    Arc::new(MemoryLedger::new(8, clock))
}

/// req: SCHEME-EXACT-SVM-017
/// req: SCHEME-EXACT-SVM-157
#[test]
fn core_settle_success_through_memory_ledger() {
    let fixture = fixture();
    fixture.provider.set_default_status(Some(SignatureStatus {
        commitment: Commitment::Confirmed,
        error: None,
    }));
    let ledger = fixture_ledger(&fixture);
    let response = run_core_settle(&fixture, ledger, UnixTime::from_secs(START + 30));
    assert!(response.success, "{response:?}");
    assert_ne!(response.transaction, "");
    assert_eq!(
        response.payer.as_deref(),
        Some(fixture.ctx.payer_address().to_string().as_str())
    );
    assert_eq!(fixture.submitter.send_calls(), 1);
}

/// req: SCHEME-EXACT-SVM-214
/// req: SCHEME-EXACT-SVM-216
#[test]
fn core_settle_duplicate_settlement_for_a_key_in_flight() {
    let fixture = fixture();
    let ledger = fixture_ledger(&fixture);
    let key = fixture.settlement.key(&fixture.request).unwrap();
    let runtime = ManualRuntime::new(Arc::<ManualClock>::clone(&fixture.clock));
    let lease = runtime.block_on({
        let ledger = Arc::<MemoryLedger>::clone(&ledger);
        async move {
            ledger
                .reserve(&key, None, Duration::from_secs(60))
                .await
                .unwrap()
        }
    });
    let Reservation::Acquired(_lease) = lease else {
        panic!("expected a fresh reservation");
    };
    let response = run_core_settle(&fixture, ledger, UnixTime::from_secs(START + 30));
    assert!(!response.success);
    assert_eq!(
        response.error_reason.as_deref(),
        Some(ErrorCode::DuplicateSettlement.as_str())
    );
}

#[test]
fn core_settle_pending_on_deadline_then_reconciles_to_success() {
    let fixture = fixture();
    fixture.provider.set_hang_status(true);
    let ledger = fixture_ledger(&fixture);
    let first = run_core_settle(
        &fixture,
        Arc::<MemoryLedger>::clone(&ledger),
        UnixTime::from_secs(START + 5),
    );
    assert!(!first.success);
    assert_eq!(
        first.error_reason.as_deref(),
        Some(ErrorCode::SettlementPending.as_str())
    );
    assert_ne!(first.transaction, "");
    assert_eq!(fixture.submitter.send_calls(), 1);

    fixture.provider.set_hang_status(false);
    fixture.provider.set_default_status(Some(SignatureStatus {
        commitment: Commitment::Confirmed,
        error: None,
    }));
    let second = run_core_settle(&fixture, ledger, UnixTime::from_secs(START + 30));
    assert!(second.success, "{second:?}");
    assert_eq!(second.transaction, first.transaction);
    assert_eq!(fixture.submitter.send_calls(), 1);
}

#[test]
fn fac_1_detached_settle_survives_caller_drop() {
    let fixture = fixture();
    fixture.provider.set_default_status(Some(SignatureStatus {
        commitment: Commitment::Confirmed,
        error: None,
    }));
    let provider: Arc<dyn Provider> = Arc::<FakeProvider>::clone(&fixture.provider);
    let submitter: Arc<dyn Submitter> = Arc::<FakeSubmitter>::clone(&fixture.submitter);
    let clock: Arc<dyn Clock> = Arc::<ManualClock>::clone(&fixture.clock);
    let mechanism: Arc<dyn FacilitatorMechanism> = Arc::new(
        ExactSvmFacilitator::new(
            devnet(),
            provider,
            submitter,
            Arc::<dyn Clock>::clone(&clock),
            FacilitatorConfig::default(),
        )
        .unwrap(),
    );
    let ledger = fixture_ledger(&fixture);
    let ledger_trait: Arc<dyn SettlementLedger> = Arc::<MemoryLedger>::clone(&ledger);
    let runtime = ManualRuntime::new(Arc::<ManualClock>::clone(&fixture.clock));
    let handle = settle::spawn_settle(
        runtime.as_ref(),
        SettleJob {
            request: fixture.request.clone(),
            claimant: Some(ClaimantKey::new("svm-detached-settle").unwrap()),
            mechanism,
            ledger: ledger_trait,
            clock,
            sleeper: Arc::<ManualClock>::clone(&fixture.clock),
            deadline: UnixTime::from_secs(START + 30),
            backoff: backoff(),
        },
    );
    drop(handle);
    runtime.run_until_idle();
    assert_eq!(fixture.submitter.send_calls(), 1);

    let key = fixture.settlement.key(&fixture.request).unwrap();
    let reservation = runtime.block_on(async move {
        ledger
            .reserve(&key, None, Duration::from_secs(1))
            .await
            .unwrap()
    });
    assert!(
        matches!(reservation, Reservation::Settled { .. }),
        "ledger did not store the outcome: {reservation:?}"
    );
}

#[test]
fn core_settle_on_chain_error_is_transaction_failed() {
    let fixture = fixture();
    fixture.provider.set_default_status(Some(SignatureStatus {
        commitment: Commitment::Confirmed,
        error: Some(ChainError::Other),
    }));
    let ledger = fixture_ledger(&fixture);
    let response = run_core_settle(&fixture, ledger, UnixTime::from_secs(START + 30));
    assert!(!response.success);
    assert_eq!(
        response.error_reason.as_deref(),
        Some(SvmErrorCode::TransactionFailed.as_str())
    );
}

#[test]
fn core_settle_submit_refused_is_transaction_failed() {
    let fixture = fixture_with_send(SendAnswer::Refused);
    let ledger = fixture_ledger(&fixture);
    let response = run_core_settle(&fixture, ledger, UnixTime::from_secs(START + 30));
    assert!(!response.success);
    assert_eq!(
        response.error_reason.as_deref(),
        Some(SvmErrorCode::TransactionFailed.as_str())
    );
    assert_eq!(fixture.submitter.send_calls(), 1);
}

/// req: SCHEME-EXACT-SVM-218
/// req: SCHEME-EXACT-SVM-219
#[test]
fn core_settle_expiry_after_bound_is_transaction_failed() {
    let fixture = fixture();
    fixture.provider.set_height(Commitment::Finalized, 251);
    let ledger = fixture_ledger(&fixture);
    let response = run_core_settle(&fixture, ledger, UnixTime::from_secs(START + 30));
    assert!(!response.success);
    assert_eq!(
        response.error_reason.as_deref(),
        Some(SvmErrorCode::TransactionFailed.as_str())
    );
    assert_eq!(fixture.submitter.send_calls(), 1);
}

fn facilitator(fixture: &Fixture) -> Arc<dyn FacilitatorMechanism> {
    let provider: Arc<dyn Provider> = Arc::<FakeProvider>::clone(&fixture.provider);
    let submitter: Arc<dyn Submitter> = Arc::<FakeSubmitter>::clone(&fixture.submitter);
    let clock: Arc<dyn Clock> = Arc::<ManualClock>::clone(&fixture.clock);
    Arc::new(
        ExactSvmFacilitator::new(
            devnet(),
            provider,
            submitter,
            clock,
            FacilitatorConfig::default(),
        )
        .unwrap(),
    )
}

/// req: SCHEME-EXACT-SVM-214
/// req: SCHEME-EXACT-SVM-215
/// req: SCHEME-EXACT-SVM-216
/// req: SCHEME-EXACT-SVM-217
#[test]
fn concurrent_second_settle_is_duplicate_settlement() {
    let fixture = fixture();
    fixture.provider.set_interleave(true);
    fixture.provider.set_default_status(Some(SignatureStatus {
        commitment: Commitment::Confirmed,
        error: None,
    }));
    let ledger = fixture_ledger(&fixture);
    let mechanism = facilitator(&fixture);
    let ledger_trait: Arc<dyn SettlementLedger> = Arc::<MemoryLedger>::clone(&ledger);
    let clock: Arc<dyn Clock> = Arc::<ManualClock>::clone(&fixture.clock);
    let sleeper: Arc<dyn r402_core::time::Sleeper> = Arc::<ManualClock>::clone(&fixture.clock);
    let runtime = ManualRuntime::new(Arc::<ManualClock>::clone(&fixture.clock));
    let job = |ledger: Arc<dyn SettlementLedger>, claimant: &'static str| SettleJob {
        request: fixture.request.clone(),
        claimant: Some(ClaimantKey::new(claimant).unwrap()),
        mechanism: Arc::clone(&mechanism),
        ledger,
        clock: Arc::<dyn Clock>::clone(&clock),
        sleeper: Arc::<dyn r402_core::time::Sleeper>::clone(&sleeper),
        deadline: UnixTime::from_secs(START + 30),
        backoff: backoff(),
    };
    let first = settle::spawn_settle(
        runtime.as_ref(),
        job(
            Arc::<dyn SettlementLedger>::clone(&ledger_trait),
            "svm-concurrent-settle-first",
        ),
    );
    let second = settle::spawn_settle(
        runtime.as_ref(),
        job(ledger_trait, "svm-concurrent-settle-second"),
    );
    let (first, second) =
        runtime.block_on(async move { (first.await.unwrap(), second.await.unwrap()) });
    let responses: [_; 2] = (first, second).into();
    assert_eq!(
        responses.iter().filter(|response| response.success).count(),
        1
    );
    assert_eq!(
        responses
            .iter()
            .filter(|response| response.error_reason.as_deref()
                == Some(ErrorCode::DuplicateSettlement.as_str()))
            .count(),
        1,
        "{responses:?}"
    );
    assert_eq!(fixture.submitter.send_calls(), 1);
}

#[tokio::test]
async fn smart_prepare_uses_inner_evidence_only_for_unsigned_verification() {
    let fixture = smart_fixture();
    let prepared = prepared(&fixture).await;
    assert!(prepared.broadcast().payer.is_some());
    assert_eq!(
        fixture.provider.calls(),
        vec![
            "simulate:false:true".to_owned(),
            "simulate:true:false".to_owned(),
            "latest_blockhash".to_owned(),
        ]
    );
    assert_eq!(fixture.submitter.sign_calls(), 1);
    assert_eq!(fixture.submitter.send_calls(), 0);
}

#[tokio::test]
async fn smart_signed_preflight_failure_uses_the_smart_simulation_code() {
    let fixture = smart_fixture();
    fixture
        .provider
        .set_signed_simulation(r402_svm::provider::Simulation {
            error: Some(ChainError::Other),
            inner_instructions: None,
        });
    let rejection = fixture
        .settlement
        .prepare(&fixture.request, &context(START))
        .await
        .unwrap()
        .unwrap_err();
    assert!(rejection.is(&SvmErrorCode::SmartWalletSimulationFailed));
    assert_eq!(
        fixture.provider.calls(),
        vec![
            "simulate:false:true".to_owned(),
            "simulate:true:false".to_owned(),
        ]
    );
}

#[tokio::test]
async fn smart_verification_simulation_failure_is_a_pre_send_rejection() {
    let fixture = smart_fixture_with(|_ctx| r402_svm::provider::Simulation {
        error: Some(ChainError::Other),
        inner_instructions: Some(Vec::new()),
    });
    let rejection = fixture
        .settlement
        .prepare(&fixture.request, &context(START))
        .await
        .unwrap()
        .unwrap_err();
    assert!(rejection.is(&SvmErrorCode::SmartWalletSimulationFailed));
    assert_eq!(
        fixture.provider.calls(),
        vec!["simulate:false:true".to_owned()]
    );
    assert_eq!(fixture.submitter.sign_calls(), 0);
    assert_eq!(fixture.submitter.send_calls(), 0);
}

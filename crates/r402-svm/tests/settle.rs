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

use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{
    Ctx, FakeProvider, FakeSubmitter, SendAnswer, assemble, create_idempotent, devnet, encoded,
    evidence_index, good_instructions, good_payment_request, limit, mutate_extra,
    no_lookup_evidence, parsed_transfer, parsed_transfer_group, payment_request, price,
    request_transaction, successful_simulation, token_balance, unique, wrapper_instruction,
};
use r402_core::error::ErrorCode;
use r402_core::settlement::{
    Broadcast, Observation, Prepare, Prepared, SettleContext, Settlement, TxRef,
};
use r402_core::time::{Clock, UnixTime};
use r402_svm::error::SvmErrorCode;
use r402_svm::inspect::InstructionIdentity;
use r402_svm::programs::{TOKEN_2022_PROGRAM, TOKEN_PROGRAM, associated_token_address};
use r402_svm::provider::{
    ChainError, Commitment, ConfirmedTransactionEvidence, InnerInstructionGroup, LatestBlockhash,
    Provider, SignatureStatus, Submitter,
};
use r402_svm::settle::{ExactSvmSettlement, SignedTx};
use r402_svm::sponsor::SponsorBudget;
use r402_svm::verify::{Policy, SmartWalletPolicy, Verifier};
use r402_svm::wire::Split;
use r402_testkit::time::ManualClock;
use solana_address::Address;
use solana_hash::Hash;
use solana_signature::Signature;
use solana_transaction::{AccountMeta, Instruction};

struct Fixture {
    ctx: Ctx,
    provider: Arc<FakeProvider>,
    submitter: Arc<FakeSubmitter>,
    settlement: Arc<ExactSvmSettlement>,
    clock: Arc<ManualClock>,
    request: r402_core::wire::PaymentRequest,
}

#[derive(Default)]
struct RecordingBudget {
    charges: Mutex<Vec<(Address, usize)>>,
}

impl SponsorBudget for RecordingBudget {
    fn charge<'a>(
        &'a self,
        _network: &'a r402_core::network::Network,
        payer: &'a Address,
        accounts: usize,
    ) -> r402_core::BoxFuture<'a, Result<bool, r402_core::error::Fault>> {
        self.charges.lock().unwrap().push((*payer, accounts));
        Box::pin(async move { Ok(true) })
    }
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

async fn observe(fixture: &Fixture, tx: &Broadcast) -> Observation {
    fixture
        .settlement
        .observe(tx, &fixture.request, &context(START))
        .await
        .unwrap()
}

const fn confirmed_status() -> SignatureStatus {
    SignatureStatus {
        slot: 7,
        commitment: Commitment::Confirmed,
        error: None,
    }
}

fn script_status_and_evidence(
    fixture: &Fixture,
    prepared: &Prepared,
    evidence: Option<ConfirmedTransactionEvidence>,
) -> Signature {
    let signature = prepared_signature(prepared);
    fixture
        .provider
        .set_status(signature, Some(confirmed_status()));
    fixture.provider.set_confirmed(signature, evidence);
    signature
}

fn smart_evidence(
    fixture: &Fixture,
    inner_instructions: Option<Vec<InnerInstructionGroup>>,
) -> ConfirmedTransactionEvidence {
    no_lookup_evidence(&request_transaction(&fixture.request), inner_instructions)
}

fn correct_smart_evidence(fixture: &Fixture) -> ConfirmedTransactionEvidence {
    smart_evidence(
        fixture,
        Some(vec![parsed_transfer_group(
            2,
            TOKEN_PROGRAM,
            fixture.ctx.payer_ata(),
            fixture.ctx.mint,
            fixture.ctx.merchant_ata(),
            fixture.ctx.payer_address(),
            fixture.ctx.amount,
        )]),
    )
}

fn correct_split_groups(
    ctx: &Ctx,
    split_owner: Address,
    primary_amount: u64,
    split_amount: u64,
) -> Vec<InnerInstructionGroup> {
    let split_ata = associated_token_address(&split_owner, &ctx.mint, &TOKEN_PROGRAM).unwrap();
    vec![InnerInstructionGroup {
        index: 2,
        instructions: vec![
            parsed_transfer(
                TOKEN_PROGRAM,
                ctx.payer_ata(),
                ctx.mint,
                ctx.merchant_ata(),
                ctx.payer_address(),
                primary_amount,
            ),
            parsed_transfer(
                TOKEN_PROGRAM,
                ctx.payer_ata(),
                ctx.mint,
                split_ata,
                ctx.payer_address(),
                split_amount,
            ),
        ],
    }]
}

fn smart_split_fixture() -> (Fixture, Address, u64, u64) {
    let ctx = Ctx::new();
    let wallet = SmartWalletPolicy::default().allowed_programs[0];
    let split_owner = unique(31);
    let split_amount = 100_000_u64;
    let primary_amount = ctx.amount - split_amount;
    let split_ata = associated_token_address(&split_owner, &ctx.mint, &TOKEN_PROGRAM).unwrap();
    let mut wrapper = wrapper_instruction(&ctx, wallet);
    wrapper.accounts.push(AccountMeta::new(split_ata, false));
    let instructions = vec![limit(100_000), price(1), wrapper, ctx.memo()];
    let transaction = encoded(&ctx, &instructions, true);
    let request = mutate_extra(payment_request(&ctx, transaction), |extra| {
        extra.splits = vec![Split {
            pay_to: split_owner,
            amount: split_amount,
            memo: None,
            ata_creation_required: false,
        }];
    });
    let policy = Policy {
        max_splits: 1,
        smart_wallet: Some(SmartWalletPolicy::default()),
        ..Policy::default()
    };
    let fixture = fixture_parts(ctx, request, SendAnswer::Accepted, policy);
    let groups = correct_split_groups(&fixture.ctx, split_owner, primary_amount, split_amount);
    fixture
        .provider
        .set_unsigned_simulation(successful_simulation(groups));
    (fixture, split_owner, primary_amount, split_amount)
}

fn correct_creation_groups(ctx: &Ctx) -> Vec<InnerInstructionGroup> {
    vec![parsed_transfer_group(
        3,
        TOKEN_PROGRAM,
        ctx.payer_ata(),
        ctx.mint,
        ctx.merchant_ata(),
        ctx.payer_address(),
        ctx.amount,
    )]
}

fn smart_creation_fixture() -> Fixture {
    let ctx = Ctx::new();
    let wallet = SmartWalletPolicy::default().allowed_programs[0];
    let create = create_idempotent(ctx.fee_address(), ctx.merchant, ctx.mint, TOKEN_PROGRAM);
    let token2022_ata =
        associated_token_address(&ctx.merchant, &ctx.mint, &TOKEN_2022_PROGRAM).unwrap();
    let mut wrapper = wrapper_instruction(&ctx, wallet);
    wrapper
        .accounts
        .push(AccountMeta::new(token2022_ata, false));
    let instructions = vec![limit(100_000), price(1), create, wrapper, ctx.memo()];
    let transaction = encoded(&ctx, &instructions, true);
    let request = mutate_extra(payment_request(&ctx, transaction), |extra| {
        extra.ata_creation_required = true;
    });
    let policy = Policy {
        ata_creation_sponsored: true,
        smart_wallet: Some(SmartWalletPolicy::default()),
        ..Policy::default()
    };
    let fixture = fixture_parts(ctx, request, SendAnswer::Accepted, policy);
    fixture
        .provider
        .set_unsigned_simulation(successful_simulation(correct_creation_groups(&fixture.ctx)));
    fixture
}

fn assert_post_settlement_failure(observation: Observation) {
    let Observation::Failed(rejection) = observation else {
        panic!("expected post-settlement failure, got {observation:?}");
    };
    assert!(
        rejection.is(&SvmErrorCode::PostSettlementTransferNotConfirmed),
        "got {}",
        rejection.code()
    );
}

#[tokio::test]
async fn smart_prepare_charges_validated_created_atas() {
    let fixture = smart_creation_fixture();
    let budget = Arc::new(RecordingBudget::default());
    let budget_trait: Arc<dyn SponsorBudget> = Arc::<RecordingBudget>::clone(&budget);
    let provider: Arc<dyn Provider> = Arc::<FakeProvider>::clone(&fixture.provider);
    let submitter: Arc<dyn Submitter> = Arc::<FakeSubmitter>::clone(&fixture.submitter);
    let clock: Arc<dyn Clock> = Arc::<ManualClock>::clone(&fixture.clock);
    let policy = Policy {
        ata_creation_sponsored: true,
        smart_wallet: Some(SmartWalletPolicy::default()),
        ..Policy::default()
    };
    let facilitator = ExactSvmFacilitator::new(
        devnet(),
        provider,
        submitter,
        clock,
        FacilitatorConfig {
            policy,
            commitment: Commitment::Confirmed,
        },
    )
    .unwrap()
    .sponsor_budget(budget_trait);

    let prepare = facilitator
        .settlement()
        .prepare(&fixture.request, &context(START))
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(prepare, Prepare::Transaction(_)));
    assert_eq!(
        budget.charges.lock().unwrap().as_slice(),
        &[(fixture.ctx.payer_address(), 1)]
    );
}

/// req: SCHEME-EXACT-SVM-137
#[tokio::test]
async fn observe_tuple_path1_payment_rederives_static_success_without_evidence_fetch() {
    let ctx = Ctx::new();
    let hook_program = unique(180);
    let hook = Instruction {
        program_id: hook_program,
        accounts: Vec::new(),
        data: b"hook".to_vec(),
    };
    let mut instructions = vec![hook];
    instructions.extend(good_instructions(&ctx));
    let transaction = encoded(&ctx, &instructions, true);
    let policy = Policy {
        preflight: vec![vec![InstructionIdentity {
            program: hook_program,
            discriminator: b"hook".to_vec(),
        }]],
        ..Policy::default()
    };
    let request = payment_request(&ctx, transaction);
    let fixture = fixture_parts(ctx, request, SendAnswer::Accepted, policy);
    let prepared = prepared(&fixture).await;
    let signature = prepared_signature(&prepared);
    fixture
        .provider
        .set_status(signature, Some(confirmed_status()));

    assert!(matches!(
        observe(&fixture, prepared.broadcast()).await,
        Observation::Confirmed { .. }
    ));
    assert!(
        !fixture
            .provider
            .calls()
            .iter()
            .any(|call| call.starts_with("evidence:")),
        "tuple-aware static re-derivation must not need evidence: {:?}",
        fixture.provider.calls()
    );
}

/// req: SCHEME-EXACT-SVM-152
/// req: SCHEME-EXACT-SVM-153
#[tokio::test]
async fn observe_confirmed_smart_inner_transfer_completes() {
    let fixture = smart_fixture();
    let prepared = prepared(&fixture).await;
    script_status_and_evidence(&fixture, &prepared, Some(correct_smart_evidence(&fixture)));

    assert!(matches!(
        observe(&fixture, prepared.broadcast()).await,
        Observation::Confirmed { .. }
    ));
}

/// req: SCHEME-EXACT-SVM-152
/// req: SCHEME-EXACT-SVM-153
#[tokio::test]
async fn observe_smart_top_level_transfer_is_execution_evidence() {
    let ctx = Ctx::new();
    let wallet = SmartWalletPolicy::default().allowed_programs[0];
    let instructions = vec![
        limit(100_000),
        price(1),
        wrapper_instruction(&ctx, wallet),
        ctx.transfer(ctx.amount, ctx.decimals),
        ctx.memo(),
    ];
    let transaction = encoded(&ctx, &instructions, true);
    let request = payment_request(&ctx, transaction);
    let mut smart_wallet = SmartWalletPolicy::default();
    smart_wallet.allowed_programs.push(TOKEN_PROGRAM);
    let policy = Policy {
        smart_wallet: Some(smart_wallet),
        ..Policy::default()
    };
    let fixture = fixture_parts(ctx, request, SendAnswer::Accepted, policy);
    fixture
        .provider
        .set_unsigned_simulation(successful_simulation(Vec::new()));
    let prepared = prepared(&fixture).await;
    let evidence = smart_evidence(&fixture, Some(Vec::new()));
    script_status_and_evidence(&fixture, &prepared, Some(evidence));

    assert!(matches!(
        observe(&fixture, prepared.broadcast()).await,
        Observation::Confirmed { .. }
    ));
}

async fn assert_smart_groups_fail(make_groups: impl FnOnce(&Ctx) -> Vec<InnerInstructionGroup>) {
    let fixture = smart_fixture();
    let prepared = prepared(&fixture).await;
    let evidence = smart_evidence(&fixture, Some(make_groups(&fixture.ctx)));
    script_status_and_evidence(&fixture, &prepared, Some(evidence));
    assert_post_settlement_failure(observe(&fixture, prepared.broadcast()).await);
}

/// req: SCHEME-EXACT-SVM-153
#[tokio::test]
async fn observe_smart_duplicate_or_nonmatching_inner_evidence_is_terminal() {
    assert_smart_groups_fail(|ctx| {
        vec![parsed_transfer_group(
            2,
            TOKEN_PROGRAM,
            ctx.payer_ata(),
            ctx.mint,
            ctx.merchant_ata(),
            ctx.payer_address(),
            ctx.amount - 1,
        )]
    })
    .await;

    assert_smart_groups_fail(|ctx| {
        let transfer = parsed_transfer(
            TOKEN_PROGRAM,
            ctx.payer_ata(),
            ctx.mint,
            ctx.merchant_ata(),
            ctx.payer_address(),
            ctx.amount,
        );
        vec![InnerInstructionGroup {
            index: 2,
            instructions: vec![transfer.clone(), transfer],
        }]
    })
    .await;
}

/// req: SCHEME-EXACT-SVM-152
#[tokio::test]
async fn observe_smart_unavailable_evidence_is_not_yet_until_available() {
    let fixture = smart_fixture();
    let prepared = prepared(&fixture).await;
    let signature = script_status_and_evidence(&fixture, &prepared, None);
    assert_eq!(
        observe(&fixture, prepared.broadcast()).await,
        Observation::NotYet
    );

    for (pre, post) in [(None, Some(Vec::new())), (Some(Vec::new()), None)] {
        let mut evidence = smart_evidence(&fixture, None);
        evidence.pre_token_balances = pre;
        evidence.post_token_balances = post;
        fixture.provider.set_confirmed(signature, Some(evidence));
        assert_eq!(
            observe(&fixture, prepared.broadcast()).await,
            Observation::NotYet
        );
    }

    fixture
        .provider
        .set_confirmed(signature, Some(correct_smart_evidence(&fixture)));
    assert!(matches!(
        observe(&fixture, prepared.broadcast()).await,
        Observation::Confirmed { .. }
    ));
}

/// req: SCHEME-EXACT-SVM-153
/// req: SCHEME-EXACT-SVM-155
#[tokio::test]
async fn observe_smart_empty_inner_evidence_never_falls_back() {
    let fixture = smart_fixture();
    let prepared = prepared(&fixture).await;
    let mut evidence = smart_evidence(&fixture, Some(Vec::new()));
    let merchant_index = evidence_index(&evidence, fixture.ctx.merchant_ata());
    evidence.pre_token_balances = Some(Vec::new());
    evidence.post_token_balances = Some(vec![token_balance(
        merchant_index,
        fixture.ctx.mint,
        Some(fixture.ctx.merchant),
        Some(TOKEN_PROGRAM),
        fixture.ctx.amount,
    )]);
    script_status_and_evidence(&fixture, &prepared, Some(evidence));

    assert_post_settlement_failure(observe(&fixture, prepared.broadcast()).await);
}

/// req: SCHEME-EXACT-SVM-155
/// req: SCHEME-EXACT-SVM-156
#[tokio::test]
async fn observe_smart_balance_fallback_uses_transaction_deltas() {
    let fixture = smart_fixture();
    let prepared = prepared(&fixture).await;
    let signature = prepared_signature(&prepared);
    fixture
        .provider
        .set_status(signature, Some(confirmed_status()));
    let base = smart_evidence(&fixture, None);
    let merchant_index = evidence_index(&base, fixture.ctx.merchant_ata());
    let row = |amount| {
        token_balance(
            merchant_index,
            fixture.ctx.mint,
            Some(fixture.ctx.merchant),
            Some(TOKEN_PROGRAM),
            amount,
        )
    };

    let mut exact = base.clone();
    exact.pre_token_balances = Some(vec![row(0)]);
    exact.post_token_balances = Some(vec![row(fixture.ctx.amount)]);
    fixture.provider.set_confirmed(signature, Some(exact));
    assert!(matches!(
        observe(&fixture, prepared.broadcast()).await,
        Observation::Confirmed { .. }
    ));

    let mut insufficient = base.clone();
    insufficient.pre_token_balances = Some(vec![row(0)]);
    insufficient.post_token_balances = Some(vec![row(fixture.ctx.amount - 1)]);
    fixture
        .provider
        .set_confirmed(signature, Some(insufficient));
    assert_post_settlement_failure(observe(&fixture, prepared.broadcast()).await);

    let mut offset = base;
    offset.pre_token_balances = Some(vec![row(100)]);
    offset.post_token_balances = Some(vec![row(100 + fixture.ctx.amount)]);
    fixture.provider.set_confirmed(signature, Some(offset));
    assert!(matches!(
        observe(&fixture, prepared.broadcast()).await,
        Observation::Confirmed { .. }
    ));
}

/// req: SCHEME-EXACT-SVM-153
/// req: SCHEME-EXACT-SVM-154
#[tokio::test]
async fn observe_smart_split_inner_transfers_require_exact_distinct_matches() {
    let (fixture, split_owner, primary_amount, split_amount) = smart_split_fixture();
    let prepared = prepared(&fixture).await;
    let signature = prepared_signature(&prepared);
    fixture
        .provider
        .set_status(signature, Some(confirmed_status()));
    let correct = smart_evidence(
        &fixture,
        Some(correct_split_groups(
            &fixture.ctx,
            split_owner,
            primary_amount,
            split_amount,
        )),
    );
    fixture.provider.set_confirmed(signature, Some(correct));
    assert!(matches!(
        observe(&fixture, prepared.broadcast()).await,
        Observation::Confirmed { .. }
    ));

    let overpaid_split = smart_evidence(
        &fixture,
        Some(correct_split_groups(
            &fixture.ctx,
            split_owner,
            primary_amount,
            split_amount + 1,
        )),
    );
    fixture
        .provider
        .set_confirmed(signature, Some(overpaid_split));
    assert_post_settlement_failure(observe(&fixture, prepared.broadcast()).await);

    let mut missing_split =
        correct_split_groups(&fixture.ctx, split_owner, primary_amount, split_amount);
    missing_split[0].instructions.truncate(1);
    let missing_split = smart_evidence(&fixture, Some(missing_split));
    fixture
        .provider
        .set_confirmed(signature, Some(missing_split));
    assert_post_settlement_failure(observe(&fixture, prepared.broadcast()).await);
}

/// req: SCHEME-EXACT-SVM-154
/// req: SCHEME-EXACT-SVM-155
/// req: SCHEME-EXACT-SVM-156
#[tokio::test]
async fn observe_smart_split_balance_fallback_requires_exact_split_deltas() {
    let (fixture, split_owner, primary_amount, split_amount) = smart_split_fixture();
    let prepared = prepared(&fixture).await;
    let signature = prepared_signature(&prepared);
    fixture
        .provider
        .set_status(signature, Some(confirmed_status()));
    let base = smart_evidence(&fixture, None);
    let merchant_index = evidence_index(&base, fixture.ctx.merchant_ata());
    let split_ata =
        associated_token_address(&split_owner, &fixture.ctx.mint, &TOKEN_PROGRAM).unwrap();
    let split_index = evidence_index(&base, split_ata);
    let evidence_with = |primary_delta: u64, split_delta: u64| {
        let mut evidence = base.clone();
        evidence.pre_token_balances = Some(vec![
            token_balance(merchant_index, fixture.ctx.mint, None, None, 0),
            token_balance(split_index, fixture.ctx.mint, None, None, 0),
        ]);
        evidence.post_token_balances = Some(vec![
            token_balance(
                merchant_index,
                fixture.ctx.mint,
                Some(fixture.ctx.merchant),
                Some(TOKEN_PROGRAM),
                primary_delta,
            ),
            token_balance(
                split_index,
                fixture.ctx.mint,
                Some(split_owner),
                Some(TOKEN_PROGRAM),
                split_delta,
            ),
        ]);
        evidence
    };

    fixture
        .provider
        .set_confirmed(signature, Some(evidence_with(primary_amount, split_amount)));
    assert!(matches!(
        observe(&fixture, prepared.broadcast()).await,
        Observation::Confirmed { .. }
    ));

    fixture.provider.set_confirmed(
        signature,
        Some(evidence_with(primary_amount + 1, split_amount)),
    );
    assert!(
        matches!(
            observe(&fixture, prepared.broadcast()).await,
            Observation::Confirmed { .. }
        ),
        "primary overpayment is allowed"
    );

    fixture.provider.set_confirmed(
        signature,
        Some(evidence_with(primary_amount, split_amount + 1)),
    );
    assert_post_settlement_failure(observe(&fixture, prepared.broadcast()).await);

    fixture
        .provider
        .set_confirmed(signature, Some(evidence_with(primary_amount, 0)));
    assert_post_settlement_failure(observe(&fixture, prepared.broadcast()).await);
}

#[tokio::test]
async fn observe_smart_creation_must_match_the_transfer_token_program() {
    let fixture = smart_creation_fixture();
    let prepared = prepared(&fixture).await;
    let signature = prepared_signature(&prepared);
    fixture
        .provider
        .set_status(signature, Some(confirmed_status()));
    fixture.provider.set_confirmed(
        signature,
        Some(smart_evidence(
            &fixture,
            Some(correct_creation_groups(&fixture.ctx)),
        )),
    );
    assert!(matches!(
        observe(&fixture, prepared.broadcast()).await,
        Observation::Confirmed { .. }
    ));

    let token2022_ata = associated_token_address(
        &fixture.ctx.merchant,
        &fixture.ctx.mint,
        &TOKEN_2022_PROGRAM,
    )
    .unwrap();
    let mismatched = smart_evidence(
        &fixture,
        Some(vec![parsed_transfer_group(
            3,
            TOKEN_2022_PROGRAM,
            fixture.ctx.payer_ata(),
            fixture.ctx.mint,
            token2022_ata,
            fixture.ctx.payer_address(),
            fixture.ctx.amount,
        )]),
    );
    fixture.provider.set_confirmed(signature, Some(mismatched));
    assert_post_settlement_failure(observe(&fixture, prepared.broadcast()).await);
}

#[tokio::test]
async fn observe_smart_reconciliation_does_not_depend_on_current_smart_config() {
    let fixture = smart_fixture();
    let prepared = prepared(&fixture).await;
    script_status_and_evidence(&fixture, &prepared, Some(correct_smart_evidence(&fixture)));

    let provider: Arc<dyn Provider> = Arc::<FakeProvider>::clone(&fixture.provider);
    let submitter: Arc<dyn Submitter> = Arc::<FakeSubmitter>::clone(&fixture.submitter);
    let clock: Arc<dyn Clock> = Arc::<ManualClock>::clone(&fixture.clock);
    let verifier = Arc::new(Verifier::new(
        devnet(),
        Arc::clone(&provider),
        vec![fixture.ctx.fee_address()],
        Policy::default(),
    ));
    let restarted =
        ExactSvmSettlement::new(verifier, provider, submitter, clock, Commitment::Confirmed);
    let observation = restarted
        .observe(prepared.broadcast(), &fixture.request, &context(START))
        .await
        .unwrap();
    assert!(matches!(observation, Observation::Confirmed { .. }));
}

#[tokio::test]
async fn broken_payload_is_rejected_before_observation() {
    let fixture = smart_fixture();
    let prepared = prepared(&fixture).await;
    script_status_and_evidence(&fixture, &prepared, Some(correct_smart_evidence(&fixture)));
    let mut broken = fixture.request.clone();
    broken.payment_payload.payload.insert(
        "transaction".to_owned(),
        serde_json::Value::String("not base64".to_owned()),
    );

    assert!(fixture.settlement.key(&broken).is_err());
    assert!(
        !fixture
            .settlement
            .matches_request(&broken, prepared.broadcast())
            .unwrap()
    );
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
async fn valid_until_uses_payment_timeout() {
    let fixture = fixture();
    let valid_until = fixture.settlement.valid_until(&fixture.request).unwrap();
    assert_eq!(
        valid_until.as_secs(),
        START + fixture.request.payment_requirements.max_timeout_seconds
    );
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
            context: None,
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
            slot: 7,
            commitment: Commitment::Processed,
            error: None,
        }),
    );
    assert_eq!(
        observe(&fixture, prepared.broadcast()).await,
        Observation::NotYet
    );
}

#[tokio::test]
async fn observe_no_status_at_or_before_bound_is_not_yet() {
    let fixture = fixture();
    let prepared = prepared(&fixture).await;
    fixture.provider.set_height(Commitment::Finalized, 250);
    assert_eq!(
        observe(&fixture, prepared.broadcast()).await,
        Observation::NotYet
    );
}

#[tokio::test]
async fn no_status_remains_pending_after_expiry_and_restart() {
    let fixture = fixture();
    let prepared = prepared(&fixture).await;
    fixture.provider.set_height(Commitment::Finalized, 251);
    assert_eq!(
        observe(&fixture, prepared.broadcast()).await,
        Observation::NotYet
    );
    let fresh = facilitator(&fixture);
    assert_eq!(
        fresh
            .settlement()
            .observe(prepared.broadcast(), &fixture.request, &context(START))
            .await
            .unwrap(),
        Observation::NotYet
    );
    assert!(
        !fixture
            .provider
            .calls()
            .iter()
            .any(|s| s.starts_with("height:"))
    );
}

#[tokio::test]
async fn observe_unknown_signature_is_not_yet_without_a_height_read() {
    let fixture = fixture();
    let original = prepared(&fixture).await;
    let before = fixture.provider.calls().len();
    let mut unknown = original.broadcast().clone();
    unknown.tx = TxRef::new(unique_signature(3).to_string()).unwrap();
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
    let mut tx = prepared(&fixture).await.broadcast().clone();
    let before = fixture.provider.calls().len();
    tx.tx = TxRef::new("not-a-signature").unwrap();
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
            slot: 7,
            commitment: Commitment::Confirmed,
            error: Some(ChainError::Other),
        }),
    );
    let Observation::Failed(rejection) = observe(&fixture, prepared.broadcast()).await else {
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
        observe(&fixture, prepared.broadcast()).await,
        Observation::NotYet
    );
    let calls = fixture.provider.calls();
    assert_eq!(calls.len() - before, 1, "{calls:?}");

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
        slot: 7,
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
        slot: 7,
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
        slot: 7,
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
        slot: 7,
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
fn core_settle_expiry_without_status_stays_pending() {
    let fixture = fixture();
    fixture.provider.set_height(Commitment::Finalized, 251);
    let ledger = fixture_ledger(&fixture);
    let response = run_core_settle(&fixture, ledger, UnixTime::from_secs(START + 30));
    assert!(!response.success);
    assert_eq!(
        response.error_reason.as_deref(),
        Some(ErrorCode::SettlementPending.as_str())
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
        slot: 7,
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
            units_consumed: 1,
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
        units_consumed: 1,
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

async fn retry(
    f: &Fixture,
    ledger: &dyn SettlementLedger,
    claim: Option<&ClaimantKey>,
    seconds: u64,
) -> SettleResponse {
    settle::settle(
        &f.request,
        claim,
        f.settlement.as_ref(),
        ledger,
        f.clock.as_ref(),
        f.clock.as_ref(),
        f.clock.now().saturating_add(Duration::from_secs(seconds)),
        backoff(),
    )
    .await
    .unwrap()
}

#[cfg(not(target_arch = "wasm32"))]
#[tokio::test]
async fn sqlite_restart_keeps_the_first_terms_and_path_for_every_claimant() {
    use r402_ledger_sqlite::{Options, SqliteLedger};
    let mut f = smart_fixture();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger.db");
    let owner = ClaimantKey::new("first").unwrap();
    let other = ClaimantKey::new("other").unwrap();
    let ledger =
        SqliteLedger::open(&path, Options::new(1), Arc::<ManualClock>::clone(&f.clock)).unwrap();
    let pending = retry(&f, &ledger, Some(&owner), 0).await;
    assert_eq!(
        pending.error_reason.as_deref(),
        Some(ErrorCode::SettlementPending.as_str())
    );
    drop(ledger);
    f.clock.advance(Duration::from_secs(3600));
    let ledger =
        SqliteLedger::open(&path, Options::new(1), Arc::<ManualClock>::clone(&f.clock)).unwrap();
    assert_eq!(ledger.sweep(1).await.unwrap(), 0);
    f.settlement = Arc::new(ExactSvmSettlement::new(
        Arc::new(Verifier::new(
            devnet(),
            Arc::<FakeProvider>::clone(&f.provider),
            vec![unique(42)],
            Policy::default(),
        )),
        Arc::<FakeProvider>::clone(&f.provider),
        Arc::<FakeSubmitter>::clone(&f.submitter),
        Arc::<ManualClock>::clone(&f.clock),
        Commitment::Finalized,
    ));
    let original = f.request.clone();
    let calls = f.provider.calls();
    for change in 0..6 {
        f.request = original.clone();
        let r = &mut f.request.payment_requirements;
        match change {
            0 | 1 => r.amount = (f.ctx.amount - 1).into(),
            2 => r.amount = (f.ctx.amount + 1).into(),
            3 => r.pay_to = unique(31).to_string(),
            4 => {
                r.extra
                    .as_mut()
                    .unwrap()
                    .insert("feePayer".into(), serde_json::json!(unique(32).to_string()));
            }
            _ => r.max_timeout_seconds += 1,
        }
        if change != 0 {
            f.request.payment_payload.accepted = r.clone();
        }
        for claimant in [Some(&owner), Some(&other), None] {
            let answer = retry(&f, &ledger, claimant, 1).await;
            assert_eq!(
                answer.error_reason.as_deref(),
                Some(ErrorCode::DuplicateSettlement.as_str())
            );
            assert_eq!(answer.transaction, pending.transaction);
        }
    }
    assert_eq!(calls, f.provider.calls());
    f.request = original;
    f.provider.set_default_status(Some(confirmed_status()));
    f.provider
        .set_default_confirmed(Some(correct_smart_evidence(&f)));
    let foreign = retry(&f, &ledger, Some(&other), 1).await;
    assert_eq!(
        foreign.error_reason.as_deref(),
        Some(ErrorCode::DuplicateSettlement.as_str())
    );
    let answer = retry(&f, &ledger, Some(&owner), 1).await;
    assert!(answer.success);
    assert_eq!(answer.transaction, pending.transaction);
    assert_eq!(answer.payer, pending.payer);
    f.request.payment_requirements.amount = 1u64.into();
    f.request.payment_payload.accepted = f.request.payment_requirements.clone();
    let altered = retry(&f, &ledger, Some(&owner), 1).await;
    assert_eq!(
        altered.error_reason.as_deref(),
        Some(ErrorCode::DuplicateSettlement.as_str())
    );
    assert_eq!(altered.transaction, pending.transaction);
    assert_eq!(f.submitter.sign_calls(), 1);
    assert_eq!(f.submitter.send_calls(), 1);
}

#[tokio::test]
async fn keyless_split_retries_finish_once_and_never_retry_missing_legs() {
    for paid in [false, true] {
        let (f, owner, primary, split) = smart_split_fixture();
        let ledger = fixture_ledger(&f);
        let pending = retry(&f, ledger.as_ref(), None, 0).await;
        f.clock.advance(Duration::from_secs(3600));
        let mut groups = correct_split_groups(&f.ctx, owner, primary, split);
        if !paid {
            groups[0].instructions.pop();
        }
        f.provider.set_default_status(Some(confirmed_status()));
        f.provider
            .set_default_confirmed(Some(smart_evidence(&f, Some(groups))));
        f.provider.set_interleave(true);
        let (left, right) = tokio::join!(
            retry(&f, ledger.as_ref(), None, 1),
            retry(&f, ledger.as_ref(), None, 1)
        );
        assert_eq!(left.transaction, pending.transaction);
        assert_eq!(right.transaction, pending.transaction);
        assert_split_results(left, right, paid);
        assert_eq!(f.submitter.send_calls(), 1);
    }
}

#[tokio::test]
async fn finalized_failure_is_reclaimable_only_after_expiry() {
    for commitment in [Commitment::Confirmed, Commitment::Finalized] {
        let f = fixture();
        let ledger = fixture_ledger(&f);
        let key = f.settlement.key(&f.request).unwrap();
        f.provider.set_default_status(Some(SignatureStatus {
            slot: 7,
            commitment,
            error: Some(ChainError::Other),
        }));
        let failed = retry(&f, ledger.as_ref(), None, 1).await;
        assert_eq!(
            failed.error_reason.as_deref(),
            Some(SvmErrorCode::TransactionFailed.as_str())
        );
        assert!(matches!(
            ledger
                .reserve(&key, None, Duration::from_secs(1))
                .await
                .unwrap(),
            Reservation::Settled { .. }
        ));
        f.clock.advance(Duration::from_secs(3600));
        let reservation = ledger
            .reserve(&key, None, Duration::from_secs(1))
            .await
            .unwrap();
        assert_eq!(
            matches!(reservation, Reservation::Acquired(_)),
            commitment == Commitment::Finalized
        );
    }
}

#[tokio::test]
async fn contradictory_identity_never_becomes_a_payment_result() {
    let f = smart_fixture();
    let prepared = prepared(&f).await;
    for field in 0..3 {
        let mut e = correct_smart_evidence(&f);
        match field {
            0 => e.slot += 1,
            1 => e.message_hash = Hash::new_from_array([91; 32]),
            _ => e.account_keys.swap(0, 1),
        }
        script_status_and_evidence(&f, &prepared, Some(e));
        assert!(
            f.settlement
                .observe(prepared.broadcast(), &f.request, &context(START))
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn balance_rows_must_be_unique_consistent_and_prove_the_starting_amount() {
    let f = smart_creation_fixture();
    let prepared = prepared(&f).await;
    let mut e = smart_evidence(&f, None);
    let i = evidence_index(&e, f.ctx.merchant_ata());
    let row = token_balance(
        i,
        f.ctx.mint,
        Some(f.ctx.merchant),
        Some(TOKEN_PROGRAM),
        f.ctx.amount,
    );
    e.post_token_balances = Some(vec![row]);
    e.pre_token_balances = Some(Vec::new());
    let sig = script_status_and_evidence(&f, &prepared, Some(e.clone()));
    assert_eq!(observe(&f, prepared.broadcast()).await, Observation::NotYet);
    e.pre_balances = Some(vec![0; e.account_keys.len()]);
    f.provider.set_confirmed(sig, Some(e.clone()));
    assert!(matches!(
        observe(&f, prepared.broadcast()).await,
        Observation::Confirmed { .. }
    ));
    for field in 0..4 {
        let mut bad = row;
        match field {
            0 => bad.owner = Some(unique(44)),
            1 => bad.program = Some(TOKEN_2022_PROGRAM),
            2 => bad.mint = unique(45),
            _ => {}
        }
        let mut rows = vec![bad];
        if field == 3 {
            rows.push(row);
        }
        e.pre_token_balances = Some(rows);
        f.provider.set_confirmed(sig, Some(e.clone()));
        assert_post_settlement_failure(observe(&f, prepared.broadcast()).await);
    }
}

#[tokio::test]
async fn signed_preflight_cannot_exceed_the_authorized_budget() {
    let f = smart_fixture();
    let mut simulation = successful_simulation(Vec::new());
    simulation.units_consumed = 100_001;
    f.provider.set_signed_simulation(simulation);
    let rejection = f
        .settlement
        .prepare(&f.request, &context(START))
        .await
        .unwrap()
        .unwrap_err();
    assert!(rejection.is(&SvmErrorCode::SmartWalletComputeUnitsTooHigh));
    assert_eq!(f.submitter.sign_calls(), 1);
    assert_eq!(f.submitter.send_calls(), 0);
}

fn assert_split_results(left: SettleResponse, right: SettleResponse, paid: bool) {
    if paid {
        assert_ne!(left.success, right.success);
        let loser = if left.success { right } else { left };
        assert_eq!(
            loser.error_reason.as_deref(),
            Some(ErrorCode::DuplicateSettlement.as_str())
        );
    } else {
        for answer in [left, right] {
            assert_eq!(
                answer.error_reason.as_deref(),
                Some(SvmErrorCode::PostSettlementTransferNotConfirmed.as_str())
            );
        }
    }
}

#[tokio::test]
async fn token_2022_can_be_the_only_paid_candidate_with_both_atas_present() {
    let ctx = Ctx::new();
    let src =
        associated_token_address(&ctx.payer_address(), &ctx.mint, &TOKEN_2022_PROGRAM).unwrap();
    let dst = associated_token_address(&ctx.merchant, &ctx.mint, &TOKEN_2022_PROGRAM).unwrap();
    let mut wrapper = wrapper_instruction(&ctx, SmartWalletPolicy::default().allowed_programs[0]);
    wrapper.accounts.extend([
        AccountMeta::new(src, false),
        AccountMeta::new(dst, false),
        AccountMeta::new_readonly(TOKEN_2022_PROGRAM, false),
    ]);
    let transaction = encoded(&ctx, &[limit(100_000), price(1), wrapper, ctx.memo()], true);
    let request = payment_request(&ctx, transaction);
    let group = parsed_transfer_group(
        2,
        TOKEN_2022_PROGRAM,
        src,
        ctx.mint,
        dst,
        ctx.payer_address(),
        ctx.amount,
    );
    let f = fixture_parts(
        ctx,
        request,
        SendAnswer::Accepted,
        Policy {
            smart_wallet: Some(SmartWalletPolicy::default()),
            ..Policy::default()
        },
    );
    f.provider
        .set_unsigned_simulation(successful_simulation(vec![group]));
    let prepared = prepared(&f).await;
    let mut e = smart_evidence(&f, None);
    let i = evidence_index(&e, dst);
    let j = evidence_index(&e, f.ctx.merchant_ata());
    let row = |index, program, amount| {
        token_balance(
            index,
            f.ctx.mint,
            Some(f.ctx.merchant),
            Some(program),
            amount,
        )
    };
    e.pre_token_balances = Some(vec![row(i, TOKEN_2022_PROGRAM, 10)]);
    e.post_token_balances = Some(vec![row(i, TOKEN_2022_PROGRAM, 10 + f.ctx.amount)]);
    let sig = script_status_and_evidence(&f, &prepared, Some(e.clone()));
    assert!(matches!(
        observe(&f, prepared.broadcast()).await,
        Observation::Confirmed { .. }
    ));
    e.pre_token_balances
        .as_mut()
        .unwrap()
        .push(row(j, TOKEN_PROGRAM, 0));
    e.post_token_balances
        .as_mut()
        .unwrap()
        .push(row(j, TOKEN_PROGRAM, f.ctx.amount));
    f.provider.set_confirmed(sig, Some(e));
    assert_post_settlement_failure(observe(&f, prepared.broadcast()).await);
}

#[tokio::test]
async fn confirmed_split_cannot_add_an_unchecked_asset_transfer() {
    let (f, owner, primary, split) = smart_split_fixture();
    let prepared = prepared(&f).await;
    let mut groups = correct_split_groups(&f.ctx, owner, primary, split);
    groups[0]
        .instructions
        .push(r402_svm::provider::InnerInstruction::Resolved {
            program_id: TOKEN_PROGRAM,
            accounts: vec![
                f.ctx.payer_ata(),
                f.ctx.merchant_ata(),
                f.ctx.payer_address(),
            ],
            data: [&[3][..], &1u64.to_le_bytes()].concat(),
        });
    script_status_and_evidence(&f, &prepared, Some(smart_evidence(&f, Some(groups))));
    assert_post_settlement_failure(observe(&f, prepared.broadcast()).await);
}

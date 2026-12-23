//! Simulation-based smart-wallet verification behaviour.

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

use common::{
    Ctx, FakeProvider, assemble, create_idempotent, devnet, encoded, good_instructions, limit,
    lookup_account_data, parsed_transfer, parsed_transfer_group, payment_request, price,
    successful_simulation, unique, wrapper_instruction,
};
use r402_core::amount::Amount;
use r402_core::error::Rejection;
use r402_core::wire::{PaymentRequest, PaymentRequirements};
use r402_svm::error::SvmErrorCode;
use r402_svm::inspect::InstructionIdentity;
use r402_svm::programs::{
    COMPUTE_BUDGET_PROGRAM, LIGHTHOUSE_PROGRAM, LOOKUP_TABLE_PROGRAM, TOKEN_2022_PROGRAM,
    TOKEN_PROGRAM, associated_token_address, encode_compute_unit_limit, encode_compute_unit_price,
};
use r402_svm::provider::{
    Account, ChainError, InnerInstruction, InnerInstructionGroup, LatestBlockhash, Simulation,
};
use r402_svm::verify::{Checked, Policy, SmartWalletPolicy, VerificationEvidence, Verifier};
use r402_svm::wire::{ExactSvmExtra, ExactSvmPayload, Split};
use solana_address::Address;
use solana_hash::Hash;
use solana_transaction::{AccountMeta, Instruction};

struct SmartFixture {
    ctx: Ctx,
    provider: Arc<FakeProvider>,
    request: PaymentRequest,
    wallet: Address,
}

fn wallet_program() -> Address {
    SmartWalletPolicy::default().allowed_programs[0]
}

fn correct_group(ctx: &Ctx, index: u8, amount: u64) -> InnerInstructionGroup {
    parsed_transfer_group(
        index,
        TOKEN_PROGRAM,
        ctx.payer_ata(),
        ctx.mint,
        ctx.merchant_ata(),
        ctx.payer_address(),
        amount,
    )
}

fn leg_group(
    ctx: &Ctx,
    index: u8,
    program: Address,
    owner: Address,
    amount: u64,
    authority: Address,
) -> InnerInstructionGroup {
    let destination = associated_token_address(&owner, &ctx.mint, &program).unwrap();
    parsed_transfer_group(
        index,
        program,
        ctx.payer_ata(),
        ctx.mint,
        destination,
        authority,
        amount,
    )
}

fn merge_groups(index: u8, groups: Vec<InnerInstructionGroup>) -> InnerInstructionGroup {
    InnerInstructionGroup {
        index,
        instructions: groups
            .into_iter()
            .flat_map(|group| group.instructions)
            .collect(),
    }
}

fn token_allowing_policy() -> SmartWalletPolicy {
    let mut policy = SmartWalletPolicy::default();
    policy.allowed_programs.push(TOKEN_PROGRAM);
    policy
}

fn correct_simulation_at(ctx: &Ctx, index: u8) -> Simulation {
    successful_simulation(vec![correct_group(ctx, index, ctx.amount)])
}

fn correct_simulation(ctx: &Ctx) -> Simulation {
    correct_simulation_at(ctx, 2)
}

fn wrapper_instructions(ctx: &Ctx, wallet: Address) -> Vec<Instruction> {
    vec![
        limit(100_000),
        price(1),
        wrapper_instruction(ctx, wallet),
        ctx.memo(),
    ]
}

fn fixture_with(ctx: Ctx, instructions: &[Instruction], simulation: Simulation) -> SmartFixture {
    let wallet = wallet_program();
    let transaction = encoded(&ctx, instructions, true);
    let provider = Arc::new(FakeProvider::new(LatestBlockhash {
        blockhash: Hash::new_from_array([9; 32]),
        last_valid_block_height: 100,
    }));
    provider.add_happy_accounts(&ctx);
    provider.set_unsigned_simulation(simulation);
    let request = payment_request(&ctx, transaction);
    SmartFixture {
        ctx,
        provider,
        request,
        wallet,
    }
}

fn good_fixture(ctx: Ctx, instructions: &[Instruction]) -> SmartFixture {
    let simulation = correct_simulation(&ctx);
    fixture_with(ctx, instructions, simulation)
}

fn basic_fixture() -> SmartFixture {
    let ctx = Ctx::new();
    let wallet = wallet_program();
    let instructions = wrapper_instructions(&ctx, wallet);
    let simulation = correct_simulation(&ctx);
    fixture_with(ctx, &instructions, simulation)
}

fn static_fixture_with_simulation(simulation: Simulation) -> SmartFixture {
    let ctx = Ctx::new();
    let instructions = good_instructions(&ctx);
    fixture_with(ctx, &instructions, simulation)
}

fn verifier_with_policy(fixture: &SmartFixture, policy: Policy) -> Verifier {
    let provider: Arc<dyn r402_svm::provider::Provider> =
        Arc::<FakeProvider>::clone(&fixture.provider);
    Verifier::new(devnet(), provider, vec![fixture.ctx.fee_address()], policy)
}

fn smart_verifier(fixture: &SmartFixture, smart_wallet: SmartWalletPolicy) -> Verifier {
    let policy = Policy {
        smart_wallet: Some(smart_wallet),
        ..Policy::default()
    };
    verifier_with_policy(fixture, policy)
}

async fn checked_with(fixture: &SmartFixture, smart_wallet: SmartWalletPolicy) -> Checked {
    smart_verifier(fixture, smart_wallet)
        .check(&fixture.request)
        .await
        .unwrap()
        .unwrap()
}

async fn rejection_with(fixture: &SmartFixture, smart_wallet: SmartWalletPolicy) -> Rejection {
    smart_verifier(fixture, smart_wallet)
        .check(&fixture.request)
        .await
        .unwrap()
        .unwrap_err()
}

async fn run_wrapper_simulation_with_signers(
    make_simulation: impl FnOnce(&Ctx) -> Simulation,
    extra_signers: Vec<Address>,
) -> (SmartFixture, Result<Checked, Rejection>) {
    let ctx = Ctx::new();
    let wallet = wallet_program();
    let mut instructions = wrapper_instructions(&ctx, wallet);
    let ata = associated_token_address(&ctx.merchant, &ctx.mint, &TOKEN_2022_PROGRAM).unwrap();
    instructions[2].accounts.extend([
        AccountMeta::new(ata, false),
        AccountMeta::new_readonly(TOKEN_2022_PROGRAM, false),
    ]);
    let simulation = make_simulation(&ctx);
    let fixture = fixture_with(ctx, &instructions, simulation);
    let provider: Arc<dyn r402_svm::provider::Provider> =
        Arc::<FakeProvider>::clone(&fixture.provider);
    let policy = Policy {
        smart_wallet: Some(SmartWalletPolicy::default()),
        ..Policy::default()
    };
    let mut signers = vec![fixture.ctx.fee_address()];
    signers.extend(extra_signers);
    let result = Verifier::new(devnet(), provider, signers, policy)
        .check(&fixture.request)
        .await
        .unwrap();
    (fixture, result)
}

async fn run_wrapper_simulation(
    make_simulation: impl FnOnce(&Ctx) -> Simulation,
) -> (SmartFixture, Result<Checked, Rejection>) {
    run_wrapper_simulation_with_signers(make_simulation, Vec::new()).await
}

async fn expect_wrapper_rejection(
    make_simulation: impl FnOnce(&Ctx) -> Simulation,
    code: SvmErrorCode,
) -> SmartFixture {
    let (fixture, result) = run_wrapper_simulation(make_simulation).await;
    let rejection = result.unwrap_err();
    assert!(
        rejection.is(&code),
        "got {}, want {}",
        rejection.code(),
        code.as_str()
    );
    fixture
}

async fn run_split_case(
    make_simulation: impl FnOnce(&Ctx, Address, u64, u64) -> Simulation,
) -> (SmartFixture, Result<Checked, Rejection>) {
    let ctx = Ctx::new();
    let wallet = wallet_program();
    let mut instructions = wrapper_instructions(&ctx, wallet);
    let split_owner = unique(31);
    let split_ata = associated_token_address(&split_owner, &ctx.mint, &TOKEN_PROGRAM).unwrap();
    instructions[2]
        .accounts
        .push(AccountMeta::new(split_ata, false));
    let split_amount = 100_000_u64;
    let primary_amount = ctx.amount - split_amount;
    let simulation = make_simulation(&ctx, split_owner, primary_amount, split_amount);
    let mut fixture = fixture_with(ctx, &instructions, simulation);
    fixture.request = mutate_extra(fixture.request.clone(), |extra| {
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
    let result = verifier_with_policy(&fixture, policy)
        .check(&fixture.request)
        .await
        .unwrap();
    (fixture, result)
}

async fn expect_split_rejection(
    make_simulation: impl FnOnce(&Ctx, Address, u64, u64) -> Simulation,
    code: SvmErrorCode,
) {
    let (_fixture, result) = run_split_case(make_simulation).await;
    let rejection = result.unwrap_err();
    assert!(
        rejection.is(&code),
        "got {}, want {}",
        rejection.code(),
        code.as_str()
    );
}

fn smart_simulation_calls(fixture: &SmartFixture) -> usize {
    fixture
        .provider
        .calls()
        .iter()
        .filter(|call| call.as_str() == "simulate:false:true")
        .count()
}

fn mutate_extra(
    mut request: PaymentRequest,
    mutate: impl FnOnce(&mut ExactSvmExtra),
) -> PaymentRequest {
    let mut extra = ExactSvmExtra::parse(request.payment_requirements.extra.as_ref()).unwrap();
    mutate(&mut extra);
    request.payment_requirements.extra = Some(extra.to_object());
    request.payment_payload.accepted = request.payment_requirements.clone();
    request
}

fn mutate_requirements(
    mut request: PaymentRequest,
    mutate: impl FnOnce(&mut PaymentRequirements),
) -> PaymentRequest {
    mutate(&mut request.payment_requirements);
    request.payment_payload.accepted = request.payment_requirements.clone();
    request
}

fn smart_enabled_policy() -> Policy {
    Policy {
        smart_wallet: Some(SmartWalletPolicy::default()),
        ..Policy::default()
    }
}

async fn expect_static_terminal(
    fixture: &SmartFixture,
    request: &PaymentRequest,
    policy: Policy,
    code: SvmErrorCode,
) {
    let rejection = verifier_with_policy(fixture, policy)
        .check(request)
        .await
        .unwrap()
        .unwrap_err();
    assert!(
        rejection.is(&code),
        "got {}, want {}",
        rejection.code(),
        code.as_str()
    );
    assert_eq!(
        smart_simulation_calls(fixture),
        0,
        "terminal Path 1 failure must not reach Path 2"
    );
}

fn replace_transaction(mut request: PaymentRequest, transaction: String) -> PaymentRequest {
    request.payment_payload.payload = ExactSvmPayload { transaction }.to_object();
    request
}

/// req: SCHEME-EXACT-SVM-094
#[tokio::test]
async fn smart_wallet_allowlist_defaults_to_spec_programs() {
    let policy = SmartWalletPolicy::default();
    let expected: Vec<Address> = [
        "SQDS4ep65T869zMMBKyuUq6aD6EgTu8psMjkvj52pCf",
        "SMRTzfY6DfH5ik3TKiyLFfXexV8uSG3d2UksSCYdunG",
        "SWiGmQedKzMz1tiTqoJCWeGDnGXfNBp2PkXLkpCAtQo",
        "swigypWHEksbC64pWKwah1WTeh9JXwx8H1rJHLdbQMB",
        "GovER5Lthms3bLBqWub97yVrMmEogzX7xNjdXpPPCVZw",
        "CoREENxT6tW1HoK8ypY1SxRMZTcVPm7R94rH4PZNhX7d",
        "L2TExMFKdjpN9kozasaurPirfHy9P8sbXoAN1qA3S95",
    ]
    .into_iter()
    .map(|text| text.parse().unwrap())
    .collect();
    assert_eq!(policy.allowed_programs, expected);

    for program in &policy.allowed_programs {
        let ctx = Ctx::new();
        let instructions = wrapper_instructions(&ctx, *program);
        let fixture = good_fixture(ctx, &instructions);
        assert!(
            checked_with(&fixture, SmartWalletPolicy::default())
                .await
                .payer
                == fixture.ctx.payer_address()
        );
        assert_eq!(smart_simulation_calls(&fixture), 1);
    }

    let unlisted_ctx = Ctx::new();
    let unlisted = unique(201);
    let instructions = wrapper_instructions(&unlisted_ctx, unlisted);
    let fixture = good_fixture(unlisted_ctx, &instructions);
    let rejection = rejection_with(&fixture, SmartWalletPolicy::default()).await;
    assert!(rejection.is(&SvmErrorCode::SmartWalletProgramNotAllowed));
    assert_eq!(smart_simulation_calls(&fixture), 0);
}

/// req: SCHEME-EXACT-SVM-095
#[tokio::test]
async fn smart_wallet_disallowed_program_returns_program_not_allowed() {
    let ctx = Ctx::new();
    let instructions = wrapper_instructions(&ctx, unique(202));
    let fixture = good_fixture(ctx, &instructions);
    let rejection = rejection_with(&fixture, SmartWalletPolicy::default()).await;
    assert_eq!(
        rejection.code(),
        "invalid_exact_svm_smart_wallet_program_not_allowed"
    );
    assert_eq!(smart_simulation_calls(&fixture), 0);

    let ctx = Ctx::new();
    let instructions = vec![
        limit(450_000),
        price(1),
        wrapper_instruction(&ctx, unique(204)),
        ctx.memo(),
    ];
    let fixture = good_fixture(ctx, &instructions);
    let rejection = rejection_with(&fixture, SmartWalletPolicy::default()).await;
    assert!(
        rejection.is(&SvmErrorCode::ComputeLimitInstructionTooHigh),
        "the default-cap case keeps the original static error for a disallowed program: got {}",
        rejection.code()
    );
    assert_eq!(smart_simulation_calls(&fixture), 0);
}

/// req: SCHEME-EXACT-SVM-113
#[tokio::test]
async fn unknown_allowlisted_wrapper_falls_through_and_cpi_payment_verifies() {
    let fixture = basic_fixture();
    let checked = checked_with(&fixture, SmartWalletPolicy::default()).await;
    assert_eq!(checked.payer, fixture.ctx.payer_address());
    let VerificationEvidence::SmartWallet(inspection) = checked.evidence else {
        panic!("expected smart-wallet evidence");
    };
    assert_eq!(inspection.matched.len(), 1);
    assert_eq!(inspection.matched[0].amount, fixture.ctx.amount);
    assert_eq!(fixture.provider.calls(), vec!["simulate:false:true"]);
}

/// req: SCHEME-EXACT-SVM-144
#[tokio::test]
async fn allowlisted_wrapper_reaches_simulation() {
    let fixture = basic_fixture();
    assert!(
        checked_with(&fixture, SmartWalletPolicy::default())
            .await
            .payer
            == fixture.ctx.payer_address()
    );
    assert_eq!(fixture.provider.calls(), vec!["simulate:false:true"]);
}

/// req: SCHEME-EXACT-SVM-145
#[tokio::test]
async fn smart_wallet_memo_count_and_mismatch_mirror_path1() {
    for memo_instructions in [Vec::new(), vec![Ctx::new().memo(), Ctx::new().memo()]] {
        let ctx = Ctx::new();
        let wallet = wallet_program();
        let mut instructions = vec![limit(100_000), price(1), wrapper_instruction(&ctx, wallet)];
        instructions.extend(memo_instructions);
        let fixture = good_fixture(ctx, &instructions);
        let rejection = rejection_with(&fixture, SmartWalletPolicy::default()).await;
        assert!(rejection.is(&SvmErrorCode::MemoCount));
        assert_eq!(smart_simulation_calls(&fixture), 0);
    }

    let ctx = Ctx::new();
    let wallet = wallet_program();
    let mut wrong_memo = ctx.memo();
    wrong_memo.data = b"wrong".to_vec();
    let instructions = vec![
        limit(100_000),
        price(1),
        wrapper_instruction(&ctx, wallet),
        wrong_memo,
    ];
    let fixture = good_fixture(ctx, &instructions);
    let rejection = rejection_with(&fixture, SmartWalletPolicy::default()).await;
    assert!(rejection.is(&SvmErrorCode::MemoMismatch));
    assert_eq!(smart_simulation_calls(&fixture), 0);

    let good = basic_fixture();
    assert!(
        checked_with(&good, SmartWalletPolicy::default())
            .await
            .payer
            == good.ctx.payer_address()
    );
    assert_eq!(smart_simulation_calls(&good), 1);
}

/// req: SCHEME-EXACT-SVM-143
#[tokio::test]
async fn smart_wallet_compute_caps_are_enforced() {
    struct Case {
        data: Vec<u8>,
        code: SvmErrorCode,
    }
    for case in [
        Case {
            data: Vec::new(),
            code: SvmErrorCode::SmartWalletMalformedComputeBudget,
        },
        Case {
            data: vec![1],
            code: SvmErrorCode::SmartWalletUnsupportedComputeBudgetInstruction,
        },
        Case {
            data: vec![2, 1],
            code: SvmErrorCode::SmartWalletMalformedComputeLimit,
        },
        Case {
            data: vec![3, 1],
            code: SvmErrorCode::SmartWalletMalformedComputePrice,
        },
        Case {
            data: encode_compute_unit_limit(400_001).to_vec(),
            code: SvmErrorCode::SmartWalletComputeUnitsTooHigh,
        },
        Case {
            data: encode_compute_unit_price(50_001).to_vec(),
            code: SvmErrorCode::SmartWalletPriorityFeeTooHigh,
        },
    ] {
        let ctx = Ctx::new();
        let wallet = wallet_program();
        let discriminator = case.data.first().copied();
        let compute = Instruction {
            program_id: COMPUTE_BUDGET_PROGRAM,
            accounts: Vec::new(),
            data: case.data,
        };
        let second = if discriminator == Some(2) {
            price(1)
        } else {
            limit(100_000)
        };
        let instructions = vec![
            compute,
            second,
            wrapper_instruction(&ctx, wallet),
            ctx.memo(),
        ];
        let fixture = good_fixture(ctx, &instructions);
        let rejection = rejection_with(&fixture, SmartWalletPolicy::default()).await;
        assert!(
            rejection.is(&case.code),
            "got {} for {:?}",
            rejection.code(),
            case.code
        );
        assert_eq!(smart_simulation_calls(&fixture), 0);
    }

    let ctx = Ctx::new();
    let wallet = wallet_program();
    let instructions = vec![wrapper_instruction(&ctx, wallet), price(1), ctx.memo()];
    let simulation = correct_simulation_at(&ctx, 0);
    let fixture = fixture_with(ctx, &instructions, simulation);
    assert!(
        checked_with(
            &fixture,
            SmartWalletPolicy {
                max_compute_units: 403_000,
                ..SmartWalletPolicy::default()
            }
        )
        .await
        .payer
            == fixture.ctx.payer_address(),
        "missing compute instructions are allowed on Path 2"
    );

    let ctx = Ctx::new();
    let wallet = wallet_program();
    let instructions = vec![
        limit(450_000),
        price(1),
        wrapper_instruction(&ctx, wallet),
        ctx.memo(),
    ];
    let smart = SmartWalletPolicy {
        max_compute_units: 500_000,
        ..SmartWalletPolicy::default()
    };
    let fixture = good_fixture(ctx, &instructions);
    assert!(
        checked_with(&fixture, smart.clone()).await.payer == fixture.ctx.payer_address(),
        "the implicit static cap falls through to the smart-wallet cap"
    );

    let policy = Policy {
        max_compute_units: Some(400_000),
        smart_wallet: Some(smart),
        ..Policy::default()
    };
    let rejection = verifier_with_policy(&fixture, policy)
        .check(&fixture.request)
        .await
        .unwrap()
        .unwrap_err();
    assert!(rejection.is(&SvmErrorCode::ComputeLimitInstructionTooHigh));
}

/// The v1 compute-budget clause of requirement 143 is vacuous in this lane:
/// r402 rejects v1 before either verification path by explicit owner ruling
/// D17, so there is no v1 Path 2 budget normalization to exercise.
/// req: SCHEME-EXACT-SVM-143
#[tokio::test]
async fn v1_is_rejected_before_path_selection() {
    let ctx = Ctx::new();
    let message = solana_message::v1::Message::try_compile_with_config(
        &ctx.fee_address(),
        &good_instructions(&ctx),
        ctx.hash.clone(),
        solana_message::v1::TransactionConfig::empty(),
    )
    .unwrap();
    let tx = solana_transaction::versioned::VersionedTransaction::try_new(
        solana_message::VersionedMessage::V1(message),
        &[&ctx.fee, &ctx.payer],
    )
    .unwrap();
    let transaction = base64::Engine::encode(
        &base64::engine::general_purpose::STANDARD,
        wincode::serialize(&tx).unwrap(),
    );
    let fixture = basic_fixture();
    let request = replace_transaction(fixture.request.clone(), transaction);
    let rejection = smart_verifier(&fixture, SmartWalletPolicy::default())
        .check(&request)
        .await
        .unwrap()
        .unwrap_err();
    assert!(rejection.is(&SvmErrorCode::UnsupportedTransactionVersion));
    assert_eq!(smart_simulation_calls(&fixture), 0);
}

/// req: SCHEME-EXACT-SVM-148
#[tokio::test]
async fn single_payee_requires_exactly_one_matching_transfer() {
    let (_fixture, result) = run_wrapper_simulation(correct_simulation).await;
    assert!(result.is_ok(), "exact inner payment must verify");

    let (_fixture, result) = run_wrapper_simulation(|ctx| {
        successful_simulation(vec![correct_group(ctx, 2, ctx.amount + 1)])
    })
    .await;
    assert!(result.is_ok(), "primary overpayment must verify");

    let (_fixture, result) = run_wrapper_simulation(|ctx| {
        let destination =
            associated_token_address(&ctx.merchant, &ctx.mint, &TOKEN_2022_PROGRAM).unwrap();
        successful_simulation(vec![parsed_transfer_group(
            2,
            TOKEN_2022_PROGRAM,
            ctx.payer_ata(),
            ctx.mint,
            destination,
            ctx.payer_address(),
            ctx.amount,
        )])
    })
    .await;
    assert!(result.is_ok(), "Token-2022 payment must verify");

    expect_wrapper_rejection(
        |_ctx| successful_simulation(Vec::new()),
        SvmErrorCode::SmartWalletNoTransferInSimulation,
    )
    .await;
    expect_wrapper_rejection(
        |ctx| successful_simulation(vec![correct_group(ctx, 2, ctx.amount - 1)]),
        SvmErrorCode::SmartWalletTransferMismatch,
    )
    .await;
    expect_wrapper_rejection(
        |ctx| {
            successful_simulation(vec![parsed_transfer_group(
                2,
                TOKEN_PROGRAM,
                ctx.payer_ata(),
                unique(91),
                ctx.merchant_ata(),
                ctx.payer_address(),
                ctx.amount,
            )])
        },
        SvmErrorCode::SmartWalletTransferMismatch,
    )
    .await;
    expect_wrapper_rejection(
        |ctx| {
            successful_simulation(vec![parsed_transfer_group(
                2,
                TOKEN_PROGRAM,
                ctx.payer_ata(),
                ctx.mint,
                unique(92),
                ctx.payer_address(),
                ctx.amount,
            )])
        },
        SvmErrorCode::SmartWalletTransferMismatch,
    )
    .await;
    expect_wrapper_rejection(
        |ctx| {
            let mut group = correct_group(ctx, 2, ctx.amount);
            let duplicate = group.instructions[0].clone();
            group.instructions.push(duplicate);
            successful_simulation(vec![group])
        },
        SvmErrorCode::SmartWalletMultipleMatchingTransfers,
    )
    .await;

    let (_fixture, result) = run_wrapper_simulation(|ctx| {
        let mut group = correct_group(ctx, 2, ctx.amount);
        group.instructions.push(parsed_transfer(
            TOKEN_PROGRAM,
            ctx.payer_ata(),
            unique(93),
            unique(94),
            ctx.payer_address(),
            ctx.amount,
        ));
        successful_simulation(vec![group])
    })
    .await;
    assert!(result.is_ok(), "transfers of other mints must be ignored");

    let ctx = Ctx::new();
    let instructions = vec![
        limit(100_000),
        ctx.transfer(ctx.amount, ctx.decimals),
        ctx.memo(),
    ];
    let fixture = fixture_with(ctx, &instructions, successful_simulation(Vec::new()));
    assert!(
        checked_with(&fixture, token_allowing_policy()).await.payer == fixture.ctx.payer_address(),
        "a top-level transfer must count when Path 2 is reached"
    );

    let ctx = Ctx::new();
    let instructions = vec![
        limit(100_000),
        ctx.transfer(ctx.amount, ctx.decimals),
        ctx.memo(),
    ];
    let simulation = correct_simulation(&ctx);
    let fixture = fixture_with(ctx, &instructions, simulation);
    let rejection = rejection_with(&fixture, token_allowing_policy()).await;
    assert!(rejection.is(&SvmErrorCode::SmartWalletMultipleMatchingTransfers));
}

/// req: SCHEME-EXACT-SVM-149
#[tokio::test]
async fn sponsor_authority_on_any_observed_transfer_is_self_spend() {
    let sponsor = unique(120);
    let (fixture, result) = run_wrapper_simulation_with_signers(
        |ctx| {
            successful_simulation(vec![parsed_transfer_group(
                2,
                TOKEN_PROGRAM,
                ctx.payer_ata(),
                ctx.mint,
                ctx.merchant_ata(),
                sponsor,
                ctx.amount,
            )])
        },
        vec![sponsor],
    )
    .await;
    let rejection = result.unwrap_err();
    assert!(rejection.is(&SvmErrorCode::FeePayerTransferringFunds));
    assert_eq!(smart_simulation_calls(&fixture), 1);

    let (fixture, result) = run_wrapper_simulation_with_signers(
        |ctx| {
            let mut group = correct_group(ctx, 2, ctx.amount);
            group.instructions.insert(
                0,
                parsed_transfer(
                    TOKEN_PROGRAM,
                    ctx.payer_ata(),
                    unique(95),
                    unique(96),
                    sponsor,
                    1,
                ),
            );
            successful_simulation(vec![group])
        },
        vec![sponsor],
    )
    .await;
    let rejection = result.unwrap_err();
    assert!(rejection.is(&SvmErrorCode::FeePayerTransferringFunds));
    assert_eq!(smart_simulation_calls(&fixture), 1);

    let ctx = Ctx::new();
    let transfer = ctx.transfer_to(
        ctx.merchant_ata(),
        ctx.amount,
        ctx.decimals,
        ctx.fee_address(),
        ctx.mint,
        TOKEN_PROGRAM,
    );
    let mut memo = ctx.memo();
    memo.accounts
        .push(AccountMeta::new_readonly(ctx.payer_address(), true));
    let instructions = vec![limit(100_000), transfer, memo];
    let fixture = fixture_with(ctx, &instructions, successful_simulation(Vec::new()));
    let rejection = rejection_with(&fixture, token_allowing_policy()).await;
    assert!(rejection.is(&SvmErrorCode::FeePayerTransferringFunds));
    assert_eq!(smart_simulation_calls(&fixture), 0);
}

/// req: SCHEME-EXACT-SVM-150
#[allow(clippy::too_many_lines, reason = "parameterized requirement matrix")]
#[tokio::test]
async fn split_legs_require_distinct_exact_transfers() {
    let (_fixture, result) = run_split_case(|ctx, split_owner, primary, split| {
        successful_simulation(vec![merge_groups(
            2,
            vec![
                leg_group(
                    ctx,
                    2,
                    TOKEN_PROGRAM,
                    ctx.merchant,
                    primary,
                    ctx.payer_address(),
                ),
                leg_group(
                    ctx,
                    2,
                    TOKEN_PROGRAM,
                    split_owner,
                    split,
                    ctx.payer_address(),
                ),
            ],
        )])
    })
    .await;
    let checked = result.unwrap();
    let VerificationEvidence::SmartWallet(inspection) = checked.evidence else {
        panic!("expected smart-wallet evidence");
    };
    assert_eq!(inspection.matched.len(), 2);

    let (_fixture, result) = run_split_case(|ctx, split_owner, primary, split| {
        successful_simulation(vec![merge_groups(
            2,
            vec![
                leg_group(
                    ctx,
                    2,
                    TOKEN_PROGRAM,
                    ctx.merchant,
                    primary + 1,
                    ctx.payer_address(),
                ),
                leg_group(
                    ctx,
                    2,
                    TOKEN_PROGRAM,
                    split_owner,
                    split,
                    ctx.payer_address(),
                ),
            ],
        )])
    })
    .await;
    assert!(result.is_ok(), "primary overpayment is allowed in a split");

    expect_split_rejection(
        |ctx, _split_owner, primary, _split| {
            successful_simulation(vec![leg_group(
                ctx,
                2,
                TOKEN_PROGRAM,
                ctx.merchant,
                primary,
                ctx.payer_address(),
            )])
        },
        SvmErrorCode::SplitLegUnmatched,
    )
    .await;

    expect_split_rejection(
        |ctx, split_owner, primary, split| {
            successful_simulation(vec![merge_groups(
                2,
                vec![
                    leg_group(
                        ctx,
                        2,
                        TOKEN_PROGRAM,
                        ctx.merchant,
                        primary,
                        ctx.payer_address(),
                    ),
                    leg_group(
                        ctx,
                        2,
                        TOKEN_PROGRAM,
                        split_owner,
                        split,
                        ctx.payer_address(),
                    ),
                    leg_group(
                        ctx,
                        2,
                        TOKEN_PROGRAM,
                        split_owner,
                        split,
                        ctx.payer_address(),
                    ),
                ],
            )])
        },
        SvmErrorCode::SmartWalletMultipleMatchingTransfers,
    )
    .await;

    expect_split_rejection(
        |ctx, split_owner, primary, split| {
            let mut group = merge_groups(
                2,
                vec![
                    leg_group(
                        ctx,
                        2,
                        TOKEN_PROGRAM,
                        ctx.merchant,
                        primary,
                        ctx.payer_address(),
                    ),
                    leg_group(
                        ctx,
                        2,
                        TOKEN_PROGRAM,
                        split_owner,
                        split,
                        ctx.payer_address(),
                    ),
                ],
            );
            group.instructions.push(parsed_transfer(
                TOKEN_PROGRAM,
                ctx.payer_ata(),
                ctx.mint,
                unique(97),
                ctx.payer_address(),
                1,
            ));
            successful_simulation(vec![group])
        },
        SvmErrorCode::SplitUnexpectedTransfer,
    )
    .await;

    for delta in [-1_i64, 1_i64] {
        expect_split_rejection(
            |ctx, split_owner, primary, split| {
                let amount = split.checked_add_signed(delta).unwrap();
                successful_simulation(vec![merge_groups(
                    2,
                    vec![
                        leg_group(
                            ctx,
                            2,
                            TOKEN_PROGRAM,
                            ctx.merchant,
                            primary,
                            ctx.payer_address(),
                        ),
                        leg_group(
                            ctx,
                            2,
                            TOKEN_PROGRAM,
                            split_owner,
                            amount,
                            ctx.payer_address(),
                        ),
                    ],
                )])
            },
            SvmErrorCode::SplitUnexpectedTransfer,
        )
        .await;
    }

    expect_split_rejection(
        |ctx, split_owner, primary, split| {
            successful_simulation(vec![merge_groups(
                2,
                vec![
                    leg_group(
                        ctx,
                        2,
                        TOKEN_PROGRAM,
                        ctx.merchant,
                        primary,
                        ctx.payer_address(),
                    ),
                    leg_group(
                        ctx,
                        2,
                        TOKEN_2022_PROGRAM,
                        split_owner,
                        split,
                        ctx.payer_address(),
                    ),
                ],
            )])
        },
        SvmErrorCode::SplitLegUnmatched,
    )
    .await;

    expect_split_rejection(
        |ctx, split_owner, primary, split| {
            successful_simulation(vec![merge_groups(
                2,
                vec![
                    leg_group(
                        ctx,
                        2,
                        TOKEN_PROGRAM,
                        ctx.merchant,
                        primary,
                        ctx.payer_address(),
                    ),
                    leg_group(ctx, 2, TOKEN_PROGRAM, split_owner, split, unique(98)),
                ],
            )])
        },
        SvmErrorCode::SplitAuthorityMismatch,
    )
    .await;

    let (_fixture, result) = run_split_case(|ctx, split_owner, primary, split| {
        let mut group = merge_groups(
            2,
            vec![
                leg_group(
                    ctx,
                    2,
                    TOKEN_PROGRAM,
                    ctx.merchant,
                    primary,
                    ctx.payer_address(),
                ),
                leg_group(
                    ctx,
                    2,
                    TOKEN_PROGRAM,
                    split_owner,
                    split,
                    ctx.payer_address(),
                ),
            ],
        );
        group.instructions.push(parsed_transfer(
            TOKEN_PROGRAM,
            ctx.payer_ata(),
            unique(99),
            unique(100),
            ctx.payer_address(),
            split,
        ));
        successful_simulation(vec![group])
    })
    .await;
    assert!(
        result.is_ok(),
        "non-asset transfers must not affect split matching"
    );
}

/// req: SCHEME-EXACT-SVM-096
#[tokio::test]
async fn smart_wallet_allowlist_override_is_explicit() {
    let custom = unique(203);
    let ctx = Ctx::new();
    let instructions = wrapper_instructions(&ctx, custom);
    let fixture = good_fixture(ctx, &instructions);
    let override_policy = SmartWalletPolicy {
        allowed_programs: vec![custom],
        ..SmartWalletPolicy::default()
    };
    assert!(
        checked_with(&fixture, override_policy.clone()).await.payer == fixture.ctx.payer_address(),
        "an explicit custom program must be usable"
    );
    assert_eq!(smart_simulation_calls(&fixture), 1);

    let fixture = basic_fixture();
    let rejection = rejection_with(&fixture, override_policy).await;
    assert!(
        rejection.is(&SvmErrorCode::SmartWalletProgramNotAllowed),
        "a custom list replaces rather than extends the defaults"
    );
    assert_eq!(smart_simulation_calls(&fixture), 0);

    let fixture = basic_fixture();
    let empty = SmartWalletPolicy {
        allowed_programs: Vec::new(),
        ..SmartWalletPolicy::default()
    };
    let rejection = rejection_with(&fixture, empty).await;
    assert!(
        rejection.is(&SvmErrorCode::SmartWalletProgramNotAllowed),
        "an explicit empty list must not restore the defaults"
    );
    assert_eq!(smart_simulation_calls(&fixture), 0);
}

/// req: SCHEME-EXACT-SVM-151
#[allow(clippy::too_many_lines, reason = "parameterized requirement matrix")]
#[tokio::test]
async fn semantic_failures_never_fall_through() {
    let fixture = static_fixture_with_simulation(successful_simulation(Vec::new()));
    let request = mutate_requirements(fixture.request.clone(), |requirements| {
        requirements.amount = Amount::from(fixture_amount_plus_one(&fixture));
    });
    expect_static_terminal(
        &fixture,
        &request,
        smart_enabled_policy(),
        SvmErrorCode::AmountMismatch,
    )
    .await;

    let fixture = static_fixture_with_simulation(successful_simulation(Vec::new()));
    let request = mutate_requirements(fixture.request.clone(), |requirements| {
        requirements.asset = unique(140).to_string();
    });
    expect_static_terminal(
        &fixture,
        &request,
        smart_enabled_policy(),
        SvmErrorCode::MintMismatch,
    )
    .await;

    let fixture = static_fixture_with_simulation(successful_simulation(Vec::new()));
    let request = mutate_requirements(fixture.request.clone(), |requirements| {
        requirements.pay_to = unique(141).to_string();
    });
    expect_static_terminal(
        &fixture,
        &request,
        smart_enabled_policy(),
        SvmErrorCode::RecipientMismatch,
    )
    .await;

    let ctx = Ctx::new();
    let mut instructions = good_instructions(&ctx);
    instructions[3].data = b"wrong".to_vec();
    let fixture = fixture_with(ctx, &instructions, successful_simulation(Vec::new()));
    expect_static_terminal(
        &fixture,
        &fixture.request.clone(),
        smart_enabled_policy(),
        SvmErrorCode::MemoMismatch,
    )
    .await;

    let ctx = Ctx::new();
    let transfer = ctx.transfer_to(
        ctx.merchant_ata(),
        ctx.amount,
        ctx.decimals,
        ctx.fee_address(),
        ctx.mint,
        TOKEN_PROGRAM,
    );
    let mut memo = ctx.memo();
    memo.accounts
        .push(AccountMeta::new_readonly(ctx.payer_address(), true));
    let instructions = vec![limit(100_000), price(1), transfer, memo];
    let fixture = fixture_with(ctx, &instructions, successful_simulation(Vec::new()));
    expect_static_terminal(
        &fixture,
        &fixture.request.clone(),
        smart_enabled_policy(),
        SvmErrorCode::FeePayerTransferringFunds,
    )
    .await;

    let ctx = Ctx::new();
    let mut instructions = good_instructions(&ctx);
    instructions.insert(
        0,
        Instruction {
            program_id: LIGHTHOUSE_PROGRAM,
            accounts: Vec::new(),
            data: vec![1],
        },
    );
    let fixture = fixture_with(ctx, &instructions, successful_simulation(Vec::new()));
    expect_static_terminal(
        &fixture,
        &fixture.request.clone(),
        smart_enabled_policy(),
        SvmErrorCode::InvalidLighthouseInstruction,
    )
    .await;

    let ctx = Ctx::new();
    let mut instructions = good_instructions(&ctx);
    instructions.insert(
        0,
        Instruction {
            program_id: LIGHTHOUSE_PROGRAM,
            accounts: vec![AccountMeta::new_readonly(ctx.fee_address(), false)],
            data: vec![2],
        },
    );
    let fixture = fixture_with(ctx, &instructions, successful_simulation(Vec::new()));
    expect_static_terminal(
        &fixture,
        &fixture.request.clone(),
        smart_enabled_policy(),
        SvmErrorCode::FeePayerTransferringFunds,
    )
    .await;

    let ctx = Ctx::new();
    let transfer = ctx.transfer(ctx.amount, ctx.decimals);
    let instructions = vec![transfer.clone(), limit(100_000), price(1), ctx.memo()];
    let mut policy = smart_enabled_policy();
    policy.preflight = vec![vec![InstructionIdentity {
        program: TOKEN_PROGRAM,
        discriminator: transfer.data,
    }]];
    let fixture = fixture_with(ctx, &instructions, successful_simulation(Vec::new()));
    expect_static_terminal(
        &fixture,
        &fixture.request.clone(),
        policy,
        SvmErrorCode::PreflightPostflightTransferNotAllowed,
    )
    .await;

    let fixture = static_fixture_with_simulation(Simulation {
        units_consumed: 1,
        error: Some(ChainError::Other),
        inner_instructions: Some(Vec::new()),
    });
    expect_static_terminal(
        &fixture,
        &fixture.request.clone(),
        smart_enabled_policy(),
        SvmErrorCode::TransactionSimulationFailed,
    )
    .await;
}

const fn fixture_amount_plus_one(fixture: &SmartFixture) -> u64 {
    fixture.ctx.amount + 1
}

async fn run_ata_case(
    make_create: impl FnOnce(&Ctx) -> Instruction,
    creation_required: bool,
    simulation: impl FnOnce(&Ctx) -> Simulation,
) -> (SmartFixture, Result<Checked, Rejection>) {
    let ctx = Ctx::new();
    let wallet = wallet_program();
    let create = make_create(&ctx);
    let instructions = vec![
        limit(100_000),
        price(1),
        create,
        wrapper_instruction(&ctx, wallet),
        ctx.memo(),
    ];
    let simulation = simulation(&ctx);
    let mut fixture = fixture_with(ctx, &instructions, simulation);
    fixture.provider.remove_account(&fixture.ctx.merchant_ata());
    fixture.request = mutate_extra(fixture.request.clone(), |extra| {
        extra.ata_creation_required = creation_required;
    });
    let mut policy = smart_enabled_policy();
    policy.ata_creation_sponsored = true;
    let result = verifier_with_policy(&fixture, policy)
        .check(&fixture.request)
        .await
        .unwrap();
    (fixture, result)
}

fn valid_ata_create(ctx: &Ctx) -> Instruction {
    create_idempotent(ctx.fee_address(), ctx.merchant, ctx.mint, TOKEN_PROGRAM)
}

fn correct_ata_simulation(ctx: &Ctx) -> Simulation {
    correct_simulation_at(ctx, 3)
}

async fn expect_ata_rejection(
    make_create: impl FnOnce(&Ctx) -> Instruction,
    code: SvmErrorCode,
) -> SmartFixture {
    let (fixture, result) = run_ata_case(make_create, true, correct_ata_simulation).await;
    let rejection = result.unwrap_err();
    assert!(
        rejection.is(&code),
        "got {}, want {}",
        rejection.code(),
        code.as_str()
    );
    fixture
}

/// req: SCHEME-EXACT-SVM-141
#[allow(clippy::too_many_lines, reason = "parameterized requirement matrix")]
#[tokio::test]
async fn validated_create_idempotent_is_the_only_fee_payer_exception() {
    let (fixture, result) = run_ata_case(valid_ata_create, true, correct_ata_simulation).await;
    let checked = result.unwrap();
    let VerificationEvidence::SmartWallet(inspection) = checked.evidence else {
        panic!("expected smart-wallet evidence");
    };
    assert_eq!(inspection.created_atas, vec![fixture.ctx.merchant_ata()]);

    let (fixture, result) = run_ata_case(valid_ata_create, true, |ctx| {
        let rent_exception = correct_group(ctx, 3, ctx.amount);
        let creation_cpi = InnerInstructionGroup {
            index: 2,
            instructions: vec![InnerInstruction::Parsed {
                program_id: Some(ctx.fee_address()),
                accounts: vec![ctx.fee_address()],
                transfer_checked: None,
            }],
        };
        successful_simulation(vec![rent_exception, creation_cpi])
    })
    .await;
    assert!(
        result
            .unwrap_err()
            .is(&SvmErrorCode::SmartWalletFeePayerNotIsolated)
    );
    assert_eq!(smart_simulation_calls(&fixture), 1);

    expect_ata_rejection(
        |ctx| {
            let mut create = valid_ata_create(ctx);
            create.data = vec![0];
            create
        },
        SvmErrorCode::SplitAtaCreationNotAuthorized,
    )
    .await;
    expect_ata_rejection(
        |ctx| {
            let mut create = valid_ata_create(ctx);
            create.accounts[0] = AccountMeta::new(ctx.payer_address(), true);
            create
        },
        SvmErrorCode::SplitAtaCreationNotAuthorized,
    )
    .await;
    expect_ata_rejection(
        |ctx| create_idempotent(ctx.fee_address(), unique(150), ctx.mint, TOKEN_PROGRAM),
        SvmErrorCode::SplitAtaCreationNotAuthorized,
    )
    .await;
    expect_ata_rejection(
        |ctx| {
            let mut create = valid_ata_create(ctx);
            create.accounts[3] = AccountMeta::new_readonly(unique(151), false);
            create
        },
        SvmErrorCode::SplitAtaCreationNotAuthorized,
    )
    .await;
    expect_ata_rejection(
        |ctx| {
            let mut create = valid_ata_create(ctx);
            create.accounts[1] = AccountMeta::new(unique(152), false);
            create
        },
        SvmErrorCode::SplitAtaCreationNotAuthorized,
    )
    .await;
    expect_ata_rejection(
        |ctx| {
            let mut create = valid_ata_create(ctx);
            create.accounts[4] = AccountMeta::new_readonly(unique(153), false);
            create
        },
        SvmErrorCode::SplitAtaCreationNotAuthorized,
    )
    .await;
    expect_ata_rejection(
        |ctx| {
            create_idempotent(
                ctx.fee_address(),
                ctx.merchant,
                ctx.mint,
                TOKEN_2022_PROGRAM,
            )
        },
        SvmErrorCode::SplitAtaCreationNotAuthorized,
    )
    .await;

    let ctx = Ctx::new();
    let wallet = wallet_program();
    let instructions = vec![
        limit(100_000),
        price(1),
        valid_ata_create(&ctx),
        wrapper_instruction(&ctx, wallet),
        ctx.memo(),
    ];
    let simulation = correct_simulation_at(&ctx, 3);
    let mut fixture = fixture_with(ctx, &instructions, simulation);
    fixture.provider.remove_account(&fixture.ctx.merchant_ata());
    fixture.request = mutate_extra(fixture.request.clone(), |extra| {
        extra.ata_creation_required = false;
        extra.splits = vec![Split {
            pay_to: unique(154),
            amount: 1,
            memo: None,
            ata_creation_required: true,
        }];
    });
    let mut policy = smart_enabled_policy();
    policy.max_splits = 1;
    policy.ata_creation_sponsored = true;
    let rejection = verifier_with_policy(&fixture, policy)
        .check(&fixture.request)
        .await
        .unwrap()
        .unwrap_err();
    assert!(
        rejection.is(&SvmErrorCode::SplitAtaCreationNotAuthorized),
        "an unmarked owner is not eligible for sponsor-funded creation"
    );
    assert_eq!(smart_simulation_calls(&fixture), 0);

    let ctx = Ctx::new();
    let wallet = wallet_program();
    let create = valid_ata_create(&ctx);
    let instructions = vec![
        limit(100_000),
        price(1),
        create.clone(),
        create,
        wrapper_instruction(&ctx, wallet),
        ctx.memo(),
    ];
    let simulation = correct_simulation_at(&ctx, 4);
    let mut fixture = fixture_with(ctx, &instructions, simulation);
    fixture.provider.remove_account(&fixture.ctx.merchant_ata());
    fixture.request = mutate_extra(fixture.request.clone(), |extra| {
        extra.ata_creation_required = true;
    });
    let mut policy = smart_enabled_policy();
    policy.ata_creation_sponsored = true;
    let rejection = verifier_with_policy(&fixture, policy)
        .check(&fixture.request)
        .await
        .unwrap()
        .unwrap_err();
    assert!(rejection.is(&SvmErrorCode::SplitAtaCreationNotAuthorized));
    assert_eq!(smart_simulation_calls(&fixture), 0);
}

fn static_key_index(ctx: &Ctx, instructions: &[Instruction], address: Address) -> u8 {
    let transaction = assemble(ctx, instructions, true);
    u8::try_from(
        transaction
            .message
            .static_account_keys()
            .iter()
            .position(|key| *key == address)
            .unwrap(),
    )
    .unwrap()
}

/// req: SCHEME-EXACT-SVM-142
#[tokio::test]
async fn fee_payer_in_wrapper_or_inner_cpi_rejects() {
    let ctx = Ctx::new();
    let wallet = wallet_program();
    let mut wrapper = wrapper_instruction(&ctx, wallet);
    wrapper
        .accounts
        .push(AccountMeta::new_readonly(ctx.fee_address(), false));
    let instructions = vec![limit(100_000), price(1), wrapper, ctx.memo()];
    let fixture = good_fixture(ctx, &instructions);
    let rejection = rejection_with(&fixture, SmartWalletPolicy::default()).await;
    assert!(rejection.is(&SvmErrorCode::SmartWalletFeePayerNotIsolated));
    assert_eq!(smart_simulation_calls(&fixture), 0);

    let fixture = basic_fixture();
    let ctx = &fixture.ctx;
    let placeholder = unique(172);
    let instructions = vec![
        limit(100_000),
        price(1),
        wrapper_instruction(ctx, placeholder),
        ctx.memo(),
    ];
    let mut message = solana_message::v0::Message::try_compile(
        &ctx.fee_address(),
        &instructions,
        &[],
        ctx.hash.clone(),
    )
    .unwrap();
    let program_index = message
        .account_keys
        .iter()
        .position(|key| *key == placeholder)
        .unwrap();
    message.account_keys[program_index] = ctx.fee_address();
    let transaction = encode_v0_message(ctx, message);
    let request = replace_transaction(fixture.request.clone(), transaction);
    let mut policy = SmartWalletPolicy::default();
    policy.allowed_programs.push(ctx.fee_address());
    let rejection = smart_verifier(&fixture, policy)
        .check(&request)
        .await
        .unwrap()
        .unwrap_err();
    assert!(
        rejection.is(&SvmErrorCode::SmartWalletFeePayerNotIsolated),
        "got {}",
        rejection.code()
    );
    assert_eq!(smart_simulation_calls(&fixture), 0);

    let ctx = Ctx::new();
    let wallet = wallet_program();
    let instructions = wrapper_instructions(&ctx, wallet);
    let wallet_index = static_key_index(&ctx, &instructions, wallet);
    let simulation = successful_simulation(vec![InnerInstructionGroup {
        index: 2,
        instructions: vec![
            correct_group(&ctx, 2, ctx.amount).instructions[0].clone(),
            InnerInstruction::Compiled {
                program_id_index: wallet_index,
                accounts: vec![0],
                data: Vec::new(),
            },
        ],
    }]);
    let fixture = fixture_with(ctx, &instructions, simulation);
    let rejection = rejection_with(&fixture, SmartWalletPolicy::default()).await;
    assert!(rejection.is(&SvmErrorCode::SmartWalletFeePayerNotIsolated));
    assert_eq!(smart_simulation_calls(&fixture), 1);

    let fixture = expect_wrapper_rejection(
        |ctx| {
            let mut group = correct_group(ctx, 2, ctx.amount);
            group.instructions.push(InnerInstruction::Parsed {
                program_id: Some(unique(160)),
                accounts: vec![ctx.fee_address()],
                transfer_checked: None,
            });
            successful_simulation(vec![group])
        },
        SvmErrorCode::SmartWalletFeePayerNotIsolated,
    )
    .await;
    assert_eq!(smart_simulation_calls(&fixture), 1);

    let fixture = expect_wrapper_rejection(
        |ctx| {
            let mut group = correct_group(ctx, 2, ctx.amount);
            group.instructions.push(InnerInstruction::Parsed {
                program_id: Some(ctx.fee_address()),
                accounts: Vec::new(),
                transfer_checked: None,
            });
            successful_simulation(vec![group])
        },
        SvmErrorCode::SmartWalletFeePayerNotIsolated,
    )
    .await;
    assert_eq!(smart_simulation_calls(&fixture), 1);
}

fn encode_v0_message(ctx: &Ctx, message: solana_message::v0::Message) -> String {
    let transaction = solana_transaction::versioned::VersionedTransaction::try_new(
        solana_message::VersionedMessage::V0(message),
        &[&ctx.fee, &ctx.payer],
    )
    .unwrap();
    base64::Engine::encode(
        &base64::engine::general_purpose::STANDARD,
        wincode::serialize(&transaction).unwrap(),
    )
}

fn encode_with_lookup_mutation(
    ctx: &Ctx,
    instructions: &[Instruction],
    table: Address,
    table_addresses: &[Address],
    mutate: impl FnOnce(&mut solana_message::v0::Message, u8),
) -> String {
    let mut message = solana_message::v0::Message::try_compile(
        &ctx.fee_address(),
        instructions,
        &[],
        ctx.hash.clone(),
    )
    .unwrap();
    let loaded_start = u8::try_from(message.account_keys.len()).unwrap();
    let writable_count = u8::try_from(table_addresses.len()).unwrap();
    message
        .address_table_lookups
        .push(solana_message::v0::MessageAddressTableLookup {
            account_key: table,
            writable_indexes: (0..writable_count).collect(),
            readonly_indexes: Vec::new(),
        });
    mutate(&mut message, loaded_start);
    let transaction = solana_transaction::versioned::VersionedTransaction::try_new(
        solana_message::VersionedMessage::V0(message),
        &[&ctx.fee, &ctx.payer],
    )
    .unwrap();
    base64::Engine::encode(
        &base64::engine::general_purpose::STANDARD,
        wincode::serialize(&transaction).unwrap(),
    )
}

fn script_lookup(fixture: &SmartFixture, table: Address, addresses: &[Address]) {
    fixture.provider.set_account(
        table,
        Account {
            owner: LOOKUP_TABLE_PROGRAM,
            lamports: 1,
            data: lookup_account_data(addresses),
        },
    );
}

/// req: SCHEME-EXACT-SVM-140
#[tokio::test]
async fn alt_hidden_fee_payer_in_wrapper_rejects_after_resolution() {
    let fixture = basic_fixture();
    let ctx = &fixture.ctx;
    let table = unique(170);
    let wallet = fixture.wallet;
    let mut wrapper = wrapper_instruction(ctx, wallet);
    wrapper
        .accounts
        .push(AccountMeta::new_readonly(ctx.fee_address(), false));
    let instructions = vec![limit(100_000), price(1), wrapper, ctx.memo()];
    let transaction = encode_with_lookup_mutation(
        ctx,
        &instructions,
        table,
        &[ctx.fee_address()],
        |message, loaded_start| {
            message.instructions[2].accounts[5] = loaded_start;
        },
    );
    script_lookup(&fixture, table, &[ctx.fee_address()]);
    let request = replace_transaction(fixture.request.clone(), transaction);
    let rejection = smart_verifier(&fixture, SmartWalletPolicy::default())
        .check(&request)
        .await
        .unwrap()
        .unwrap_err();
    assert!(
        rejection.is(&SvmErrorCode::SmartWalletFeePayerNotIsolated),
        "got {}",
        rejection.code()
    );
    assert_eq!(smart_simulation_calls(&fixture), 0);
    assert!(
        fixture
            .provider
            .calls()
            .contains(&format!("lookup:{table}"))
    );
}

/// req: SCHEME-EXACT-SVM-139
#[tokio::test]
async fn tuples_have_no_effect_inside_path2() {
    let tuple_program = unique(180);
    let tuple = vec![vec![InstructionIdentity {
        program: tuple_program,
        discriminator: vec![9],
    }]];

    let ctx = Ctx::new();
    let wallet = wallet_program();
    let instructions = wrapper_instructions(&ctx, wallet);
    let simulation = successful_simulation(vec![InnerInstructionGroup {
        index: 2,
        instructions: vec![
            parsed_transfer(
                tuple_program,
                ctx.payer_ata(),
                ctx.mint,
                ctx.merchant_ata(),
                ctx.payer_address(),
                ctx.amount,
            ),
            parsed_transfer(
                TOKEN_PROGRAM,
                ctx.payer_ata(),
                unique(181),
                unique(182),
                ctx.payer_address(),
                ctx.amount,
            ),
        ],
    }]);
    let fixture = fixture_with(ctx, &instructions, simulation);
    let mut policy = smart_enabled_policy();
    policy.preflight = tuple.clone();
    let rejection = verifier_with_policy(&fixture, policy)
        .check(&fixture.request)
        .await
        .unwrap()
        .unwrap_err();
    assert!(
        rejection.is(&SvmErrorCode::SmartWalletTransferMismatch),
        "a tuple-program pseudo-transfer must not satisfy payment matching: got {}",
        rejection.code()
    );

    let ctx = Ctx::new();
    let wallet = wallet_program();
    let instructions = wrapper_instructions(&ctx, wallet);
    let simulation = successful_simulation(vec![InnerInstructionGroup {
        index: 2,
        instructions: vec![
            correct_group(&ctx, 2, ctx.amount).instructions[0].clone(),
            InnerInstruction::Parsed {
                program_id: Some(tuple_program),
                accounts: vec![ctx.fee_address()],
                transfer_checked: None,
            },
        ],
    }]);
    let fixture = fixture_with(ctx, &instructions, simulation);
    let mut policy = smart_enabled_policy();
    policy.preflight = tuple;
    let rejection = verifier_with_policy(&fixture, policy)
        .check(&fixture.request)
        .await
        .unwrap()
        .unwrap_err();
    assert!(
        rejection.is(&SvmErrorCode::SmartWalletFeePayerNotIsolated),
        "tuple configuration must not weaken Path 2 fee-payer isolation: got {}",
        rejection.code()
    );
}

fn static_simulation_calls(fixture: &SmartFixture) -> usize {
    fixture
        .provider
        .calls()
        .iter()
        .filter(|call| call.as_str() == "simulate:false:false")
        .count()
}

#[allow(clippy::too_many_lines, reason = "parameterized requirement matrix")]
#[tokio::test]
async fn path_selection_matrix_covers_static_layout_and_ceiling_rules() {
    let fixture = static_fixture_with_simulation(successful_simulation(Vec::new()));
    let checked = verifier_with_policy(&fixture, smart_enabled_policy())
        .check(&fixture.request)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(checked.evidence, VerificationEvidence::Static(_)));
    assert_eq!(smart_simulation_calls(&fixture), 0);
    assert_eq!(static_simulation_calls(&fixture), 1);

    let fixture = basic_fixture();
    let rejection = verifier_with_policy(&fixture, Policy::default())
        .check(&fixture.request)
        .await
        .unwrap()
        .unwrap_err();
    assert!(rejection.is(&SvmErrorCode::UnknownInstruction));
    assert_eq!(smart_simulation_calls(&fixture), 0);

    let ctx = Ctx::new();
    let instructions = vec![
        ctx.transfer(ctx.amount, ctx.decimals),
        limit(100_000),
        price(1),
        ctx.memo(),
    ];
    let fixture = fixture_with(ctx, &instructions, successful_simulation(Vec::new()));
    assert!(
        checked_with(&fixture, token_allowing_policy()).await.payer == fixture.ctx.payer_address(),
        "an instruction-order layout failure is recoverable through Path 2"
    );
    assert_eq!(smart_simulation_calls(&fixture), 1);

    let ctx = Ctx::new();
    let wallet = wallet_program();
    let instructions = vec![price(1), wrapper_instruction(&ctx, wallet), ctx.memo()];
    let simulation = correct_simulation_at(&ctx, 1);
    let fixture = fixture_with(ctx, &instructions, simulation);
    assert!(
        checked_with(
            &fixture,
            SmartWalletPolicy {
                max_compute_units: 403_000,
                ..SmartWalletPolicy::default()
            }
        )
        .await
        .payer
            == fixture.ctx.payer_address(),
        "a missing compute limit is a recoverable layout difference"
    );
    assert_eq!(smart_simulation_calls(&fixture), 1);

    let ctx = Ctx::new();
    let wallet = wallet_program();
    let instructions = vec![
        limit(100_000),
        price(1),
        Instruction {
            program_id: LIGHTHOUSE_PROGRAM,
            accounts: Vec::new(),
            data: vec![2],
        },
        wrapper_instruction(&ctx, wallet),
        ctx.memo(),
    ];
    let simulation = correct_simulation_at(&ctx, 3);
    let fixture = fixture_with(ctx, &instructions, simulation);
    assert!(
        checked_with(&fixture, SmartWalletPolicy::default())
            .await
            .payer
            == fixture.ctx.payer_address(),
        "a valid Lighthouse guard may accompany an allowlisted wrapper"
    );
    assert_eq!(smart_simulation_calls(&fixture), 1);

    let ctx = Ctx::new();
    let wallet = wallet_program();
    let instructions = vec![
        limit(100_000),
        price(5_000_001),
        wrapper_instruction(&ctx, wallet),
        ctx.memo(),
    ];
    let simulation = correct_simulation(&ctx);
    let fixture = fixture_with(ctx, &instructions, simulation);
    let rejection = rejection_with(&fixture, SmartWalletPolicy::default()).await;
    assert!(
        rejection.is(&SvmErrorCode::SmartWalletPriorityFeeTooHigh),
        "an oversized priority fee is bounded by the smart ceiling before simulation: got {}",
        rejection.code()
    );
    assert_eq!(smart_simulation_calls(&fixture), 0);

    let ctx = Ctx::new();
    let mut memo = ctx.memo();
    memo.accounts
        .push(AccountMeta::new_readonly(ctx.payer_address(), true));
    let instructions = vec![limit(450_000), price(1), memo];
    let fixture = fixture_with(ctx, &instructions, successful_simulation(Vec::new()));
    let rejection = rejection_with(&fixture, SmartWalletPolicy::default()).await;
    assert!(
        rejection.is(&SvmErrorCode::ComputeLimitInstructionTooHigh),
        "ComputeBudget and Memo alone do not qualify for default-cap fallback: got {}",
        rejection.code()
    );
    assert_eq!(smart_simulation_calls(&fixture), 0);

    let ctx = Ctx::new();
    let wallet = wallet_program();
    let instructions = vec![
        limit(450_000),
        price(1),
        wrapper_instruction(&ctx, wallet),
        ctx.memo(),
    ];
    let simulation = correct_simulation(&ctx);
    let fixture = fixture_with(ctx, &instructions, simulation);
    let mut policy = smart_enabled_policy();
    policy.max_compute_units = Some(500_000);
    let rejection = verifier_with_policy(&fixture, policy)
        .check(&fixture.request)
        .await
        .unwrap()
        .unwrap_err();
    assert!(
        rejection.is(&SvmErrorCode::SmartWalletComputeUnitsTooHigh),
        "an explicit static ceiling above the smart ceiling does not weaken Path 2: got {}",
        rejection.code()
    );

    let ctx = Ctx::new();
    let hook_program = unique(210);
    let hook = Instruction {
        program_id: hook_program,
        accounts: Vec::new(),
        data: b"hook".to_vec(),
    };
    let mut instructions = vec![hook];
    instructions.extend(good_instructions(&ctx));
    let fixture = fixture_with(ctx, &instructions, successful_simulation(Vec::new()));
    let mut policy = smart_enabled_policy();
    policy.preflight = vec![vec![InstructionIdentity {
        program: hook_program,
        discriminator: b"hook".to_vec(),
    }]];
    let checked = verifier_with_policy(&fixture, policy)
        .check(&fixture.request)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(checked.evidence, VerificationEvidence::Static(_)));
    assert_eq!(smart_simulation_calls(&fixture), 0);
    assert_eq!(static_simulation_calls(&fixture), 1);
}

#[tokio::test]
async fn smart_inner_evidence_is_mandatory_and_fail_closed() {
    let fixture = expect_wrapper_rejection(
        |_ctx| Simulation {
            units_consumed: 1,
            error: None,
            inner_instructions: None,
        },
        SvmErrorCode::SmartWalletVerificationUnavailable,
    )
    .await;
    assert_eq!(smart_simulation_calls(&fixture), 1);

    expect_wrapper_rejection(
        |ctx| {
            let group = correct_group(ctx, 2, ctx.amount);
            successful_simulation(vec![group.clone(), group])
        },
        SvmErrorCode::SmartWalletVerificationUnavailable,
    )
    .await;

    expect_wrapper_rejection(
        |_ctx| {
            successful_simulation(vec![InnerInstructionGroup {
                index: 4,
                instructions: Vec::new(),
            }])
        },
        SvmErrorCode::SmartWalletVerificationUnavailable,
    )
    .await;

    expect_wrapper_rejection(
        |_ctx| {
            successful_simulation(vec![InnerInstructionGroup {
                index: 2,
                instructions: vec![InnerInstruction::Compiled {
                    program_id_index: 250,
                    accounts: Vec::new(),
                    data: Vec::new(),
                }],
            }])
        },
        SvmErrorCode::SmartWalletVerificationUnavailable,
    )
    .await;

    expect_wrapper_rejection(
        |ctx| {
            let mut transfer = correct_group(ctx, 2, ctx.amount).instructions[0].clone();
            let InnerInstruction::Parsed { program_id, .. } = &mut transfer else {
                panic!("test helper must build a parsed transfer");
            };
            *program_id = None;
            successful_simulation(vec![InnerInstructionGroup {
                index: 2,
                instructions: vec![transfer],
            }])
        },
        SvmErrorCode::SmartWalletVerificationUnavailable,
    )
    .await;
}

/// A fee payer may be the recipient owner of a sponsor-funded ATA: the
/// isolation rule bars the fee payer as funder-visible program/account
/// positions, not as the payment recipient whose transfer another key signs.
#[tokio::test]
async fn smart_create_idempotent_may_have_fee_payer_as_recipient_owner() {
    let ctx = Ctx::new();
    let wallet = wallet_program();
    let owner = ctx.fee_address();
    let owner_ata = associated_token_address(&owner, &ctx.mint, &TOKEN_PROGRAM).unwrap();
    let create = create_idempotent(ctx.fee_address(), owner, ctx.mint, TOKEN_PROGRAM);
    let wrapper = Instruction {
        program_id: wallet,
        accounts: vec![
            AccountMeta::new_readonly(ctx.payer_address(), true),
            AccountMeta::new(ctx.payer_ata(), false),
            AccountMeta::new_readonly(ctx.mint, false),
            AccountMeta::new(owner_ata, false),
            AccountMeta::new_readonly(TOKEN_PROGRAM, false),
        ],
        data: vec![2],
    };
    let instructions = vec![limit(100_000), price(1), create, wrapper, ctx.memo()];
    let simulation = successful_simulation(vec![parsed_transfer_group(
        3,
        TOKEN_PROGRAM,
        ctx.payer_ata(),
        ctx.mint,
        owner_ata,
        ctx.payer_address(),
        ctx.amount,
    )]);
    let mut fixture = fixture_with(ctx, &instructions, simulation);
    fixture.request = mutate_requirements(fixture.request.clone(), |requirements| {
        requirements.pay_to = owner.to_string();
    });
    fixture.request = mutate_extra(fixture.request.clone(), |extra| {
        extra.ata_creation_required = true;
    });
    let mut policy = smart_enabled_policy();
    policy.ata_creation_sponsored = true;

    let checked = verifier_with_policy(&fixture, policy)
        .check(&fixture.request)
        .await
        .unwrap()
        .unwrap();
    let VerificationEvidence::SmartWallet(inspection) = checked.evidence else {
        panic!("expected smart-wallet evidence");
    };
    assert_eq!(inspection.created_atas, vec![owner_ata]);
}

#[tokio::test]
async fn smart_priority_fee_ceiling_override_is_enforced() {
    let ctx = Ctx::new();
    let wallet = wallet_program();
    let instructions = vec![
        limit(100_000),
        price(55_000),
        wrapper_instruction(&ctx, wallet),
        ctx.memo(),
    ];
    let simulation = correct_simulation(&ctx);
    let fixture = fixture_with(ctx, &instructions, simulation);

    let rejection = rejection_with(&fixture, SmartWalletPolicy::default()).await;
    assert!(rejection.is(&SvmErrorCode::SmartWalletPriorityFeeTooHigh));

    let custom = SmartWalletPolicy {
        max_priority_fee_micro_lamports: 60_000,
        ..SmartWalletPolicy::default()
    };
    assert!(
        checked_with(&fixture, custom).await.payer == fixture.ctx.payer_address(),
        "the custom smart priority-fee ceiling admits 55k and rejects only above itself"
    );
}

#[tokio::test]
async fn no_transfer_instruction_is_an_explicit_recoverable_layout_fallback() {
    let ctx = Ctx::new();
    let mut transfer = ctx.transfer(ctx.amount, ctx.decimals);
    transfer.data.truncate(5);
    let instructions = vec![limit(100_000), price(1), transfer, ctx.memo()];
    let mut simulation = correct_simulation(&ctx);
    simulation.error = Some(ChainError::Other);
    let fixture = fixture_with(ctx, &instructions, simulation);

    let rejection = verifier_with_policy(&fixture, Policy::default())
        .check(&fixture.request)
        .await
        .unwrap()
        .unwrap_err();
    assert!(rejection.is(&SvmErrorCode::NoTransferInstruction));

    let error = verifier_with_policy(
        &fixture,
        Policy {
            smart_wallet: Some(token_allowing_policy()),
            ..Policy::default()
        },
    )
    .check(&fixture.request)
    .await
    .unwrap()
    .unwrap_err();
    assert!(error.is(&SvmErrorCode::SmartWalletSimulationFailed));
    assert_eq!(smart_simulation_calls(&fixture), 1);
}

#[tokio::test]
async fn wrapper_fee_payer_isolation_error_precedence_follows_path_selection() {
    let ctx = Ctx::new();
    let wallet = wallet_program();
    let mut wrapper = wrapper_instruction(&ctx, wallet);
    wrapper
        .accounts
        .push(AccountMeta::new_readonly(ctx.fee_address(), false));
    let instructions = vec![limit(100_000), price(1), wrapper, ctx.memo()];
    let fixture = good_fixture(ctx, &instructions);

    let enabled = rejection_with(&fixture, SmartWalletPolicy::default()).await;
    assert!(enabled.is(&SvmErrorCode::SmartWalletFeePayerNotIsolated));
    let disabled = verifier_with_policy(&fixture, Policy::default())
        .check(&fixture.request)
        .await
        .unwrap()
        .unwrap_err();
    assert!(disabled.is(&SvmErrorCode::UnknownInstruction));
    assert!(!disabled.is(&SvmErrorCode::FeePayerTransferringFunds));

    let ctx = Ctx::new();
    let mut memo = ctx.memo();
    memo.accounts
        .push(AccountMeta::new_readonly(ctx.fee_address(), false));
    let instructions = vec![
        limit(100_000),
        price(1),
        ctx.transfer(ctx.amount, ctx.decimals),
        memo,
    ];
    let fixture = fixture_with(ctx, &instructions, successful_simulation(Vec::new()));
    for policy in [Policy::default(), smart_enabled_policy()] {
        let rejection = verifier_with_policy(&fixture, policy)
            .check(&fixture.request)
            .await
            .unwrap()
            .unwrap_err();
        assert!(
            rejection.is(&SvmErrorCode::FeePayerTransferringFunds),
            "protocol instructions keep the static isolation baseline"
        );
    }
}

#[tokio::test]
async fn implicit_units_are_bounded_before_simulation_and_consumption_is_checked() {
    let ctx = Ctx::new();
    let instructions = vec![
        price(1),
        wrapper_instruction(&ctx, wallet_program()),
        ctx.memo(),
    ];
    let simulation = correct_simulation_at(&ctx, 1);
    let f = fixture_with(ctx, &instructions, simulation.clone());
    for cap in [1, 400_000, 402_999] {
        let policy = SmartWalletPolicy {
            max_compute_units: cap,
            ..SmartWalletPolicy::default()
        };
        assert!(
            rejection_with(&f, policy)
                .await
                .is(&SvmErrorCode::SmartWalletComputeUnitsTooHigh)
        );
    }
    assert_eq!(smart_simulation_calls(&f), 0);
    let mut excessive = simulation;
    excessive.units_consumed = 403_001;
    f.provider.set_unsigned_simulation(excessive);
    assert!(
        rejection_with(
            &f,
            SmartWalletPolicy {
                max_compute_units: 403_000,
                ..SmartWalletPolicy::default()
            }
        )
        .await
        .is(&SvmErrorCode::SmartWalletComputeUnitsTooHigh)
    );
    assert_eq!(smart_simulation_calls(&f), 1);
}

#[tokio::test]
async fn creation_only_permits_one_exact_system_rent_payment() {
    for (lamports, count, ok) in [
        (2_039_280u64, 1, true),
        (2_039_281, 1, false),
        (2_039_280, 2, false),
    ] {
        let (_, result) = run_ata_case(valid_ata_create, true, |ctx| {
            let data = [
                &0u32.to_le_bytes()[..],
                &lamports.to_le_bytes(),
                &165u64.to_le_bytes(),
                TOKEN_PROGRAM.as_ref(),
            ]
            .concat();
            let ix = InnerInstruction::Resolved {
                program_id: r402_svm::programs::SYSTEM_PROGRAM,
                accounts: vec![ctx.fee_address(), ctx.merchant_ata()],
                data,
            };
            successful_simulation(vec![
                InnerInstructionGroup {
                    index: 2,
                    instructions: vec![ix; count],
                },
                correct_group(ctx, 3, ctx.amount),
            ])
        })
        .await;
        if ok {
            assert!(result.is_ok(), "{result:?}");
        } else {
            assert!(
                result
                    .unwrap_err()
                    .is(&SvmErrorCode::SmartWalletFeePayerNotIsolated)
            );
        }
    }
}

#[tokio::test]
async fn partial_checked_requires_all_ten_bytes_and_preserves_authority() {
    for length in [9, 10, 11] {
        let (_, result) = run_wrapper_simulation(|ctx| {
            let mut data =
                r402_svm::programs::encode_transfer_checked(ctx.amount, ctx.decimals).to_vec();
            data.resize(length, 0);
            let ix = InnerInstruction::Resolved {
                program_id: TOKEN_PROGRAM,
                accounts: vec![
                    ctx.payer_ata(),
                    ctx.mint,
                    ctx.merchant_ata(),
                    ctx.payer_address(),
                    ctx.payer_address(),
                ],
                data,
            };
            successful_simulation(vec![InnerInstructionGroup {
                index: 2,
                instructions: vec![ix],
            }])
        })
        .await;
        if length == 10 {
            assert!(result.is_ok());
        } else {
            assert!(
                result
                    .unwrap_err()
                    .is(&SvmErrorCode::SmartWalletVerificationUnavailable)
            );
        }
    }
}

#[tokio::test]
async fn unchecked_transfers_cannot_hide_before_or_after_the_split() {
    for position in [0, 2] {
        let (_, result) = run_split_case(|ctx, owner, primary, split| {
            let mut group = merge_groups(
                2,
                vec![
                    correct_group(ctx, 2, primary),
                    leg_group(ctx, 2, TOKEN_PROGRAM, owner, split, ctx.payer_address()),
                ],
            );
            let ix = InnerInstruction::Resolved {
                program_id: TOKEN_PROGRAM,
                accounts: vec![ctx.payer_ata(), ctx.merchant_ata(), ctx.payer_address()],
                data: [&[3][..], &1u64.to_le_bytes()].concat(),
            };
            group.instructions.insert(position, ix);
            successful_simulation(vec![group])
        })
        .await;
        assert!(
            result
                .unwrap_err()
                .is(&SvmErrorCode::SplitUnexpectedTransfer)
        );
    }
}

#[tokio::test]
async fn wallet_cannot_add_an_unadvertised_buyer_funded_creation() {
    let ctx = Ctx::new();
    let create = create_idempotent(ctx.payer_address(), unique(121), ctx.mint, TOKEN_PROGRAM);
    let mut instructions = wrapper_instructions(&ctx, wallet_program());
    instructions[2].accounts.extend(create.accounts.clone());
    instructions[2]
        .accounts
        .push(AccountMeta::new_readonly(create.program_id, false));
    let mut group = correct_group(&ctx, 2, ctx.amount);
    group.instructions.push(InnerInstruction::Resolved {
        program_id: create.program_id,
        accounts: create.accounts.into_iter().map(|m| m.pubkey).collect(),
        data: create.data,
    });
    let f = fixture_with(ctx, &instructions, successful_simulation(vec![group]));
    let error = rejection_with(&f, SmartWalletPolicy::default()).await;
    assert!(error.is(&SvmErrorCode::SplitAtaCreationNotAuthorized));
}

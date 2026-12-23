//! Property tests for wire shapes and decoding.

#![allow(
    unused_crate_dependencies,
    reason = "each test binary uses a subset of the dependencies"
)]
#![allow(clippy::tests_outside_test_module, reason = "single test file")]
#![allow(
    clippy::unwrap_used,
    clippy::missing_assert_message,
    clippy::shadow_unrelated,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "test assertions and builders"
)]

mod common;

use base64::Engine;
use common::{
    Ctx, FakeProvider, FakeSubmitter, devnet, encoded, evidence_index, limit, mutate_extra,
    no_lookup_evidence, parsed_transfer_group, payment_request, price, request_transaction,
    successful_simulation, token_balance, wrapper_instruction,
};
use proptest::prelude::*;
use r402_core::amount::Amount;
use r402_core::settlement::{Prepare, SettleContext, Settlement};
use r402_core::time::{Clock, UnixTime};
use r402_svm::error::SvmErrorCode;
use r402_svm::programs::{TOKEN_2022_PROGRAM, TOKEN_PROGRAM, associated_token_address};
use r402_svm::provider::{Commitment, LatestBlockhash, Provider, SignatureStatus, Submitter};
use r402_svm::settle::ExactSvmSettlement;
use r402_svm::smart_wallet::{ObservedTransfer, match_transfers};
use r402_svm::transaction::decode;
use r402_svm::verify::{Policy, SmartWalletPolicy, Verifier};
use r402_svm::wire::{ExactSvmPayload, Leg, Split, TransactionVersions};
use serde_json::json;
use solana_address::Address;
use solana_hash::Hash;
use solana_transaction::AccountMeta;
use std::sync::Arc;

const fn address(seed: u8) -> Address {
    Address::new_from_array([seed; 32])
}

const fn leg(owner: Address, amount: u64, primary: bool) -> Leg {
    Leg {
        owner,
        amount,
        primary,
        ata_creation_required: false,
    }
}

const fn token_program(use_2022: bool) -> Address {
    if use_2022 {
        TOKEN_2022_PROGRAM
    } else {
        TOKEN_PROGRAM
    }
}

fn transfer_to(
    program: Address,
    mint: Address,
    owner: Address,
    amount: u64,
    authority: Address,
) -> ObservedTransfer {
    ObservedTransfer {
        program,
        amount,
        mint,
        destination: associated_token_address(&owner, &mint, &program).unwrap(),
        authority,
    }
}

fn settlement_for(ctx: &Ctx, policy: Policy) -> (ExactSvmSettlement, Arc<FakeProvider>) {
    let provider = Arc::new(FakeProvider::new(LatestBlockhash {
        blockhash: Hash::new_from_array([9; 32]),
        last_valid_block_height: 100,
    }));
    provider.add_happy_accounts(ctx);
    let submitter = Arc::new(FakeSubmitter::new(ctx.fee.insecure_clone()));
    let provider_trait: Arc<dyn Provider> = Arc::<FakeProvider>::clone(&provider);
    let verifier = Arc::new(Verifier::new(
        devnet(),
        Arc::clone(&provider_trait),
        vec![ctx.fee_address()],
        policy,
    ));
    let submitter_trait: Arc<dyn Submitter> = Arc::<FakeSubmitter>::clone(&submitter);
    let clock = Arc::new(r402_testkit::time::ManualClock::new(UnixTime::from_secs(
        1_000,
    )));
    let clock_trait: Arc<dyn Clock> = clock;
    (
        ExactSvmSettlement::new(
            verifier,
            provider_trait,
            submitter_trait,
            clock_trait,
            Commitment::Confirmed,
        ),
        provider,
    )
}

struct FallbackCase {
    mint: Address,
    primary_owner: Address,
    split_owner: Option<Address>,
    primary_index: u16,
    split_index: Option<u16>,
    evidence: r402_svm::provider::ConfirmedTransactionEvidence,
    settlement: ExactSvmSettlement,
    provider: Arc<FakeProvider>,
    request: r402_core::wire::PaymentRequest,
}

fn fallback_case(split: Option<Split>, total: u64) -> FallbackCase {
    let ctx = Ctx::new();
    let wallet = SmartWalletPolicy::default().allowed_programs[0];
    let mut wrapper = wrapper_instruction(&ctx, wallet);
    if let Some(split) = &split {
        let split_ata = associated_token_address(&split.pay_to, &ctx.mint, &TOKEN_PROGRAM).unwrap();
        wrapper.accounts.push(AccountMeta::new(split_ata, false));
    }
    let instructions = vec![limit(100_000), price(1), wrapper, ctx.memo()];
    let transaction = encoded(&ctx, &instructions, true);
    let request = if let Some(split) = split.clone() {
        mutate_extra(payment_request(&ctx, transaction), |extra| {
            extra.splits = vec![split];
        })
    } else {
        payment_request(&ctx, transaction)
    };
    let policy = Policy {
        max_splits: 1,
        smart_wallet: Some(SmartWalletPolicy::default()),
        ..Policy::default()
    };
    let (settlement, provider) = settlement_for(&ctx, policy);
    let mut transfer = parsed_transfer_group(
        2,
        TOKEN_PROGRAM,
        ctx.payer_ata(),
        ctx.mint,
        ctx.merchant_ata(),
        ctx.payer_address(),
        total - split.as_ref().map_or(0, |s| s.amount),
    );
    if let Some(s) = &split {
        let ata = associated_token_address(&s.pay_to, &ctx.mint, &TOKEN_PROGRAM).unwrap();
        transfer.instructions.push(common::parsed_transfer(
            TOKEN_PROGRAM,
            ctx.payer_ata(),
            ctx.mint,
            ata,
            ctx.payer_address(),
            s.amount,
        ));
    }
    provider.set_unsigned_simulation(successful_simulation(vec![transfer]));
    let mut evidence = no_lookup_evidence(&request_transaction(&request), None);
    let primary_index = evidence_index(&evidence, ctx.merchant_ata());
    let split_index = split.as_ref().map(|split| {
        let ata = associated_token_address(&split.pay_to, &ctx.mint, &TOKEN_PROGRAM).unwrap();
        evidence_index(&evidence, ata)
    });
    evidence.pre_token_balances = Some(Vec::new());
    evidence.post_token_balances = Some(Vec::new());
    FallbackCase {
        mint: ctx.mint,
        primary_owner: ctx.merchant,
        split_owner: split.map(|split| split.pay_to),
        primary_index,
        split_index,
        evidence,
        settlement,
        provider,
        request,
    }
}

fn observe_fallback(case: FallbackCase) -> r402_core::settlement::Observation {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    runtime.block_on(async move {
        let request = case.request;
        let settlement = case.settlement;
        let ctx = SettleContext {
            now: UnixTime::from_secs(1_000),
            deadline: UnixTime::from_secs(1_060),
        };
        let Prepare::Transaction(prepared) =
            settlement.prepare(&request, &ctx).await.unwrap().unwrap()
        else {
            panic!("expected a transaction")
        };
        let signature = prepared.broadcast().tx.as_str().parse().unwrap();
        case.provider.set_status(
            signature,
            Some(SignatureStatus {
                slot: 7,
                commitment: Commitment::Confirmed,
                error: None,
            }),
        );
        case.provider.set_confirmed(signature, Some(case.evidence));
        settlement
            .observe(
                prepared.broadcast(),
                &request,
                &SettleContext {
                    now: UnixTime::from_secs(1_000),
                    deadline: UnixTime::from_secs(1_060),
                },
            )
            .await
            .unwrap()
    })
}

const fn amount_row(
    index: u16,
    mint: Address,
    owner: Address,
    amount: u64,
) -> r402_svm::provider::ConfirmedTokenBalance {
    token_balance(index, mint, Some(owner), Some(TOKEN_PROGRAM), amount)
}

fn fallback_outcome(
    mut case: FallbackCase,
    primary_pre: u64,
    primary_post: u64,
    split_pre: Option<u64>,
    split_post: Option<u64>,
) -> r402_core::settlement::Observation {
    let mint = case.mint;
    let primary_row = |amount| amount_row(case.primary_index, mint, case.primary_owner, amount);
    case.evidence.pre_token_balances = Some(vec![primary_row(primary_pre)]);
    case.evidence.post_token_balances = Some(vec![primary_row(primary_post)]);
    if let (Some(owner), Some(index), Some(pre), Some(post)) =
        (case.split_owner, case.split_index, split_pre, split_post)
    {
        let split_row = |amount| amount_row(index, mint, owner, amount);
        case.evidence
            .pre_token_balances
            .as_mut()
            .unwrap()
            .push(split_row(pre));
        case.evidence
            .post_token_balances
            .as_mut()
            .unwrap()
            .push(split_row(post));
    }
    observe_fallback(case)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    #[test]
    fn payload_round_trip(transaction in "[A-Za-z0-9+/=]{0,128}") {
        let payload = ExactSvmPayload { transaction };
        let again = ExactSvmPayload::from_object(&payload.to_object()).unwrap();
        prop_assert_eq!(payload, again);
    }

    #[test]
    fn decode_never_panics(bytes in prop::collection::vec(any::<u8>(), 0..6000)) {
        let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
        drop(decode(&encoded));
    }

    #[test]
    fn decode_never_panics_on_text(text in ".*{0,256}") {
        drop(decode(&text));
    }

    #[test]
    fn versions_round_trip(v0 in any::<bool>(), v1 in any::<bool>()) {
        prop_assume!(v0 || v1);
        let mut values = Vec::new();
        if v0 { values.push(json!(0)); }
        if v1 { values.push(json!(1)); }
        let parsed = TransactionVersions::parse(&serde_json::Value::Array(values)).unwrap();
        prop_assert_eq!(parsed.contains(0), v0);
        prop_assert_eq!(parsed.contains(1), v1);
    }

    #[test]
    fn one_transfer_never_satisfies_two_legs(
        primary_amount in any::<u64>(),
        split_amount in any::<u64>(),
        use_2022 in any::<bool>(),
        same_owner in any::<bool>(),
    ) {
        let asset = address(10);
        let authority = address(3);
        let primary_owner = address(1);
        let split_owner = if same_owner { primary_owner } else { address(2) };
        let program = token_program(use_2022);
        let primary = leg(primary_owner, primary_amount, true);
        let split = leg(split_owner, split_amount, false);
        let transfer = transfer_to(program, asset, primary_owner, primary_amount, authority);
        prop_assert!(match_transfers(&[transfer], &[primary, split], &asset).is_err());
    }

    #[test]
    fn exact_split_legs_never_overpay_or_underpay(
        primary_amount in any::<u64>(),
        split_amount in any::<u64>(),
        overpay in any::<bool>(),
        use_2022 in any::<bool>(),
    ) {
        let altered = if overpay {
            split_amount.checked_add(1)
        } else {
            split_amount.checked_sub(1)
        };
        prop_assume!(altered.is_some());
        let asset = address(10);
        let authority = address(3);
        let program = token_program(use_2022);
        let primary_owner = address(1);
        let split_owner = address(2);
        let legs = [
            leg(primary_owner, primary_amount, true),
            leg(split_owner, split_amount, false),
        ];
        let transfers = [
            transfer_to(program, asset, primary_owner, primary_amount, authority),
            transfer_to(program, asset, split_owner, altered.unwrap(), authority),
        ];
        prop_assert!(match_transfers(&transfers, &legs, &asset).is_err());
    }

    #[test]
    fn primary_overpayment_passes_only_for_the_matching_token_account(
        required in 0..1_000_000_u64,
        extra in 1..1_000_u64,
        use_2022 in any::<bool>(),
        wrong_mint in any::<bool>(),
        wrong_destination in any::<bool>(),
        wrong_token_program_pair in any::<bool>(),
    ) {
        let asset = address(10);
        let other_mint = address(11);
        let owner = address(1);
        let other_owner = address(4);
        let authority = address(3);
        let program = token_program(use_2022);
        let other_program = token_program(!use_2022);
        let destination_program = if wrong_token_program_pair {
            other_program
        } else {
            program
        };
        let destination_owner = if wrong_destination { other_owner } else { owner };
        let transfer = ObservedTransfer {
            program,
            amount: required + extra,
            mint: if wrong_mint { other_mint } else { asset },
            destination: associated_token_address(&destination_owner, &asset, &destination_program)
                .unwrap(),
            authority,
        };
        let result = match_transfers(&[transfer], &[leg(owner, required, true)], &asset);
        prop_assert_eq!(
            result.is_ok(),
            !(wrong_mint || wrong_destination || wrong_token_program_pair)
        );
    }

    #[test]
    fn duplicate_matching_transfers_never_verify(
        primary_amount in 1..1_000_000_u64,
        split_amount in 1..1_000_000_u64,
        use_2022 in any::<bool>(),
    ) {
        let asset = address(10);
        let authority = address(3);
        let program = token_program(use_2022);
        let primary_owner = address(1);
        let split_owner = address(2);
        let primary_leg = leg(primary_owner, primary_amount, true);
        let primary = transfer_to(program, asset, primary_owner, primary_amount, authority);
        let duplicate_single = match_transfers(&[primary, primary], &[primary_leg], &asset)
            .unwrap_err();
        prop_assert!(duplicate_single.is(&SvmErrorCode::SmartWalletMultipleMatchingTransfers));

        let split_leg = leg(split_owner, split_amount, false);
        let split = transfer_to(program, asset, split_owner, split_amount, authority);
        let duplicate_split = match_transfers(
            &[primary, split, split],
            &[primary_leg, split_leg],
            &asset,
        )
        .unwrap_err();
        prop_assert!(duplicate_split.is(&SvmErrorCode::SmartWalletMultipleMatchingTransfers));
    }

    #[test]
    fn post_settlement_primary_delta_arithmetic_never_wraps(
        pre in prop_oneof![Just(0), Just(1), Just(u64::MAX), any::<u64>()],
        post in prop_oneof![Just(0), Just(1), Just(u64::MAX), any::<u64>()],
        required in prop_oneof![Just(1), Just(u64::MAX), 1..=u64::MAX],
    ) {
        let mut case = fallback_case(None,required);
        case.request.payment_requirements.amount = Amount::from(required);
        case.request.payment_payload.accepted = case.request.payment_requirements.clone();
        let observation = fallback_outcome(case, pre, post, None, None);
        let passed = i128::from(post) - i128::from(pre) >= i128::from(required);
        match observation {
            r402_core::settlement::Observation::Confirmed { .. } => prop_assert!(passed),
            r402_core::settlement::Observation::Failed(rejection) => {
                prop_assert!(!passed);
                prop_assert!(rejection.is(&SvmErrorCode::PostSettlementTransferNotConfirmed));
            }
            r402_core::settlement::Observation::NotYet | r402_core::settlement::Observation::FinalizedFailure(_) => {
                return Err(TestCaseError::fail("complete balance evidence must be terminal"));
            }
        }
    }

    #[test]
    fn post_settlement_split_delta_arithmetic_never_wraps(
        primary_pre in prop_oneof![Just(0), Just(1), Just(u64::MAX), any::<u64>()],
        primary_post in prop_oneof![Just(0), Just(1), Just(u64::MAX), any::<u64>()],
        split_pre in prop_oneof![Just(0), Just(1), Just(u64::MAX), any::<u64>()],
        split_post in prop_oneof![Just(0), Just(1), Just(u64::MAX), any::<u64>()],
    ) {
        const PRIMARY_REQUIRED: u64 = 900_000;
        const SPLIT_REQUIRED: u64 = 100_000;
        let split_owner = address(31);
        let case = fallback_case(Some(Split {
            pay_to: split_owner,
            amount: SPLIT_REQUIRED,
            memo: None,
            ata_creation_required: false,
        }),PRIMARY_REQUIRED+SPLIT_REQUIRED);
        let observation = fallback_outcome(
            case,
            primary_pre,
            primary_post,
            Some(split_pre),
            Some(split_post),
        );
        let primary_delta = i128::from(primary_post) - i128::from(primary_pre);
        let split_delta = i128::from(split_post) - i128::from(split_pre);
        let passed = primary_delta >= i128::from(PRIMARY_REQUIRED)
            && split_delta == i128::from(SPLIT_REQUIRED);
        match observation {
            r402_core::settlement::Observation::Confirmed { .. } => prop_assert!(passed),
            r402_core::settlement::Observation::Failed(rejection) => {
                prop_assert!(!passed);
                prop_assert!(rejection.is(&SvmErrorCode::PostSettlementTransferNotConfirmed));
            }
            r402_core::settlement::Observation::NotYet | r402_core::settlement::Observation::FinalizedFailure(_) => {
                return Err(TestCaseError::fail("complete balance evidence must be terminal"));
            }
        }
    }
}

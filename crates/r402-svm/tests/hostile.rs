//! Hostile static-inspection corpus.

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

use base64::Engine;
mod common;

use common::*;
use r402_svm::error::SvmErrorCode;
use r402_svm::inspect::inspect;
use r402_svm::programs::{
    ATA_PROGRAM, COMPUTE_BUDGET_PROGRAM, LIGHTHOUSE_PROGRAM, MEMO_PROGRAM, TOKEN_PROGRAM,
};
use r402_svm::transaction::decode;
use solana_address::Address;
use solana_keypair::Signer;
use solana_transaction::{AccountMeta, Instruction};

#[test]
fn positive_v0_payment_passes() {
    let ctx = Ctx::new();
    let inspection = run(&ctx, &good_instructions(&ctx), &ctx.terms()).unwrap();
    assert_eq!(inspection.payer, ctx.payer_address());
    assert_eq!(inspection.token_program, TOKEN_PROGRAM);
    assert_eq!(inspection.decimals, ctx.decimals);
    assert_eq!(inspection.recipient_ata, ctx.merchant_ata());
}

#[test]
fn positive_legacy_payment_passes() {
    let ctx = Ctx::new();
    let tx = decode_good(&ctx, &good_instructions(&ctx), false);
    inspect(&tx, &ctx.terms()).unwrap();
}

#[test]
fn unknown_program_is_rejected() {
    let ctx = Ctx::new();
    let mut ixs = good_instructions(&ctx);
    ixs.push(Instruction {
        program_id: unique(99),
        accounts: vec![],
        data: vec![1],
    });
    assert_rejection(
        run(&ctx, &ixs, &ctx.terms()),
        SvmErrorCode::UnknownInstruction,
    );
}

#[test]
fn memo_before_transfer_is_order_failure() {
    let ctx = Ctx::new();
    let ixs = vec![
        limit(100),
        price(1),
        ctx.memo(),
        ctx.transfer(ctx.amount, ctx.decimals),
    ];
    assert_rejection(
        run(&ctx, &ixs, &ctx.terms()),
        SvmErrorCode::InstructionsOrder,
    );
}

#[test]
fn duplicate_compute_limit_is_order_failure() {
    let ctx = Ctx::new();
    let ixs = vec![
        limit(100),
        limit(100),
        price(1),
        ctx.transfer(ctx.amount, ctx.decimals),
        ctx.memo(),
    ];
    assert_rejection(
        run(&ctx, &ixs, &ctx.terms()),
        SvmErrorCode::InstructionsOrder,
    );
}

#[test]
fn missing_transfer_is_rejected() {
    let ctx = Ctx::new();
    let guard = Instruction {
        program_id: LIGHTHOUSE_PROGRAM,
        accounts: vec![AccountMeta::new_readonly(ctx.payer_address(), true)],
        data: vec![2],
    };
    let ixs = vec![limit(100), price(1), guard];
    assert_rejection(
        run(&ctx, &ixs, &ctx.terms()),
        SvmErrorCode::NoTransferInstruction,
    );
}

#[test]
fn malformed_compute_limit_and_price_are_rejected() {
    let ctx = Ctx::new();
    for bad in [
        Instruction {
            program_id: COMPUTE_BUDGET_PROGRAM,
            accounts: vec![],
            data: vec![2, 1],
        },
        Instruction {
            program_id: COMPUTE_BUDGET_PROGRAM,
            accounts: vec![],
            data: vec![3, 1],
        },
    ] {
        let mut ixs = good_instructions(&ctx);
        if bad.data[0] == 2 {
            ixs[0] = bad;
        } else {
            ixs[1] = bad;
        }
        let want = if ixs[0].data.len() == 2 {
            SvmErrorCode::ComputeLimitInstruction
        } else {
            SvmErrorCode::ComputePriceInstruction
        };
        assert_rejection(run(&ctx, &ixs, &ctx.terms()), want);
    }
}

#[test]
fn excessive_compute_budget_is_rejected() {
    let ctx = Ctx::new();
    let mut ixs = good_instructions(&ctx);
    ixs[0] = limit(400_001);
    assert_rejection(
        run(&ctx, &ixs, &ctx.terms()),
        SvmErrorCode::ComputeLimitInstructionTooHigh,
    );
    ixs[0] = limit(100);
    ixs[1] = price(1_000_001);
    assert_rejection(
        run(&ctx, &ixs, &ctx.terms()),
        SvmErrorCode::ComputePriceInstructionTooHigh,
    );
}

#[test]
fn amount_mint_recipient_and_memo_mismatch_are_rejected() {
    let ctx = Ctx::new();
    let cases = [
        (
            ctx.transfer(ctx.amount - 1, ctx.decimals),
            SvmErrorCode::AmountMismatch,
        ),
        (
            ctx.transfer_to(
                ctx.merchant_ata(),
                ctx.amount,
                ctx.decimals,
                ctx.payer_address(),
                unique(99),
                TOKEN_PROGRAM,
            ),
            SvmErrorCode::MintMismatch,
        ),
        (
            ctx.transfer_to(
                r402_svm::programs::associated_token_address(
                    &unique(99),
                    &ctx.mint,
                    &TOKEN_PROGRAM,
                )
                .unwrap(),
                ctx.amount,
                ctx.decimals,
                ctx.payer_address(),
                ctx.mint,
                TOKEN_PROGRAM,
            ),
            SvmErrorCode::RecipientMismatch,
        ),
    ];
    for (transfer, code) in cases {
        let ixs = vec![limit(100), price(1), transfer, ctx.memo()];
        assert_rejection(run(&ctx, &ixs, &ctx.terms()), code);
    }
    let wrong_memo = Instruction {
        program_id: MEMO_PROGRAM,
        accounts: vec![],
        data: b"wrong".to_vec(),
    };
    let ixs = vec![
        limit(100),
        price(1),
        ctx.transfer(ctx.amount, ctx.decimals),
        wrong_memo,
    ];
    assert_rejection(run(&ctx, &ixs, &ctx.terms()), SvmErrorCode::MemoMismatch);
}

#[test]
fn memo_count_zero_and_two_are_rejected() {
    let ctx = Ctx::new();
    let ixs = vec![limit(100), price(1), ctx.transfer(ctx.amount, ctx.decimals)];
    assert_rejection(run(&ctx, &ixs, &ctx.terms()), SvmErrorCode::MemoCount);
    let ixs = vec![
        limit(100),
        price(1),
        ctx.transfer(ctx.amount, ctx.decimals),
        ctx.memo(),
        ctx.memo(),
    ];
    assert_rejection(run(&ctx, &ixs, &ctx.terms()), SvmErrorCode::MemoCount);
}

#[test]
fn invalid_lighthouse_and_guard_fee_payer_are_rejected() {
    let ctx = Ctx::new();
    let mut ixs = good_instructions(&ctx);
    ixs.insert(
        0,
        Instruction {
            program_id: LIGHTHOUSE_PROGRAM,
            accounts: vec![],
            data: vec![1],
        },
    );
    assert_rejection(
        run(&ctx, &ixs, &ctx.terms()),
        SvmErrorCode::InvalidLighthouseInstruction,
    );
    let mut ixs = good_instructions(&ctx);
    ixs.insert(
        0,
        Instruction {
            program_id: LIGHTHOUSE_PROGRAM,
            accounts: vec![AccountMeta::new_readonly(ctx.fee_address(), false)],
            data: vec![2],
        },
    );
    assert_rejection(
        run(&ctx, &ixs, &ctx.terms()),
        SvmErrorCode::FeePayerTransferringFunds,
    );
}

#[test]
fn additional_transfer_without_splits_is_order_failure() {
    let ctx = Ctx::new();
    let mut ixs = good_instructions(&ctx);
    ixs.insert(3, ctx.transfer(ctx.amount, ctx.decimals));
    assert_rejection(
        run(&ctx, &ixs, &ctx.terms()),
        SvmErrorCode::InstructionsOrder,
    );
}

#[test]
fn fee_payer_in_instruction_account_is_rejected() {
    let ctx = Ctx::new();
    let mut transfer = ctx.transfer(ctx.amount, ctx.decimals);
    transfer.accounts[0] = AccountMeta::new(ctx.fee_address(), false);
    let ixs = vec![limit(100), price(1), transfer, ctx.memo()];
    assert_rejection(
        run(&ctx, &ixs, &ctx.terms()),
        SvmErrorCode::FeePayerTransferringFunds,
    );
}

#[test]
fn svm_1_unsanitised_program_index_is_rejected_not_a_panic() {
    use solana_message::{MessageHeader, compiled_instruction::CompiledInstruction, v0};
    use solana_transaction::versioned::VersionedTransaction;
    let fee = unique(99);
    let message = v0::Message {
        header: MessageHeader {
            num_required_signatures: 1,
            num_readonly_signed_accounts: 0,
            num_readonly_unsigned_accounts: 0,
        },
        account_keys: vec![fee, unique(98), unique(97)],
        recent_blockhash: solana_hash::Hash::new_from_array([1; 32]),
        instructions: vec![CompiledInstruction {
            program_id_index: 200,
            accounts: vec![0],
            data: vec![1],
        }],
        address_table_lookups: vec![],
    };
    let tx = VersionedTransaction::new_unsigned(solana_message::VersionedMessage::V0(message));
    let encoded =
        base64::engine::general_purpose::STANDARD.encode(wincode::serialize(&tx).unwrap());
    let err = decode(&encoded).unwrap_err();
    assert!(err.is(&SvmErrorCode::TransactionCouldNotBeDecoded));
}

#[test]
fn v1_is_rejected_before_instruction_inspection() {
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
    let encoded =
        base64::engine::general_purpose::STANDARD.encode(wincode::serialize(&tx).unwrap());
    let err = inspect(&decode(&encoded).unwrap(), &ctx.terms()).unwrap_err();
    assert!(err.is(&SvmErrorCode::UnsupportedTransactionVersion));
}

#[test]
fn alt_is_rejected_without_resolution() {
    let ctx = Ctx::new();
    let lookup_address = unique(45);
    let mut ixs = good_instructions(&ctx);
    if let Some(memo) = ixs.get_mut(3) {
        memo.accounts
            .push(AccountMeta::new_readonly(lookup_address, false));
    }
    let table = solana_message::AddressLookupTableAccount {
        key: unique(44),
        addresses: vec![lookup_address],
    };
    let message = solana_message::VersionedMessage::V0(
        solana_message::v0::Message::try_compile(
            &ctx.fee_address(),
            &ixs,
            &[table],
            ctx.hash.clone(),
        )
        .unwrap(),
    );
    let tx = solana_transaction::versioned::VersionedTransaction::try_new(
        message,
        &[&ctx.fee, &ctx.payer],
    )
    .unwrap();
    let encoded =
        base64::engine::general_purpose::STANDARD.encode(wincode::serialize(&tx).unwrap());
    let err = inspect(&decode(&encoded).unwrap(), &ctx.terms()).unwrap_err();
    assert!(err.is(&SvmErrorCode::SmartWalletAltResolutionNotAvailable));
}

#[test]
fn signer_ceiling_bad_signature_and_fee_payer_mismatch_are_rejected() {
    let ctx = Ctx::new();
    let extra = solana_keypair::Keypair::new();
    let guard = Instruction {
        program_id: LIGHTHOUSE_PROGRAM,
        accounts: vec![AccountMeta::new_readonly(extra.pubkey(), true)],
        data: vec![2],
    };
    let mut ixs = good_instructions(&ctx);
    ixs.push(guard);
    let message = solana_message::VersionedMessage::V0(
        solana_message::v0::Message::try_compile(&ctx.fee_address(), &ixs, &[], ctx.hash.clone())
            .unwrap(),
    );
    let tx = solana_transaction::versioned::VersionedTransaction::try_new(
        message,
        &[&ctx.fee, &ctx.payer, &extra],
    )
    .unwrap();
    let encoded =
        base64::engine::general_purpose::STANDARD.encode(wincode::serialize(&tx).unwrap());
    let mut terms = ctx.terms();
    terms.max_required_signatures = 2;
    let err = inspect(&decode(&encoded).unwrap(), &terms).unwrap_err();
    assert!(err.is(&SvmErrorCode::ExcessiveSigners));

    let mut tx = assemble(&ctx, &good_instructions(&ctx), true);
    if let Some(signature) = tx.signatures.get_mut(1) {
        *signature = solana_signature::Signature::default();
    }
    let encoded =
        base64::engine::general_purpose::STANDARD.encode(wincode::serialize(&tx).unwrap());
    let err = inspect(&decode(&encoded).unwrap(), &ctx.terms()).unwrap_err();
    assert!(err.is(&SvmErrorCode::SignatureInvalid));

    let mut terms = ctx.terms();
    terms.fee_payer = unique(55);
    let err = run(&ctx, &good_instructions(&ctx), &terms).unwrap_err();
    assert!(err.is(&SvmErrorCode::FeePayerMismatch));
}

#[test]
fn missing_price_is_rejected() {
    let ctx = Ctx::new();
    let ixs = vec![
        limit(100),
        ctx.transfer(ctx.amount, ctx.decimals),
        ctx.memo(),
    ];
    assert_rejection(
        run(&ctx, &ixs, &ctx.terms()),
        SvmErrorCode::ComputePriceInstruction,
    );
}

fn split_fixture(ctx: &Ctx) -> (Address, Vec<Instruction>, r402_svm::inspect::Terms) {
    let split_owner = unique(77);
    let split_ata =
        r402_svm::programs::associated_token_address(&split_owner, &ctx.mint, &TOKEN_PROGRAM)
            .unwrap();
    let primary = ctx.transfer(750, ctx.decimals);
    let split = ctx.transfer_to(
        split_ata,
        250,
        ctx.decimals,
        ctx.payer_address(),
        ctx.mint,
        TOKEN_PROGRAM,
    );
    let mut terms = ctx.terms();
    terms.legs = vec![
        r402_svm::wire::Leg {
            owner: ctx.merchant,
            amount: 750,
            primary: true,
            ata_creation_required: false,
        },
        r402_svm::wire::Leg {
            owner: split_owner,
            amount: 250,
            primary: false,
            ata_creation_required: false,
        },
    ];
    terms.max_splits = 1;
    (
        split_owner,
        vec![limit(100), price(1), primary, split, ctx.memo()],
        terms,
    )
}

#[test]
fn positive_split_payment_passes() {
    let ctx = Ctx::new();
    let (_split_owner, ixs, terms) = split_fixture(&ctx);
    let inspection = run(&ctx, &ixs, &terms).unwrap();
    assert_eq!(inspection.destination_atas.len(), 2);
}

#[test]
fn split_count_missing_leg_and_extra_transfer_are_rejected() {
    let ctx = Ctx::new();
    let (_owner, ixs, mut terms) = split_fixture(&ctx);
    terms.max_splits = 0;
    assert_rejection(run(&ctx, &ixs, &terms), SvmErrorCode::SplitCountExceeded);

    let (_owner, mut ixs, terms) = split_fixture(&ctx);
    ixs.remove(3);
    assert_rejection(run(&ctx, &ixs, &terms), SvmErrorCode::SplitLegUnmatched);

    let (_owner, mut ixs, terms) = split_fixture(&ctx);
    let extra_ata =
        r402_svm::programs::associated_token_address(&unique(78), &ctx.mint, &TOKEN_PROGRAM)
            .unwrap();
    ixs.insert(
        4,
        ctx.transfer_to(
            extra_ata,
            1,
            ctx.decimals,
            ctx.payer_address(),
            ctx.mint,
            TOKEN_PROGRAM,
        ),
    );
    assert_rejection(
        run(&ctx, &ixs, &terms),
        SvmErrorCode::SplitUnexpectedTransfer,
    );
}

#[test]
fn split_authority_mismatch_is_rejected() {
    let ctx = Ctx::new();
    let (_owner, mut ixs, terms) = split_fixture(&ctx);
    if let Some(split) = ixs.get_mut(3)
        && let Some(authority) = split.accounts.get_mut(3)
    {
        *authority = AccountMeta::new_readonly(unique(79), false);
    }
    assert_rejection(
        run(&ctx, &ixs, &terms),
        SvmErrorCode::SplitAuthorityMismatch,
    );
}

fn create_ix(ctx: &Ctx, owner: Address) -> Instruction {
    let ata =
        r402_svm::programs::associated_token_address(&owner, &ctx.mint, &TOKEN_PROGRAM).unwrap();
    Instruction {
        program_id: ATA_PROGRAM,
        accounts: vec![
            AccountMeta::new(ctx.fee_address(), true),
            AccountMeta::new(ata, false),
            AccountMeta::new_readonly(owner, false),
            AccountMeta::new_readonly(ctx.mint, false),
            AccountMeta::new_readonly(system_program_address(), false),
            AccountMeta::new_readonly(TOKEN_PROGRAM, false),
        ],
        data: vec![1],
    }
}

const fn system_program_address() -> Address {
    Address::from_str_const("11111111111111111111111111111111")
}

#[test]
fn positive_sponsored_ata_creation_passes() {
    let ctx = Ctx::new();
    let mut terms = ctx.terms();
    terms.ata_creation_sponsored = true;
    terms.legs[0].ata_creation_required = true;
    let ixs = vec![
        limit(100),
        price(1),
        create_ix(&ctx, ctx.merchant),
        ctx.transfer(ctx.amount, ctx.decimals),
        ctx.memo(),
    ];
    run(&ctx, &ixs, &terms).unwrap();
}

#[test]
fn unauthorized_ata_creation_is_rejected() {
    let ctx = Ctx::new();
    let ixs = vec![
        limit(100),
        price(1),
        create_ix(&ctx, ctx.merchant),
        ctx.transfer(ctx.amount, ctx.decimals),
        ctx.memo(),
    ];
    assert_rejection(
        run(&ctx, &ixs, &ctx.terms()),
        SvmErrorCode::SplitAtaCreationNotAuthorized,
    );
}

#[test]
fn matched_tuple_transfer_is_rejected() {
    use r402_svm::inspect::TupleInstruction;
    let ctx = Ctx::new();
    let transfer = ctx.transfer(ctx.amount, ctx.decimals);
    let mut terms = ctx.terms();
    terms.preflight = vec![TupleInstruction {
        program: TOKEN_PROGRAM,
        data: transfer.data.clone(),
    }];
    let ixs = vec![transfer, limit(100), price(1), ctx.memo()];
    assert_rejection(
        run(&ctx, &ixs, &terms),
        SvmErrorCode::PreflightPostflightTransferNotAllowed,
    );
}

#[test]
fn matched_tuple_fee_payer_is_rejected_with_tuple_code() {
    use r402_svm::inspect::TupleInstruction;
    let ctx = Ctx::new();
    let hook = Instruction {
        program_id: MEMO_PROGRAM,
        accounts: vec![AccountMeta::new_readonly(ctx.fee_address(), false)],
        data: b"hook".to_vec(),
    };
    let mut terms = ctx.terms();
    terms.postflight = vec![TupleInstruction {
        program: MEMO_PROGRAM,
        data: b"hook".to_vec(),
    }];
    let ixs = vec![
        limit(100),
        price(1),
        ctx.transfer(ctx.amount, ctx.decimals),
        ctx.memo(),
        hook,
    ];
    assert_rejection(
        run(&ctx, &ixs, &terms),
        SvmErrorCode::PreflightPostflightFeePayerNotIsolated,
    );
}

#[test]
fn positive_payment_allows_interspersed_valid_guards() {
    let ctx = Ctx::new();
    let guard = || Instruction {
        program_id: LIGHTHOUSE_PROGRAM,
        accounts: vec![],
        data: vec![2],
    };
    let ixs = vec![
        guard(),
        limit(100),
        price(1),
        guard(),
        ctx.transfer(ctx.amount, ctx.decimals),
        guard(),
        ctx.memo(),
        guard(),
    ];
    run(&ctx, &ixs, &ctx.terms()).unwrap();
}

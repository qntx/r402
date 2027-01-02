//! Hostile static-inspection corpus.

#![allow(
    unused_crate_dependencies,
    reason = "each test binary uses a subset of the dependencies"
)]
#![allow(clippy::tests_outside_test_module, reason = "single test file")]
#![allow(
    clippy::unwrap_used,
    clippy::unwrap_in_result,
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

/// req: SCHEME-EXACT-SVM-037
/// req: SCHEME-EXACT-SVM-045
/// req: SCHEME-EXACT-SVM-046
/// req: SCHEME-EXACT-SVM-048
/// req: SCHEME-EXACT-SVM-049
/// req: SCHEME-EXACT-SVM-089
/// req: SCHEME-EXACT-SVM-101
/// req: SCHEME-EXACT-SVM-117
#[test]
fn positive_v0_payment_passes() {
    let ctx = Ctx::new();
    let inspection = run(&ctx, &good_instructions(&ctx), &ctx.terms()).unwrap();
    assert_eq!(inspection.payer, ctx.payer_address());
    assert_eq!(inspection.token_program, TOKEN_PROGRAM);
    assert_eq!(inspection.decimals, ctx.decimals);
    assert_eq!(inspection.recipient_ata, ctx.merchant_ata());
}

/// req: SCHEME-EXACT-SVM-101
/// req: SCHEME-EXACT-SVM-117
#[test]
fn positive_legacy_payment_passes() {
    let ctx = Ctx::new();
    let tx = decode_good(&ctx, &good_instructions(&ctx), false);
    inspect_static(&tx, &ctx.terms()).unwrap();
}

/// req: SCHEME-EXACT-SVM-112
/// req: SCHEME-EXACT-SVM-121
/// req: SCHEME-EXACT-SVM-124
/// req: SCHEME-EXACT-SVM-136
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

/// req: SCHEME-EXACT-SVM-103
/// req: SCHEME-EXACT-SVM-105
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

/// req: SCHEME-EXACT-SVM-103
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

/// req: SCHEME-EXACT-SVM-050
/// req: SCHEME-EXACT-SVM-106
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

/// req: SCHEME-EXACT-SVM-091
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

/// req: SCHEME-EXACT-SVM-090
/// req: SCHEME-EXACT-SVM-118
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

/// req: SCHEME-EXACT-SVM-049
/// req: SCHEME-EXACT-SVM-045
/// req: SCHEME-EXACT-SVM-048
/// req: SCHEME-EXACT-SVM-052
/// req: SCHEME-EXACT-SVM-222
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

/// req: SCHEME-EXACT-SVM-222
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

/// req: SCHEME-EXACT-SVM-108
/// req: SCHEME-EXACT-SVM-109
/// req: SCHEME-EXACT-SVM-110
/// req: SCHEME-EXACT-SVM-111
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

fn lighthouse_rejection(data: &[u8]) {
    let ctx = Ctx::new();
    let mut ixs = good_instructions(&ctx);
    ixs.insert(
        0,
        Instruction {
            program_id: LIGHTHOUSE_PROGRAM,
            accounts: vec![],
            data: data.to_vec(),
        },
    );
    assert_rejection(
        run(&ctx, &ixs, &ctx.terms()),
        SvmErrorCode::InvalidLighthouseInstruction,
    );
}

#[test]
fn lighthouse_memory_write_is_rejected() {
    lighthouse_rejection(&[0]);
}

#[test]
fn lighthouse_memory_close_is_rejected() {
    lighthouse_rejection(&[1]);
}

#[test]
fn lighthouse_empty_data_is_rejected() {
    lighthouse_rejection(&[]);
}

#[test]
fn lighthouse_unknown_variant_18_is_rejected() {
    lighthouse_rejection(&[18]);
}

#[test]
fn lighthouse_assertion_variants_are_accepted_before_protocol() {
    for variant in 2..=17 {
        let ctx = Ctx::new();
        let mut ixs = good_instructions(&ctx);
        ixs.insert(
            0,
            Instruction {
                program_id: LIGHTHOUSE_PROGRAM,
                accounts: vec![],
                data: vec![variant],
            },
        );
        run(&ctx, &ixs, &ctx.terms()).unwrap();
    }
}

#[test]
fn lighthouse_assertion_variants_are_accepted_interspersed() {
    for variant in 2..=17 {
        let ctx = Ctx::new();
        let mut ixs = good_instructions(&ctx);
        ixs.insert(
            3,
            Instruction {
                program_id: LIGHTHOUSE_PROGRAM,
                accounts: vec![],
                data: vec![variant],
            },
        );
        run(&ctx, &ixs, &ctx.terms()).unwrap();
    }
}

#[test]
fn lighthouse_assertion_variants_are_accepted_after_protocol() {
    for variant in 2..=17 {
        let ctx = Ctx::new();
        let mut ixs = good_instructions(&ctx);
        ixs.push(Instruction {
            program_id: LIGHTHOUSE_PROGRAM,
            accounts: vec![],
            data: vec![variant],
        });
        run(&ctx, &ixs, &ctx.terms()).unwrap();
    }
}

/// req: SCHEME-EXACT-SVM-049
/// req: SCHEME-EXACT-SVM-051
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

/// req: SCHEME-EXACT-SVM-071
/// req: SCHEME-EXACT-SVM-072
/// req: SCHEME-EXACT-SVM-073
/// req: SCHEME-EXACT-SVM-074
/// req: SCHEME-EXACT-SVM-081
/// req: SCHEME-EXACT-SVM-085
/// req: SCHEME-EXACT-SVM-099
/// req: SCHEME-EXACT-SVM-158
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

fn unsanitised_v0(message: solana_message::v0::Message) -> r402_core::error::Rejection {
    let tx = solana_transaction::versioned::VersionedTransaction::new_unsigned(
        solana_message::VersionedMessage::V0(message),
    );
    let encoded =
        base64::engine::general_purpose::STANDARD.encode(wincode::serialize(&tx).unwrap());
    decode(&encoded).unwrap_err()
}

fn v0_shape(
    header: solana_message::MessageHeader,
    instruction: solana_message::compiled_instruction::CompiledInstruction,
) -> solana_message::v0::Message {
    solana_message::v0::Message {
        header,
        account_keys: vec![unique(99), unique(98), unique(97)],
        recent_blockhash: solana_hash::Hash::new_from_array([1; 32]),
        instructions: vec![instruction],
        address_table_lookups: vec![],
    }
}

#[test]
fn unsanitised_account_index_is_rejected_not_a_panic() {
    use solana_message::{MessageHeader, compiled_instruction::CompiledInstruction};
    let err = unsanitised_v0(v0_shape(
        MessageHeader {
            num_required_signatures: 1,
            num_readonly_signed_accounts: 0,
            num_readonly_unsigned_accounts: 0,
        },
        CompiledInstruction {
            program_id_index: 2,
            accounts: vec![200],
            data: vec![1],
        },
    ));
    assert!(err.is(&SvmErrorCode::TransactionCouldNotBeDecoded));
}

#[test]
fn unsanitised_signature_header_is_rejected_not_a_panic() {
    use solana_message::{MessageHeader, compiled_instruction::CompiledInstruction};
    let err = unsanitised_v0(v0_shape(
        MessageHeader {
            num_required_signatures: 4,
            num_readonly_signed_accounts: 0,
            num_readonly_unsigned_accounts: 0,
        },
        CompiledInstruction {
            program_id_index: 2,
            accounts: vec![0],
            data: vec![1],
        },
    ));
    assert!(err.is(&SvmErrorCode::TransactionCouldNotBeDecoded));
}

#[test]
fn noncanonical_compact_u16_is_rejected() {
    let ctx = Ctx::new();
    let tx = assemble(&ctx, &good_instructions(&ctx), true);
    let mut wire = wincode::serialize(&tx).unwrap();
    assert_eq!(wire[0], 2);
    wire[0] = 0x82;
    wire.insert(1, 0);
    let encoded = base64::engine::general_purpose::STANDARD.encode(wire);
    assert!(
        decode(&encoded)
            .unwrap_err()
            .is(&SvmErrorCode::TransactionCouldNotBeDecoded)
    );
}

/// req: SCHEME-EXACT-SVM-062
/// req: SCHEME-EXACT-SVM-063
/// req: SCHEME-EXACT-SVM-065
/// req: SCHEME-EXACT-SVM-066
/// req: SCHEME-EXACT-SVM-067
/// req: SCHEME-EXACT-SVM-092
/// req: SCHEME-EXACT-SVM-093
/// req: SCHEME-EXACT-SVM-102
/// req: SCHEME-EXACT-SVM-118
/// req: SCHEME-EXACT-SVM-209
/// req: SCHEME-EXACT-SVM-210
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
    let err = inspect_static(&decode(&encoded).unwrap(), &ctx.terms()).unwrap_err();
    assert!(
        err.rejection()
            .is(&SvmErrorCode::UnsupportedTransactionVersion)
    );
}

/// req: SCHEME-EXACT-SVM-082
#[test]
fn alt_resolved_keys_participate_in_static_inspection() {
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
    let decoded = decode(&encoded).unwrap();
    let mut keys = decoded.transaction().message.static_account_keys().to_vec();
    keys.push(lookup_address);
    inspect(&decoded, &keys, &ctx.terms()).unwrap();

    let err = inspect_static(&decoded, &ctx.terms()).unwrap_err();
    assert!(
        err.rejection()
            .is(&SvmErrorCode::TransactionCouldNotBeDecoded)
    );
    assert!(!err.is_recoverable_layout());
}

/// req: SCHEME-EXACT-SVM-087
/// req: SCHEME-EXACT-SVM-088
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
    let err = inspect_static(&decode(&encoded).unwrap(), &terms).unwrap_err();
    assert!(err.rejection().is(&SvmErrorCode::ExcessiveSigners));

    let mut tx = assemble(&ctx, &good_instructions(&ctx), true);
    if let Some(signature) = tx.signatures.get_mut(1) {
        *signature = solana_signature::Signature::default();
    }
    let encoded =
        base64::engine::general_purpose::STANDARD.encode(wincode::serialize(&tx).unwrap());
    let err = inspect_static(&decode(&encoded).unwrap(), &ctx.terms()).unwrap_err();
    assert!(err.rejection().is(&SvmErrorCode::SignatureInvalid));

    let mut terms = ctx.terms();
    terms.fee_payer = unique(55);
    let err = run(&ctx, &good_instructions(&ctx), &terms).unwrap_err();
    assert!(err.rejection().is(&SvmErrorCode::FeePayerMismatch));
}

/// req: SCHEME-EXACT-SVM-101
/// req: SCHEME-EXACT-SVM-103
#[test]
fn missing_price_is_an_order_failure() {
    let ctx = Ctx::new();
    let ixs = vec![
        limit(100),
        ctx.transfer(ctx.amount, ctx.decimals),
        ctx.memo(),
    ];
    assert_rejection(
        run(&ctx, &ixs, &ctx.terms()),
        SvmErrorCode::InstructionsOrder,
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

/// req: SCHEME-EXACT-SVM-180
/// req: SCHEME-EXACT-SVM-035
/// req: SCHEME-EXACT-SVM-036
/// req: SCHEME-EXACT-SVM-053
/// req: SCHEME-EXACT-SVM-119
/// req: SCHEME-EXACT-SVM-166
/// req: SCHEME-EXACT-SVM-168
/// req: SCHEME-EXACT-SVM-169
/// req: SCHEME-EXACT-SVM-170
/// req: SCHEME-EXACT-SVM-171
/// req: SCHEME-EXACT-SVM-173
/// req: SCHEME-EXACT-SVM-174
/// req: SCHEME-EXACT-SVM-177
/// req: SCHEME-EXACT-SVM-182
/// req: SCHEME-EXACT-SVM-207
#[test]
fn positive_split_payment_passes() {
    let ctx = Ctx::new();
    let (_split_owner, ixs, terms) = split_fixture(&ctx);
    let inspection = run(&ctx, &ixs, &terms).unwrap();
    assert_eq!(inspection.destination_atas.len(), 2);
}

/// req: SCHEME-EXACT-SVM-178
/// req: SCHEME-EXACT-SVM-179
/// req: SCHEME-EXACT-SVM-180
/// req: SCHEME-EXACT-SVM-181
/// req: SCHEME-EXACT-SVM-195
/// req: SCHEME-EXACT-SVM-199
/// req: SCHEME-EXACT-SVM-200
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

/// req: SCHEME-EXACT-SVM-052
/// req: SCHEME-EXACT-SVM-053
/// req: SCHEME-EXACT-SVM-181
/// req: SCHEME-EXACT-SVM-182
#[test]
fn primary_overpayment_is_allowed_but_split_overpayment_is_rejected() {
    let ctx = Ctx::new();
    let ixs = vec![
        limit(100),
        price(1),
        ctx.transfer(ctx.amount + 1, ctx.decimals),
        ctx.memo(),
    ];
    run(&ctx, &ixs, &ctx.terms()).unwrap();

    let (_owner, mut ixs, terms) = split_fixture(&ctx);
    ixs[2] = ctx.transfer(751, ctx.decimals);
    run(&ctx, &ixs, &terms).unwrap();

    let (_owner, mut ixs, terms) = split_fixture(&ctx);
    let split_ata =
        r402_svm::programs::associated_token_address(&unique(77), &ctx.mint, &TOKEN_PROGRAM)
            .unwrap();
    ixs[3] = ctx.transfer_to(
        split_ata,
        251,
        ctx.decimals,
        ctx.payer_address(),
        ctx.mint,
        TOKEN_PROGRAM,
    );
    assert_rejection(run(&ctx, &ixs, &terms), SvmErrorCode::AmountMismatch);
}

/// req: SCHEME-EXACT-SVM-201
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

/// req: SCHEME-EXACT-SVM-038
/// req: SCHEME-EXACT-SVM-039
/// req: SCHEME-EXACT-SVM-040
/// req: SCHEME-EXACT-SVM-077
/// req: SCHEME-EXACT-SVM-086
/// req: SCHEME-EXACT-SVM-185
/// req: SCHEME-EXACT-SVM-188
/// req: SCHEME-EXACT-SVM-191
/// req: SCHEME-EXACT-SVM-192
/// req: SCHEME-EXACT-SVM-207
/// req: SCHEME-EXACT-SVM-213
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

/// req: SCHEME-EXACT-SVM-040
/// req: SCHEME-EXACT-SVM-081
/// req: SCHEME-EXACT-SVM-085
/// req: SCHEME-EXACT-SVM-086
/// req: SCHEME-EXACT-SVM-185
/// req: SCHEME-EXACT-SVM-186
/// req: SCHEME-EXACT-SVM-189
/// req: SCHEME-EXACT-SVM-196
/// req: SCHEME-EXACT-SVM-213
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

/// req: SCHEME-EXACT-SVM-129
/// req: SCHEME-EXACT-SVM-130
#[test]
fn matched_tuple_transfer_is_rejected() {
    use r402_svm::inspect::InstructionIdentity;
    let ctx = Ctx::new();
    let transfer = ctx.transfer(ctx.amount, ctx.decimals);
    let mut terms = ctx.terms();
    terms.preflight = vec![vec![InstructionIdentity {
        program: TOKEN_PROGRAM,
        discriminator: transfer.data.clone(),
    }]];
    let ixs = vec![transfer, limit(100), price(1), ctx.memo()];
    assert_rejection(
        run(&ctx, &ixs, &terms),
        SvmErrorCode::PreflightPostflightTransferNotAllowed,
    );
}

/// req: SCHEME-EXACT-SVM-125
/// req: SCHEME-EXACT-SVM-128
/// req: SCHEME-EXACT-SVM-134
#[test]
fn matched_tuple_fee_payer_is_rejected_with_tuple_code() {
    use r402_svm::inspect::InstructionIdentity;
    let ctx = Ctx::new();
    let hook = Instruction {
        program_id: MEMO_PROGRAM,
        accounts: vec![AccountMeta::new_readonly(ctx.fee_address(), false)],
        data: b"hook".to_vec(),
    };
    let mut terms = ctx.terms();
    terms.postflight = vec![vec![InstructionIdentity {
        program: MEMO_PROGRAM,
        discriminator: b"hook".to_vec(),
    }]];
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

/// req: SCHEME-EXACT-SVM-101
/// req: SCHEME-EXACT-SVM-108
/// req: SCHEME-EXACT-SVM-109
/// req: SCHEME-EXACT-SVM-111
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

fn assemble_fee_only(
    ctx: &Ctx,
    instructions: &[Instruction],
) -> solana_transaction::versioned::VersionedTransaction {
    let message = solana_message::VersionedMessage::V0(
        solana_message::v0::Message::try_compile(
            &ctx.fee_address(),
            instructions,
            &[],
            ctx.hash.clone(),
        )
        .unwrap(),
    );
    solana_transaction::versioned::VersionedTransaction::try_new(message, &[&ctx.fee]).unwrap()
}

fn inspect_fee_only(
    ctx: &Ctx,
    instructions: &[Instruction],
    terms: &r402_svm::inspect::Terms,
) -> Result<r402_svm::inspect::Inspection, r402_svm::inspect::InspectionFailure> {
    let encoded = base64::engine::general_purpose::STANDARD
        .encode(wincode::serialize(&assemble_fee_only(ctx, instructions)).unwrap());
    inspect_static(&decode(&encoded).unwrap(), terms)
}

/// req: SCHEME-EXACT-SVM-090
/// req: SCHEME-EXACT-SVM-118
#[test]
fn compute_unit_price_boundary_is_micro_lamports() {
    let ctx = Ctx::new();
    let mut terms = ctx.terms();
    terms.max_priority_fee_micro_lamports = 5_000_000;
    let mut ixs = good_instructions(&ctx);
    ixs[1] = price(5_000_000);
    run(&ctx, &ixs, &terms).unwrap();
    ixs[1] = price(5_000_001);
    assert_rejection(
        run(&ctx, &ixs, &terms),
        SvmErrorCode::ComputePriceInstructionTooHigh,
    );
}

/// req: SCHEME-EXACT-SVM-101
/// req: SCHEME-EXACT-SVM-103
#[test]
fn reordered_compute_budget_is_an_order_failure() {
    let ctx = Ctx::new();
    let mut ixs = good_instructions(&ctx);
    ixs.swap(0, 1);
    assert_rejection(
        run(&ctx, &ixs, &ctx.terms()),
        SvmErrorCode::InstructionsOrder,
    );
}

/// req: SCHEME-EXACT-SVM-101
/// req: SCHEME-EXACT-SVM-103
#[test]
fn transfer_before_compute_budget_is_an_order_failure() {
    let ctx = Ctx::new();
    let ixs = vec![
        ctx.transfer(ctx.amount, ctx.decimals),
        limit(100),
        price(1),
        ctx.memo(),
    ];
    assert_rejection(
        run(&ctx, &ixs, &ctx.terms()),
        SvmErrorCode::InstructionsOrder,
    );
}

/// req: SCHEME-EXACT-SVM-106
#[test]
fn ordered_prefix_without_transfer_is_no_transfer() {
    let ctx = Ctx::new();
    for ixs in [vec![limit(100), price(1)], vec![limit(100)], vec![]] {
        assert_rejection(
            inspect_fee_only(&ctx, &ixs, &ctx.terms()),
            SvmErrorCode::NoTransferInstruction,
        );
    }
}

/// req: SCHEME-EXACT-SVM-072
/// req: SCHEME-EXACT-SVM-073
/// req: SCHEME-EXACT-SVM-085
/// req: SCHEME-EXACT-SVM-158
#[test]
fn fee_payer_as_transfer_authority_is_rejected() {
    let ctx = Ctx::new();
    let transfer = ctx.transfer_to(
        ctx.merchant_ata(),
        ctx.amount,
        ctx.decimals,
        ctx.fee_address(),
        ctx.mint,
        TOKEN_PROGRAM,
    );
    let ixs = vec![limit(100), price(1), transfer, ctx.memo()];
    assert_rejection(
        inspect_fee_only(&ctx, &ixs, &ctx.terms()),
        SvmErrorCode::FeePayerTransferringFunds,
    );
}

/// req: SCHEME-EXACT-SVM-049
#[test]
fn fee_payer_as_foreign_destination_owner_is_recipient_mismatch() {
    let ctx = Ctx::new();
    let fee_ata =
        r402_svm::programs::associated_token_address(&ctx.fee_address(), &ctx.mint, &TOKEN_PROGRAM)
            .unwrap();
    let transfer = ctx.transfer_to(
        fee_ata,
        ctx.amount,
        ctx.decimals,
        ctx.payer_address(),
        ctx.mint,
        TOKEN_PROGRAM,
    );
    let ixs = vec![limit(100), price(1), transfer, ctx.memo()];
    assert_rejection(
        run(&ctx, &ixs, &ctx.terms()),
        SvmErrorCode::RecipientMismatch,
    );
}

fn sponsored_ata_terms(ctx: &Ctx) -> r402_svm::inspect::Terms {
    let mut terms = ctx.terms();
    terms.ata_creation_sponsored = true;
    terms.legs[0].ata_creation_required = true;
    terms
}

fn ata_instructions(ctx: &Ctx, create: Instruction) -> Vec<Instruction> {
    vec![
        limit(100),
        price(1),
        create,
        ctx.transfer(ctx.amount, ctx.decimals),
        ctx.memo(),
    ]
}

fn assert_create_rejected(ctx: &Ctx, create: Instruction, terms: &r402_svm::inspect::Terms) {
    assert_rejection(
        run(ctx, &ata_instructions(ctx, create), terms),
        SvmErrorCode::SplitAtaCreationNotAuthorized,
    );
}

#[test]
fn unsponsored_ata_creation_is_rejected() {
    let ctx = Ctx::new();
    assert_create_rejected(&ctx, create_ix(&ctx, ctx.merchant), &ctx.terms());
}

#[test]
fn unmarked_ata_creation_is_rejected() {
    let ctx = Ctx::new();
    let mut terms = ctx.terms();
    terms.ata_creation_sponsored = true;
    assert_create_rejected(&ctx, create_ix(&ctx, ctx.merchant), &terms);
}

#[test]
fn wrong_derived_ata_creation_is_rejected() {
    let ctx = Ctx::new();
    let mut create = create_ix(&ctx, ctx.merchant);
    create.accounts[1] = AccountMeta::new(unique(81), false);
    assert_create_rejected(&ctx, create, &sponsored_ata_terms(&ctx));
}

#[test]
fn non_idempotent_create_is_rejected() {
    let ctx = Ctx::new();
    let mut create = create_ix(&ctx, ctx.merchant);
    create.data = vec![0];
    assert_create_rejected(&ctx, create, &sponsored_ata_terms(&ctx));
}

#[test]
fn wrong_ata_funding_payer_is_rejected() {
    let ctx = Ctx::new();
    let mut create = create_ix(&ctx, ctx.merchant);
    create.accounts[0] = AccountMeta::new(ctx.payer_address(), true);
    assert_create_rejected(&ctx, create, &sponsored_ata_terms(&ctx));
}

#[test]
fn duplicate_ata_creation_is_rejected() {
    let ctx = Ctx::new();
    let create = create_ix(&ctx, ctx.merchant);
    let ixs = vec![
        limit(100),
        price(1),
        create.clone(),
        create,
        ctx.transfer(ctx.amount, ctx.decimals),
        ctx.memo(),
    ];
    assert_rejection(
        run(&ctx, &ixs, &sponsored_ata_terms(&ctx)),
        SvmErrorCode::SplitAtaCreationNotAuthorized,
    );
}

/// req: SCHEME-EXACT-SVM-079
/// req: SCHEME-EXACT-SVM-080
#[test]
fn fee_payer_can_own_its_marked_created_ata() {
    let ctx = Ctx::new();
    let mut terms = ctx.terms();
    terms.ata_creation_sponsored = true;
    terms.legs[0].owner = ctx.fee_address();
    terms.legs[0].ata_creation_required = true;
    let fee_ata =
        r402_svm::programs::associated_token_address(&ctx.fee_address(), &ctx.mint, &TOKEN_PROGRAM)
            .unwrap();
    let transfer = ctx.transfer_to(
        fee_ata,
        ctx.amount,
        ctx.decimals,
        ctx.payer_address(),
        ctx.mint,
        TOKEN_PROGRAM,
    );
    let ixs = vec![
        limit(100),
        price(1),
        create_ix(&ctx, ctx.fee_address()),
        transfer,
        ctx.memo(),
    ];
    run(&ctx, &ixs, &terms).unwrap();
}

#[test]
fn fee_payer_can_receive_when_it_is_pay_to() {
    let ctx = Ctx::new();
    let mut terms = ctx.terms();
    terms.legs[0].owner = ctx.fee_address();
    let fee_ata =
        r402_svm::programs::associated_token_address(&ctx.fee_address(), &ctx.mint, &TOKEN_PROGRAM)
            .unwrap();
    let transfer = ctx.transfer_to(
        fee_ata,
        ctx.amount,
        ctx.decimals,
        ctx.payer_address(),
        ctx.mint,
        TOKEN_PROGRAM,
    );
    let ixs = vec![limit(100), price(1), transfer, ctx.memo()];
    run(&ctx, &ixs, &terms).unwrap();
}

/// req: SCHEME-EXACT-SVM-101
#[test]
fn token_2022_transfer_is_accepted_at_inspection() {
    use r402_svm::programs::TOKEN_2022_PROGRAM;
    let ctx = Ctx::new();
    let destination =
        r402_svm::programs::associated_token_address(&ctx.merchant, &ctx.mint, &TOKEN_2022_PROGRAM)
            .unwrap();
    let transfer = ctx.transfer_to(
        destination,
        ctx.amount,
        ctx.decimals,
        ctx.payer_address(),
        ctx.mint,
        TOKEN_2022_PROGRAM,
    );
    let ixs = vec![limit(100), price(1), transfer, ctx.memo()];
    let inspection = run(&ctx, &ixs, &ctx.terms()).unwrap();
    assert_eq!(inspection.token_program, TOKEN_2022_PROGRAM);
}

#[test]
fn transfer_hook_shaped_transfer_is_not_a_transfer() {
    let ctx = Ctx::new();
    let mut transfer = ctx.transfer(ctx.amount, ctx.decimals);
    transfer
        .accounts
        .push(AccountMeta::new_readonly(unique(88), false));
    let ixs = vec![limit(100), price(1), transfer, ctx.memo()];
    assert_rejection(
        run(&ctx, &ixs, &ctx.terms()),
        SvmErrorCode::NoTransferInstruction,
    );
}

/// req: SCHEME-EXACT-SVM-064
/// req: SCHEME-EXACT-SVM-175
#[test]
fn oversized_v0_transaction_is_rejected() {
    let ctx = Ctx::new();
    let mut memo = ctx.memo();
    memo.data = vec![b'x'; 1_300];
    let ixs = vec![
        limit(100),
        price(1),
        ctx.transfer(ctx.amount, ctx.decimals),
        memo,
    ];
    let encoded = encoded(&ctx, &ixs, true);
    let err = inspect_static(&decode(&encoded).unwrap(), &ctx.terms()).unwrap_err();
    assert!(err.rejection().is(&SvmErrorCode::TransactionSizeExceeded));
}

#[test]
fn truncated_wire_bytes_are_rejected() {
    let ctx = Ctx::new();
    let tx = assemble(&ctx, &good_instructions(&ctx), true);
    let mut wire = wincode::serialize(&tx).unwrap();
    wire.truncate(wire.len() - 2);
    let encoded = base64::engine::general_purpose::STANDARD.encode(wire);
    let err = decode(&encoded).unwrap_err();
    assert!(err.is(&SvmErrorCode::TransactionCouldNotBeDecoded));
}

#[test]
fn non_canonical_compact_u16_is_rejected() {
    let ctx = Ctx::new();
    let tx = assemble(&ctx, &good_instructions(&ctx), true);
    let mut wire = wincode::serialize(&tx).unwrap();
    assert_eq!(wire[0], 2);
    wire.splice(0..1, [0x82, 0x00]);
    let encoded = base64::engine::general_purpose::STANDARD.encode(wire);
    let err = decode(&encoded).unwrap_err();
    assert!(err.is(&SvmErrorCode::TransactionCouldNotBeDecoded));
}

/// req: SCHEME-EXACT-SVM-112
#[test]
fn durable_nonce_first_instruction_is_unknown() {
    let ctx = Ctx::new();
    let nonce = Instruction {
        program_id: system_program_address(),
        accounts: vec![],
        data: vec![4, 0, 0, 0],
    };
    let mut ixs = vec![nonce];
    ixs.extend(good_instructions(&ctx));
    assert_rejection(
        run(&ctx, &ixs, &ctx.terms()),
        SvmErrorCode::UnknownInstruction,
    );
}

/// req: SCHEME-EXACT-SVM-121
/// req: SCHEME-EXACT-SVM-124
/// req: SCHEME-EXACT-SVM-126
/// req: SCHEME-EXACT-SVM-127
/// req: SCHEME-EXACT-SVM-133
/// req: SCHEME-EXACT-SVM-135
#[test]
fn tuple_configuration_order_prefix_and_empty_discriminator() {
    use r402_svm::inspect::InstructionIdentity;
    let ctx = Ctx::new();
    let hook = Instruction {
        program_id: unique(66),
        accounts: vec![],
        data: b"hook-extra".to_vec(),
    };
    let mut terms = ctx.terms();
    terms.preflight = vec![
        vec![InstructionIdentity {
            program: unique(66),
            discriminator: b"no-match".to_vec(),
        }],
        vec![InstructionIdentity {
            program: unique(66),
            discriminator: b"hook".to_vec(),
        }],
    ];
    let mut ixs = vec![hook];
    ixs.extend(good_instructions(&ctx));
    run(&ctx, &ixs, &terms).unwrap();

    terms.preflight = vec![vec![InstructionIdentity {
        program: unique(66),
        discriminator: Vec::new(),
    }]];
    assert_rejection(run(&ctx, &ixs, &terms), SvmErrorCode::UnknownInstruction);

    terms.preflight = Vec::new();
    run(&ctx, &good_instructions(&ctx), &terms).unwrap();
}

/// req: SCHEME-EXACT-SVM-121
/// req: SCHEME-EXACT-SVM-131
/// req: SCHEME-EXACT-SVM-132
/// req: SCHEME-EXACT-SVM-138
#[test]
fn postflight_tuple_match_is_stripped() {
    use r402_svm::inspect::InstructionIdentity;
    let ctx = Ctx::new();
    let hook = Instruction {
        program_id: MEMO_PROGRAM,
        accounts: vec![],
        data: b"postflight-data".to_vec(),
    };
    let mut terms = ctx.terms();
    terms.postflight = vec![vec![InstructionIdentity {
        program: MEMO_PROGRAM,
        discriminator: b"postflight".to_vec(),
    }]];
    let mut ixs = good_instructions(&ctx);
    ixs.push(hook);
    run(&ctx, &ixs, &terms).unwrap();
}

/// req: SCHEME-EXACT-SVM-207
#[test]
fn create_after_transfer_is_an_order_failure() {
    let ctx = Ctx::new();
    let mut terms = ctx.terms();
    terms.ata_creation_sponsored = true;
    terms.legs[0].ata_creation_required = true;
    let ixs = vec![
        limit(100),
        price(1),
        ctx.transfer(ctx.amount, ctx.decimals),
        create_ix(&ctx, ctx.merchant),
        ctx.memo(),
    ];
    assert_rejection(run(&ctx, &ixs, &terms), SvmErrorCode::InstructionsOrder);
}

#[test]
fn repeated_memos_are_accepted_without_required_memo() {
    let ctx = Ctx::new();
    let mut terms = ctx.terms();
    terms.memo = None;
    let ixs = vec![
        limit(100),
        price(1),
        ctx.transfer(ctx.amount, ctx.decimals),
        ctx.memo(),
        ctx.memo(),
    ];
    run(&ctx, &ixs, &terms).unwrap();
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "one table maps each failure site to its structural class"
)]
fn inspection_failures_are_structurally_classified_for_path_selection() {
    let ctx = Ctx::new();
    let cases: Vec<(
        Vec<Instruction>,
        r402_svm::inspect::Terms,
        SvmErrorCode,
        bool,
    )> = {
        let mut unknown = good_instructions(&ctx);
        unknown.push(Instruction {
            program_id: unique(99),
            accounts: vec![],
            data: vec![1],
        });

        let mut order = good_instructions(&ctx);
        order.swap(0, 2);

        let mut malformed_limit = good_instructions(&ctx);
        malformed_limit[0].data = vec![2];

        let mut malformed_price = good_instructions(&ctx);
        malformed_price[1].data = vec![3];

        let missing_transfer = vec![
            limit(100),
            price(1),
            Instruction {
                program_id: LIGHTHOUSE_PROGRAM,
                accounts: vec![AccountMeta::new_readonly(ctx.payer_address(), true)],
                data: vec![2],
            },
        ];

        let (_owner, mut too_few_split, split_terms) = split_fixture(&ctx);
        too_few_split.remove(3);

        let mut mixed_split = split_fixture(&ctx).1;
        let split_owner = unique(77);
        let token2022_ata = r402_svm::programs::associated_token_address(
            &split_owner,
            &ctx.mint,
            &r402_svm::programs::TOKEN_2022_PROGRAM,
        )
        .unwrap();
        mixed_split[3] = ctx.transfer_to(
            token2022_ata,
            250,
            ctx.decimals,
            ctx.payer_address(),
            ctx.mint,
            r402_svm::programs::TOKEN_2022_PROGRAM,
        );

        let amount = vec![
            limit(100),
            price(1),
            ctx.transfer(ctx.amount - 1, ctx.decimals),
            ctx.memo(),
        ];
        let mut decimal_mismatch = split_fixture(&ctx).1;
        if let Some(byte) = decimal_mismatch
            .get_mut(3)
            .and_then(|instruction| instruction.data.get_mut(9))
        {
            *byte = ctx.decimals.saturating_add(1);
        }

        let mut too_high = ctx.terms();
        too_high.max_compute_units = 99;
        let high_layout = good_instructions(&ctx);

        vec![
            (unknown, ctx.terms(), SvmErrorCode::UnknownInstruction, true),
            (order, ctx.terms(), SvmErrorCode::InstructionsOrder, true),
            (
                malformed_limit,
                ctx.terms(),
                SvmErrorCode::ComputeLimitInstruction,
                true,
            ),
            (
                malformed_price,
                ctx.terms(),
                SvmErrorCode::ComputePriceInstruction,
                true,
            ),
            (
                missing_transfer,
                ctx.terms(),
                SvmErrorCode::NoTransferInstruction,
                true,
            ),
            (
                too_few_split,
                split_terms.clone(),
                SvmErrorCode::SplitLegUnmatched,
                true,
            ),
            (
                mixed_split,
                split_terms,
                SvmErrorCode::SplitLegUnmatched,
                false,
            ),
            (
                decimal_mismatch,
                split_fixture(&ctx).2,
                SvmErrorCode::NoTransferInstruction,
                false,
            ),
            (amount, ctx.terms(), SvmErrorCode::AmountMismatch, false),
            (
                high_layout,
                too_high,
                SvmErrorCode::ComputeLimitInstructionTooHigh,
                false,
            ),
        ]
    };

    for (instructions, terms, code, recoverable) in cases {
        let failure = run(&ctx, &instructions, &terms).unwrap_err();
        assert!(
            failure.rejection().is(&code),
            "got {}",
            failure.rejection().code()
        );
        assert_eq!(
            failure.is_recoverable_layout(),
            recoverable,
            "{}",
            failure.rejection().code()
        );
    }
}

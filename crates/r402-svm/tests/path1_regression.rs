//! Machine-checked Path 1 regression snapshot.
//!
//! The snapshot intentionally covers transactions without address lookup
//! tables. Regenerate it only in a commit whose sole purpose is a deliberate
//! Path 1 behavior change:
//!
//! ```text
//! R402_UPDATE_PATH1_SNAPSHOT=1 cargo test -p r402-svm --features facilitator --test path1_regression
//! ```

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
    reason = "test assertions and builders"
)]

mod common;

use std::path::PathBuf;

use base64::Engine;
use common::{Ctx, good_instructions, inspect_static, limit, price, unique};
use r402_svm::inspect::{Inspection, InspectionFailure, InstructionIdentity, Terms};
use r402_svm::programs::{
    ATA_PROGRAM, COMPUTE_BUDGET_PROGRAM, LIGHTHOUSE_PROGRAM, MEMO_PROGRAM, TOKEN_PROGRAM,
    associated_token_address,
};
use r402_svm::transaction::decode;
use r402_svm::wire::Leg;
use serde::{Deserialize, Serialize};
use solana_address::Address;
use solana_message::VersionedMessage;
use solana_signature::Signature;
use solana_transaction::versioned::VersionedTransaction;
use solana_transaction::{AccountMeta, Instruction};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct SnapshotEntry {
    name: String,
    outcome: String,
    code: Option<String>,
    payer_is_buyer: Option<bool>,
    recipient_is_merchant_ata: Option<bool>,
    token_program: Option<String>,
    decimals: Option<u8>,
    transfer_index: Option<u8>,
    created_ata_count: Option<usize>,
}

struct Case {
    name: &'static str,
    instructions: Vec<Instruction>,
    terms: Terms,
    v0: bool,
    corrupt_buyer_signature: bool,
}

fn assemble_dynamic(ctx: &Ctx, instructions: &[Instruction], v0: bool) -> VersionedTransaction {
    let message = if v0 {
        VersionedMessage::V0(
            solana_message::v0::Message::try_compile(
                &ctx.fee_address(),
                instructions,
                &[],
                ctx.hash.clone(),
            )
            .unwrap(),
        )
    } else {
        VersionedMessage::Legacy(solana_message::Message::new_with_blockhash(
            instructions,
            Some(&ctx.fee_address()),
            &ctx.hash,
        ))
    };
    let required = usize::from(message.header().num_required_signatures);
    let mut signers = Vec::new();
    for key in message.static_account_keys().iter().take(required) {
        if *key == ctx.fee_address() {
            signers.push(&ctx.fee);
        } else if *key == ctx.payer_address() {
            signers.push(&ctx.payer);
        } else {
            panic!("snapshot case introduced an unknown signer");
        }
    }
    VersionedTransaction::try_new(message, &signers).unwrap()
}

fn snapshot_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("path1_snapshot.json")
}

fn capture(ctx: &Ctx, case: &Case) -> SnapshotEntry {
    let mut tx = assemble_dynamic(ctx, &case.instructions, case.v0);
    if case.corrupt_buyer_signature {
        tx.signatures[1] = Signature::default();
    }
    let wire = base64::engine::general_purpose::STANDARD.encode(wincode::serialize(&tx).unwrap());
    let decoded = decode(&wire).unwrap();
    let result = inspect_static(&decoded, &case.terms);
    entry(ctx, case.name, result)
}

fn entry(ctx: &Ctx, name: &str, result: Result<Inspection, InspectionFailure>) -> SnapshotEntry {
    match result {
        Ok(inspection) => SnapshotEntry {
            name: name.to_owned(),
            outcome: "ok".to_owned(),
            code: None,
            payer_is_buyer: Some(inspection.payer == ctx.payer_address()),
            recipient_is_merchant_ata: Some(inspection.recipient_ata == ctx.merchant_ata()),
            token_program: Some(inspection.token_program.to_string()),
            decimals: Some(inspection.decimals),
            transfer_index: Some(inspection.transfer_index),
            created_ata_count: Some(inspection.created_atas.len()),
        },
        Err(failure) => SnapshotEntry {
            name: name.to_owned(),
            outcome: "reject".to_owned(),
            code: Some(failure.rejection().code().to_owned()),
            payer_is_buyer: None,
            recipient_is_merchant_ata: None,
            token_program: None,
            decimals: None,
            transfer_index: None,
            created_ata_count: None,
        },
    }
}

fn case(_ctx: &Ctx, name: &'static str, instructions: Vec<Instruction>, terms: &Terms) -> Case {
    Case {
        name,
        instructions,
        terms: terms.clone(),
        v0: true,
        corrupt_buyer_signature: false,
    }
}

fn unknown_instruction() -> Instruction {
    Instruction {
        program_id: unique(99),
        accounts: vec![],
        data: vec![9],
    }
}

fn lighthouse(data: &[u8]) -> Instruction {
    Instruction {
        program_id: LIGHTHOUSE_PROGRAM,
        accounts: vec![],
        data: data.to_vec(),
    }
}

const fn system_program_address() -> Address {
    Address::from_str_const("11111111111111111111111111111111")
}

fn create_ix(ctx: &Ctx, owner: Address) -> Instruction {
    let ata = associated_token_address(&owner, &ctx.mint, &TOKEN_PROGRAM).unwrap();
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

fn split_fixture(ctx: &Ctx) -> (Vec<Instruction>, Terms) {
    let split_owner = unique(77);
    let split_ata = associated_token_address(&split_owner, &ctx.mint, &TOKEN_PROGRAM).unwrap();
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
        Leg {
            owner: ctx.merchant,
            amount: 750,
            primary: true,
            ata_creation_required: false,
        },
        Leg {
            owner: split_owner,
            amount: 250,
            primary: false,
            ata_creation_required: false,
        },
    ];
    terms.max_splits = 1;
    (
        vec![limit(100), price(1), primary, split, ctx.memo()],
        terms,
    )
}

#[allow(
    clippy::too_many_lines,
    reason = "the regression corpus is intentionally one flat table"
)]
fn cases(ctx: &Ctx) -> Vec<Case> {
    let mut out = Vec::new();
    let terms = ctx.terms();
    let good = good_instructions(ctx);

    out.push(case(ctx, "valid_v0", good.clone(), &terms));
    let mut legacy = case(ctx, "valid_legacy", good.clone(), &terms);
    legacy.v0 = false;
    out.push(legacy);

    let mut no_memo_terms = terms.clone();
    no_memo_terms.memo = None;
    out.push(case(
        ctx,
        "valid_without_required_memo",
        vec![limit(100), price(1), ctx.transfer(ctx.amount, ctx.decimals)],
        &no_memo_terms,
    ));

    out.push(case(
        ctx,
        "missing_transfer",
        vec![limit(100), price(1)],
        &terms,
    ));

    let mut unknown_after_transfer = good.clone();
    unknown_after_transfer.insert(3, unknown_instruction());
    out.push(case(
        ctx,
        "unknown_program_after_transfer",
        unknown_after_transfer,
        &terms,
    ));

    let mut unknown_first = good.clone();
    unknown_first.insert(0, unknown_instruction());
    out.push(case(ctx, "unknown_program_first", unknown_first, &terms));

    out.push(case(
        ctx,
        "memo_before_transfer",
        vec![
            limit(100),
            price(1),
            ctx.memo(),
            ctx.transfer(ctx.amount, ctx.decimals),
        ],
        &terms,
    ));

    out.push(case(
        ctx,
        "duplicate_compute_limit",
        vec![
            limit(100),
            limit(100),
            price(1),
            ctx.transfer(ctx.amount, ctx.decimals),
            ctx.memo(),
        ],
        &terms,
    ));

    let mut malformed_limit = good.clone();
    malformed_limit[0] = Instruction {
        program_id: COMPUTE_BUDGET_PROGRAM,
        accounts: vec![],
        data: vec![2, 1],
    };
    out.push(case(
        ctx,
        "malformed_compute_limit",
        malformed_limit,
        &terms,
    ));

    let mut malformed_price = good.clone();
    malformed_price[1] = Instruction {
        program_id: COMPUTE_BUDGET_PROGRAM,
        accounts: vec![],
        data: vec![3, 1],
    };
    out.push(case(
        ctx,
        "malformed_compute_price",
        malformed_price,
        &terms,
    ));

    let mut high_limit = good.clone();
    high_limit[0] = limit(400_001);
    out.push(case(ctx, "compute_limit_too_high", high_limit, &terms));

    let mut high_price = good.clone();
    high_price[1] = price(20_000);
    out.push(case(ctx, "compute_price_too_high", high_price, &terms));

    let mut wrong_amount = good.clone();
    wrong_amount[2] = ctx.transfer(ctx.amount - 1, ctx.decimals);
    out.push(case(ctx, "amount_underpayment", wrong_amount, &terms));

    let mut overpayment = good.clone();
    overpayment[2] = ctx.transfer(ctx.amount + 1, ctx.decimals);
    out.push(case(ctx, "primary_overpayment", overpayment, &terms));

    let mut wrong_mint = good.clone();
    wrong_mint[2] = ctx.transfer_to(
        ctx.merchant_ata(),
        ctx.amount,
        ctx.decimals,
        ctx.payer_address(),
        unique(32),
        TOKEN_PROGRAM,
    );
    out.push(case(ctx, "mint_mismatch", wrong_mint, &terms));

    let mut wrong_recipient = good.clone();
    wrong_recipient[2] = ctx.transfer_to(
        unique(31),
        ctx.amount,
        ctx.decimals,
        ctx.payer_address(),
        ctx.mint,
        TOKEN_PROGRAM,
    );
    out.push(case(ctx, "recipient_mismatch", wrong_recipient, &terms));

    let mut wrong_memo = good.clone();
    wrong_memo[3].data = b"wrong-memo".to_vec();
    out.push(case(ctx, "memo_mismatch", wrong_memo, &terms));

    let mut missing_memo = good.clone();
    missing_memo.pop();
    out.push(case(ctx, "memo_missing", missing_memo, &terms));

    let mut extra_memo = good.clone();
    extra_memo.push(ctx.memo());
    out.push(case(ctx, "memo_repeated", extra_memo, &terms));

    let mut self_spend = good.clone();
    self_spend[2] = ctx.transfer_to(
        ctx.merchant_ata(),
        ctx.amount,
        ctx.decimals,
        ctx.fee_address(),
        ctx.mint,
        TOKEN_PROGRAM,
    );
    out.push(case(
        ctx,
        "fee_payer_transferring_funds",
        self_spend,
        &terms,
    ));

    let mut extra_transfer = good.clone();
    extra_transfer.insert(3, ctx.transfer(ctx.amount, ctx.decimals));
    out.push(case(
        ctx,
        "extra_transfer_single_payee",
        extra_transfer,
        &terms,
    ));

    let mut invalid_guard = good.clone();
    invalid_guard.insert(0, lighthouse(&[1]));
    out.push(case(
        ctx,
        "invalid_lighthouse_variant",
        invalid_guard,
        &terms,
    ));

    let mut valid_guard = good.clone();
    valid_guard.insert(0, lighthouse(&[2]));
    out.push(case(ctx, "valid_lighthouse_guard", valid_guard, &terms));

    let mut bad_signature = case(ctx, "buyer_signature_missing", good.clone(), &terms);
    bad_signature.corrupt_buyer_signature = true;
    out.push(bad_signature);

    let hook = Instruction {
        program_id: unique(66),
        accounts: vec![],
        data: b"hook-extra".to_vec(),
    };
    let mut tuple_terms = terms.clone();
    tuple_terms.preflight = vec![vec![InstructionIdentity {
        program: unique(66),
        discriminator: b"hook".to_vec(),
    }]];
    let mut tuple_ixs = vec![hook];
    tuple_ixs.extend(good.clone());
    out.push(case(ctx, "preflight_tuple_match", tuple_ixs, &tuple_terms));

    let mut post_terms = terms.clone();
    post_terms.postflight = vec![vec![InstructionIdentity {
        program: MEMO_PROGRAM,
        discriminator: b"postflight".to_vec(),
    }]];
    let mut post_ixs = good;
    post_ixs.push(Instruction {
        program_id: MEMO_PROGRAM,
        accounts: vec![],
        data: b"postflight-data".to_vec(),
    });
    out.push(case(ctx, "postflight_tuple_match", post_ixs, &post_terms));

    let mut ata_terms = terms;
    ata_terms.ata_creation_sponsored = true;
    ata_terms.legs[0].ata_creation_required = true;
    out.push(case(
        ctx,
        "sponsored_create_idempotent",
        vec![
            limit(100),
            price(1),
            create_ix(ctx, ctx.merchant),
            ctx.transfer(ctx.amount, ctx.decimals),
            ctx.memo(),
        ],
        &ata_terms,
    ));

    let (split_ixs, split_terms) = split_fixture(ctx);
    out.push(case(ctx, "valid_split", split_ixs.clone(), &split_terms));

    let mut split_missing = split_ixs.clone();
    split_missing.remove(3);
    out.push(case(ctx, "split_missing_leg", split_missing, &split_terms));

    let mut split_extra = split_ixs.clone();
    split_extra.insert(4, split_ixs[3].clone());
    out.push(case(ctx, "split_extra_transfer", split_extra, &split_terms));

    let split_owner = split_terms.legs[1].owner;
    let split_ata = associated_token_address(&split_owner, &ctx.mint, &TOKEN_PROGRAM).unwrap();
    let mut split_overpaid = split_ixs;
    split_overpaid[3] = ctx.transfer_to(
        split_ata,
        251,
        ctx.decimals,
        ctx.payer_address(),
        ctx.mint,
        TOKEN_PROGRAM,
    );
    out.push(case(ctx, "split_overpayment", split_overpaid, &split_terms));

    out
}

fn actual_entries() -> Vec<SnapshotEntry> {
    let ctx = Ctx::new();
    cases(&ctx).iter().map(|case| capture(&ctx, case)).collect()
}

#[test]
fn path1_regression_snapshot() {
    let path = snapshot_path();
    let actual = actual_entries();
    let actual_text = format!(
        "{}\n",
        serde_json::to_string_pretty(&actual).expect("snapshot serialization")
    );
    if std::env::var_os("R402_UPDATE_PATH1_SNAPSHOT").is_some() {
        std::fs::write(&path, &actual_text).expect("write regression snapshot");
    }
    let expected_text = std::fs::read_to_string(&path).expect("read regression snapshot");
    assert_eq!(
        actual_text, expected_text,
        "Path 1 regression snapshot changed; inspect the diff before accepting it"
    );
}

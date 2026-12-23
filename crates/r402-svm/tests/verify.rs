//! Facilitator read-only verification behaviour.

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

use common::{Ctx, FakeProvider, FakeSubmitter, assemble, encoded, good_instructions, unique};
use r402_core::amount::Amount;
use r402_core::error::{ErrorCode, Rejection};
use r402_core::network::Network;
use r402_core::scheme::Scheme;
use r402_core::version::X402Version;
use r402_core::wire::{PaymentPayload, PaymentRequest, PaymentRequirements};
use r402_svm::error::SvmErrorCode;
use r402_svm::networks::SOLANA_DEVNET;
use r402_svm::programs::{LOOKUP_TABLE_PROGRAM, TOKEN_2022_PROGRAM};
use r402_svm::provider::{Account, ChainError, LatestBlockhash, Simulation};
use r402_svm::verify::{Policy, Verifier};
use r402_svm::wire::{ExactSvmExtra, ExactSvmPayload};
use solana_hash::Hash;

struct Fixture {
    ctx: Ctx,
    provider: Arc<FakeProvider>,
    submitter: FakeSubmitter,
    request: PaymentRequest,
}

fn network() -> Network {
    SOLANA_DEVNET.parse().unwrap()
}

fn requirements(ctx: &Ctx) -> PaymentRequirements {
    let extra = ExactSvmExtra {
        fee_payer: ctx.fee_address().to_string(),
        memo: Some(String::from_utf8(ctx.memo.to_vec()).unwrap()),
        recent_blockhash: None,
        last_valid_block_height: None,
        splits: Vec::new(),
        ata_creation_required: false,
        transaction_versions: None,
    };
    PaymentRequirements {
        scheme: "exact".parse().unwrap(),
        network: network(),
        amount: Amount::from(ctx.amount),
        asset: ctx.mint.to_string(),
        pay_to: ctx.merchant.to_string(),
        max_timeout_seconds: 60,
        extra: Some(extra.to_object()),
    }
}

fn make_fixture() -> Fixture {
    let ctx = Ctx::new();
    let fee = ctx.fee.insecure_clone();
    let tx = assemble(&ctx, &good_instructions(&ctx), true);
    let wire = base64::Engine::encode(
        &base64::engine::general_purpose::STANDARD,
        wincode::serialize(&tx).unwrap(),
    );
    let provider = FakeProvider::new(LatestBlockhash {
        blockhash: Hash::new_from_array([9; 32]),
        last_valid_block_height: 100,
    });
    provider.add_happy_accounts(&ctx);
    let provider = Arc::new(provider);
    let accepted = requirements(&ctx);
    let request = PaymentRequest {
        x402_version: X402Version,
        payment_payload: PaymentPayload {
            x402_version: X402Version,
            resource: None,
            accepted: accepted.clone(),
            payload: ExactSvmPayload { transaction: wire }.to_object(),
            extensions: None,
        },
        payment_requirements: accepted,
    };
    Fixture {
        submitter: FakeSubmitter::new(fee),
        ctx,
        provider,
        request,
    }
}

fn verifier(fixture: &Fixture) -> Verifier {
    let provider: Arc<dyn r402_svm::provider::Provider> =
        Arc::<FakeProvider>::clone(&fixture.provider);
    Verifier::new(
        network(),
        provider,
        vec![fixture.ctx.fee_address()],
        Policy::default(),
    )
}

async fn rejection_of(fixture: &Fixture) -> Rejection {
    verifier(fixture)
        .check(&fixture.request)
        .await
        .unwrap()
        .unwrap_err()
}

/// req: SCHEME-EXACT-SVM-013
/// req: SCHEME-EXACT-SVM-097
#[tokio::test]
async fn verify_happy_path_and_no_destination_account_lookup() {
    let fixture = make_fixture();
    let checked = verifier(&fixture)
        .check(&fixture.request)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(checked.payer, fixture.ctx.payer_address());
    let merchant_ata = fixture.ctx.merchant_ata().to_string();
    assert!(
        !fixture
            .provider
            .calls()
            .iter()
            .any(|call| call == &format!("account:{merchant_ata}")),
        "successful simulation must not inspect destinations: {:?}",
        fixture.provider.calls()
    );
    assert!(
        fixture
            .provider
            .calls()
            .iter()
            .any(|call| call == "simulate:false:false")
    );
}

/// req: SCHEME-EXACT-SVM-022
#[tokio::test]
async fn missing_fee_payer_is_rejected() {
    let mut fixture = make_fixture();
    fixture
        .request
        .payment_requirements
        .extra
        .as_mut()
        .unwrap()
        .remove("feePayer");
    fixture.request.payment_payload.accepted = fixture.request.payment_requirements.clone();
    let rejection = verifier(&fixture)
        .check(&fixture.request)
        .await
        .unwrap()
        .unwrap_err();
    assert!(rejection.is(&SvmErrorCode::MissingFeePayer));
}

#[tokio::test]
async fn fee_payer_not_managed_by_facilitator_is_rejected() {
    let mut fixture = make_fixture();
    fixture
        .request
        .payment_requirements
        .extra
        .as_mut()
        .unwrap()
        .insert(
            "feePayer".to_owned(),
            serde_json::json!(unique(90).to_string()),
        );
    fixture.request.payment_payload.accepted = fixture.request.payment_requirements.clone();
    assert!(
        rejection_of(&fixture)
            .await
            .is(&SvmErrorCode::FeePayerNotManagedByFacilitator)
    );
}

#[tokio::test]
async fn mint_mismatch_when_mint_account_is_missing() {
    let fixture = make_fixture();
    fixture.provider.remove_account(&fixture.ctx.mint);
    assert!(rejection_of(&fixture).await.is(&SvmErrorCode::MintMismatch));
}

#[tokio::test]
async fn mint_mismatch_when_mint_is_owned_by_the_wrong_token_program() {
    let fixture = make_fixture();
    fixture
        .provider
        .update_account(&fixture.ctx.mint, |account| {
            account.owner = TOKEN_2022_PROGRAM;
        });
    assert!(rejection_of(&fixture).await.is(&SvmErrorCode::MintMismatch));
}

#[tokio::test]
async fn mint_mismatch_when_decimals_differ() {
    let fixture = make_fixture();
    fixture
        .provider
        .update_account(&fixture.ctx.mint, |account| {
            account.data[44] = fixture.ctx.decimals + 1;
        });
    assert!(rejection_of(&fixture).await.is(&SvmErrorCode::MintMismatch));
}

async fn simulation_failure(error: ChainError) -> Rejection {
    let fixture = make_fixture();
    fixture.provider.set_unsigned_simulation(Simulation {
        units_consumed: 1,
        error: Some(error),
        inner_instructions: None,
    });
    rejection_of(&fixture).await
}

/// req: SCHEME-EXACT-SVM-097
/// req: SCHEME-EXACT-SVM-212
#[tokio::test]
async fn generic_simulation_failure_is_transaction_simulation_failed() {
    let rejection = simulation_failure(ChainError::Other).await;
    assert!(rejection.is(&SvmErrorCode::TransactionSimulationFailed));
}

#[tokio::test]
async fn transfer_custom_error_one_is_core_insufficient_funds() {
    let rejection = simulation_failure(ChainError::InstructionError {
        index: 2,
        custom: Some(1),
    })
    .await;
    assert!(rejection.is(&ErrorCode::InsufficientFunds));
}

#[tokio::test]
async fn recipient_ata_missing_is_diagnosed_after_simulation_failure() {
    let fixture = make_fixture();
    fixture.provider.set_unsigned_simulation(Simulation {
        units_consumed: 1,
        error: Some(ChainError::Other),
        inner_instructions: None,
    });
    fixture.provider.remove_account(&fixture.ctx.merchant_ata());
    assert!(
        rejection_of(&fixture)
            .await
            .is(&SvmErrorCode::RecipientAtaMissing)
    );
}

#[tokio::test]
async fn recipient_ata_wrong_program_owner_is_diagnosed_after_simulation_failure() {
    let fixture = make_fixture();
    fixture.provider.set_unsigned_simulation(Simulation {
        units_consumed: 1,
        error: Some(ChainError::Other),
        inner_instructions: None,
    });
    fixture
        .provider
        .update_account(&fixture.ctx.merchant_ata(), |account| {
            account.owner = TOKEN_2022_PROGRAM;
        });
    assert!(
        rejection_of(&fixture)
            .await
            .is(&SvmErrorCode::RecipientAtaWrongProgramOwner)
    );
}

#[tokio::test]
async fn wrong_network_is_core_invalid_network() {
    let fixture = make_fixture();
    let provider: Arc<dyn r402_svm::provider::Provider> =
        Arc::<FakeProvider>::clone(&fixture.provider);
    let verifier = Verifier::new(
        "solana:4uhcVJyU9pJkvQyS88uRDiswHXSCkY3z".parse().unwrap(),
        provider,
        vec![fixture.ctx.fee_address()],
        Policy::default(),
    );
    let rejection = verifier.check(&fixture.request).await.unwrap().unwrap_err();
    assert!(rejection.is(&ErrorCode::InvalidNetwork));
}

#[tokio::test]
async fn accepted_scheme_mismatch_is_unsupported_scheme() {
    let mut fixture = make_fixture();
    fixture.request.payment_payload.accepted.scheme = "upto".parse::<Scheme>().unwrap();
    assert!(
        rejection_of(&fixture)
            .await
            .is(&ErrorCode::UnsupportedScheme)
    );
}

#[tokio::test]
async fn accepted_pay_to_mismatch_is_invalid_payment_requirements() {
    let mut fixture = make_fixture();
    fixture.request.payment_payload.accepted.pay_to = unique(91).to_string();
    assert!(
        rejection_of(&fixture)
            .await
            .is(&ErrorCode::InvalidPaymentRequirements)
    );
}

#[tokio::test]
async fn invalid_asset_string_is_invalid_payment_requirements() {
    let mut fixture = make_fixture();
    fixture.request.payment_requirements.asset = "not-an-address".to_owned();
    fixture.request.payment_payload.accepted = fixture.request.payment_requirements.clone();
    assert!(
        rejection_of(&fixture)
            .await
            .is(&ErrorCode::InvalidPaymentRequirements)
    );
}

#[tokio::test]
async fn invalid_pay_to_string_is_invalid_payment_requirements() {
    let mut fixture = make_fixture();
    fixture.request.payment_requirements.pay_to = "not-an-address".to_owned();
    fixture.request.payment_payload.accepted = fixture.request.payment_requirements.clone();
    assert!(
        rejection_of(&fixture)
            .await
            .is(&ErrorCode::InvalidPaymentRequirements)
    );
}

/// req: SCHEME-EXACT-SVM-024
/// req: SCHEME-EXACT-SVM-222
#[tokio::test]
async fn svm_2_memo_comes_from_requirements_not_accepted() {
    let fixture = make_fixture();
    let instructions = vec![
        common::limit(100_000),
        common::price(1),
        fixture
            .ctx
            .transfer(fixture.ctx.amount, fixture.ctx.decimals),
    ];
    let transaction = encoded(&fixture.ctx, &instructions, true);
    let mut request = fixture.request.clone();
    request.payment_payload.payload = ExactSvmPayload { transaction }.to_object();
    request
        .payment_payload
        .accepted
        .extra
        .as_mut()
        .unwrap()
        .remove("memo");
    let rejection = verifier(&fixture)
        .check(&request)
        .await
        .unwrap()
        .unwrap_err();
    assert!(rejection.is(&SvmErrorCode::MemoCount));
}

/// req: SCHEME-EXACT-SVM-070
/// req: SCHEME-EXACT-SVM-071
#[tokio::test]
async fn verify_never_touches_the_fee_payer_key() {
    let fixture = make_fixture();
    assert!(
        verifier(&fixture)
            .check(&fixture.request)
            .await
            .unwrap()
            .is_ok()
    );
    assert_eq!(fixture.submitter.sign_calls(), 0);
    assert_eq!(fixture.submitter.send_calls(), 0);

    let mutations: Vec<Box<dyn Fn(&mut PaymentRequest)>> = vec![
        Box::new(|request| {
            request
                .payment_requirements
                .extra
                .as_mut()
                .unwrap()
                .remove("feePayer");
            request.payment_payload.accepted = request.payment_requirements.clone();
        }),
        Box::new(|request| {
            request.payment_requirements.extra.as_mut().unwrap().insert(
                "feePayer".to_owned(),
                serde_json::json!(unique(90).to_string()),
            );
            request.payment_payload.accepted = request.payment_requirements.clone();
        }),
        Box::new(|request| {
            request.payment_requirements.asset = "bad".to_owned();
            request.payment_payload.accepted = request.payment_requirements.clone();
        }),
        Box::new(|request| {
            request.payment_requirements.pay_to = "bad".to_owned();
            request.payment_payload.accepted = request.payment_requirements.clone();
        }),
        Box::new(|request| {
            request.payment_payload.accepted.scheme = "upto".parse().unwrap();
        }),
        Box::new(|request| {
            request.payment_payload.accepted.pay_to = unique(91).to_string();
        }),
        Box::new(|request| {
            request.payment_payload.payload = ExactSvmPayload {
                transaction: "not base64".to_owned(),
            }
            .to_object();
        }),
        Box::new(|request| {
            request.payment_requirements.amount = Amount::from(2_000_000_u64);
            request.payment_payload.accepted = request.payment_requirements.clone();
        }),
        Box::new(|request| {
            request.payment_requirements.max_timeout_seconds = 1;
            request.payment_payload.accepted.pay_to = unique(93).to_string();
        }),
    ];
    for mutate in mutations {
        let fixture = make_fixture();
        let mut request = fixture.request.clone();
        mutate(&mut request);
        assert!(verifier(&fixture).check(&request).await.unwrap().is_err());
        assert_eq!(fixture.submitter.sign_calls(), 0);
        assert_eq!(fixture.submitter.send_calls(), 0);
    }

    let fixture = make_fixture();
    let wrong_network: Network = "solana:4uhcVJyU9pJkvQyS88uRDiswHXSCkY3z".parse().unwrap();
    let provider: Arc<dyn r402_svm::provider::Provider> =
        Arc::<FakeProvider>::clone(&fixture.provider);
    let verifier = Verifier::new(
        wrong_network,
        provider,
        vec![fixture.ctx.fee_address()],
        Policy::default(),
    );
    assert!(verifier.check(&fixture.request).await.unwrap().is_err());
    assert_eq!(fixture.submitter.sign_calls(), 0);
    assert_eq!(fixture.submitter.send_calls(), 0);
}

fn lookup_transaction(ctx: &Ctx, table: solana_address::Address) -> String {
    let lookup_address = unique(45);
    let mut instructions = good_instructions(ctx);
    if let Some(memo) = instructions.get_mut(3) {
        memo.accounts
            .push(solana_transaction::AccountMeta::new_readonly(
                lookup_address,
                false,
            ));
    }
    let table_account = solana_message::AddressLookupTableAccount {
        key: table,
        addresses: vec![lookup_address],
    };
    let message = solana_message::VersionedMessage::V0(
        solana_message::v0::Message::try_compile(
            &ctx.fee_address(),
            &instructions,
            &[table_account],
            ctx.hash.clone(),
        )
        .unwrap(),
    );
    let transaction = solana_transaction::versioned::VersionedTransaction::try_new(
        message,
        &[&ctx.fee, &ctx.payer],
    )
    .unwrap();
    base64::Engine::encode(
        &base64::engine::general_purpose::STANDARD,
        wincode::serialize(&transaction).unwrap(),
    )
}

fn lookup_account_data(addresses: &[solana_address::Address]) -> Vec<u8> {
    let mut data = vec![0_u8; 56];
    for address in addresses {
        data.extend_from_slice(address.as_ref());
    }
    data
}

fn request_with_transaction(fixture: &Fixture, transaction: String) -> PaymentRequest {
    let mut request = fixture.request.clone();
    request.payment_payload.payload = ExactSvmPayload { transaction }.to_object();
    request
}

/// req: SCHEME-EXACT-SVM-082
#[tokio::test]
async fn valid_alt_transaction_verifies_after_resolution() {
    let fixture = make_fixture();
    let table = unique(44);
    let lookup_address = unique(45);
    fixture.provider.set_account(
        table,
        Account {
            owner: LOOKUP_TABLE_PROGRAM,
            lamports: 1,
            data: lookup_account_data(&[lookup_address]),
        },
    );
    let request = request_with_transaction(&fixture, lookup_transaction(&fixture.ctx, table));
    let checked = verifier(&fixture).check(&request).await.unwrap().unwrap();
    assert_eq!(checked.payer, fixture.ctx.payer_address());
    assert!(
        fixture
            .provider
            .calls()
            .contains(&format!("account:{table}"))
    );
}

/// req: SCHEME-EXACT-SVM-083
#[tokio::test]
async fn missing_malformed_wrong_owner_and_out_of_range_alts_fail_closed() {
    use std::time::Duration;

    use r402_core::ledger::MemoryLedger;
    use r402_core::mechanism::{FacilitatorMechanism, VerifyContext};
    use r402_core::settle::{Backoff, settle};
    use r402_core::time::UnixTime;
    use r402_core::wire::VerifyResponse;
    use r402_svm::facilitator::{ExactSvmFacilitator, FacilitatorConfig};
    use r402_testkit::time::ManualClock;

    const CODE: &str = "smart_wallet_alt_resolution_not_available";
    for account in [
        None,
        Some(Account {
            owner: unique(90),
            lamports: 1,
            data: lookup_account_data(&[unique(45)]),
        }),
        Some(Account {
            owner: LOOKUP_TABLE_PROGRAM,
            lamports: 1,
            data: vec![0_u8; 57],
        }),
        Some(Account {
            owner: LOOKUP_TABLE_PROGRAM,
            lamports: 1,
            data: lookup_account_data(&[]),
        }),
    ] {
        let fixture = make_fixture();
        let table = unique(44);
        if let Some(account) = account {
            fixture.provider.set_account(table, account);
        }
        let request = request_with_transaction(&fixture, lookup_transaction(&fixture.ctx, table));
        let now = UnixTime::from_secs(1_000);
        let clock = Arc::new(ManualClock::new(now));
        let submitter = Arc::new(fixture.submitter);
        let mechanism = ExactSvmFacilitator::new(
            network(),
            fixture.provider,
            Arc::<FakeSubmitter>::clone(&submitter),
            Arc::<ManualClock>::clone(&clock),
            FacilitatorConfig::default(),
        )
        .unwrap();
        let rejection = mechanism
            .verify(&request, &VerifyContext { now })
            .await
            .unwrap()
            .unwrap_err();
        let verified = serde_json::to_value(VerifyResponse::invalid(&rejection)).unwrap();
        assert_eq!(verified["invalidReason"], CODE);

        let ledger = MemoryLedger::new(1, Arc::<ManualClock>::clone(&clock));
        let response = settle(
            &request,
            None,
            mechanism.settlement(),
            &ledger,
            clock.as_ref(),
            clock.as_ref(),
            UnixTime::from_secs(1_060),
            Backoff {
                initial: Duration::from_secs(1),
                max: Duration::from_secs(2),
            },
        )
        .await
        .unwrap();
        assert!(!response.success);
        assert_eq!(response.transaction, "");
        assert_eq!(serde_json::to_value(response).unwrap()["errorReason"], CODE);
        assert_eq!(submitter.sign_calls(), 0);
        assert_eq!(submitter.send_calls(), 0);
    }
}

/// req: SCHEME-EXACT-SVM-084
#[tokio::test]
async fn alt_lookup_transport_failure_is_a_fault_not_open_verification() {
    let fixture = make_fixture();
    let table = unique(44);
    fixture.provider.fail_account(table);
    let request = request_with_transaction(&fixture, lookup_transaction(&fixture.ctx, table));
    assert!(verifier(&fixture).check(&request).await.is_err());
}

#[tokio::test]
async fn invalid_buyer_signature_precedes_an_unavailable_lookup_table() {
    use base64::Engine as _;
    let fixture = make_fixture();
    let table = unique(44);
    fixture.provider.fail_account(table);
    let mut tx = r402_svm::transaction::decode(&lookup_transaction(&fixture.ctx, table))
        .unwrap()
        .transaction()
        .clone();
    *tx.signatures.last_mut().unwrap() = solana_signature::Signature::default();
    let request = request_with_transaction(
        &fixture,
        base64::engine::general_purpose::STANDARD.encode(wincode::serialize(&tx).unwrap()),
    );
    let error = verifier(&fixture)
        .check(&request)
        .await
        .unwrap()
        .unwrap_err();
    assert!(error.is(&SvmErrorCode::SignatureInvalid));
    assert_eq!(fixture.provider.calls(), Vec::<String>::new());
}

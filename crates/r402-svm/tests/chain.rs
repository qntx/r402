//! Chain tests against a local `solana-test-validator`.

#![cfg(all(
    feature = "rpc",
    feature = "keypair",
    feature = "client",
    feature = "server",
    feature = "facilitator"
))]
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
    clippy::print_stdout,
    reason = "test assertions and scenario output"
)]

#[path = "common/chain.rs"]
mod chain;

use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use chain::{
    RPC_URL, SKIP_MESSAGE, SystemClock, TestRpc, TestToken, Validator, setup_token,
    setup_token_without_merchant,
};
use r402_core::error::ErrorCode;
use r402_core::ledger::MemoryLedger;
use r402_core::mechanism::{
    ClientMechanism, FacilitatorMechanism, PayloadContext, ServerMechanism, Verified, VerifyContext,
};
use r402_core::settle::{self, Backoff};
use r402_core::settlement::SettlementLedger;
use r402_core::time::Clock;
use r402_core::version::X402Version;
use r402_core::wire::{
    PaymentPayload, PaymentRequest, PaymentRequirements, SettleResponse, SupportedKind,
};
use r402_svm::client::{ClientConfig, ExactSvmClient};
use r402_svm::error::SvmErrorCode;
use r402_svm::facilitator::{ExactSvmFacilitator, FacilitatorConfig};
use r402_svm::networks::SOLANA_DEVNET;
use r402_svm::programs::{MEMO_PROGRAM, TOKEN_2022_PROGRAM, TOKEN_PROGRAM};
use r402_svm::provider::{Provider, Submitter};
use r402_svm::rpc::{RpcClient, RpcConfig, RpcSubmitter};
use r402_svm::server::ExactSvmServer;
use r402_svm::signer::{LocalSigner, Signer};
use serde_json::{Map, Value, json};
use solana_address::Address;
use solana_keypair::{Keypair, Signer as _};
use solana_message::VersionedMessage;
use solana_signature::Signature;
use solana_transaction::versioned::VersionedTransaction;

fn local_signer(keypair: &Keypair) -> Arc<dyn Signer> {
    let mut bytes = keypair.insecure_clone().to_bytes();
    Arc::new(LocalSigner::from_keypair_bytes(&mut bytes).unwrap())
}

struct ChainActors {
    buyer: Keypair,
    merchant: Keypair,
    fee: Keypair,
    fee_address: Address,
    client: ExactSvmClient,
    mechanism: Arc<dyn FacilitatorMechanism>,
    clock: Arc<SystemClock>,
    rpc: Arc<RpcClient>,
}

fn mechanism_for(
    rpc: &Arc<RpcClient>,
    fee: &Keypair,
    clock: &Arc<SystemClock>,
    config: FacilitatorConfig,
) -> Arc<dyn FacilitatorMechanism> {
    let provider: Arc<dyn Provider> = Arc::<RpcClient>::clone(rpc);
    let submitter: Arc<dyn Submitter> = Arc::new(RpcSubmitter::new(
        Arc::<RpcClient>::clone(rpc),
        vec![local_signer(fee)],
    ));
    let clock_trait: Arc<dyn Clock> = Arc::<SystemClock>::clone(clock);
    Arc::new(
        ExactSvmFacilitator::new(
            SOLANA_DEVNET.parse().unwrap(),
            provider,
            submitter,
            clock_trait,
            config,
        )
        .unwrap(),
    )
}

async fn actors() -> ChainActors {
    actors_with_config(FacilitatorConfig::default()).await
}

async fn actors_with_config(config: FacilitatorConfig) -> ChainActors {
    let buyer = Keypair::new();
    let merchant = Keypair::new();
    let fee = Keypair::new();
    let fee_address = fee.pubkey();
    let test_rpc = TestRpc::new(RPC_URL);
    test_rpc.airdrop(&buyer.pubkey(), 2_000_000_000).await;
    test_rpc.airdrop(&fee.pubkey(), 2_000_000_000).await;

    let rpc = Arc::new(RpcClient::new(RPC_URL, RpcConfig::default()).unwrap());
    let clock = Arc::new(SystemClock);
    let mechanism = mechanism_for(&rpc, &fee, &clock, config);
    let provider: Arc<dyn Provider> = Arc::<RpcClient>::clone(&rpc);
    let client =
        ExactSvmClient::new(local_signer(&buyer), provider, ClientConfig::default()).unwrap();
    ChainActors {
        buyer,
        merchant,
        fee,
        fee_address,
        client,
        mechanism,
        clock,
        rpc,
    }
}

fn fresh_mechanism(actors: &ChainActors) -> Arc<dyn FacilitatorMechanism> {
    mechanism_for(
        &actors.rpc,
        &actors.fee,
        &actors.clock,
        FacilitatorConfig::default(),
    )
}

fn requirements(
    actors: &ChainActors,
    token: &TestToken,
    amount: u64,
    extra: Option<Map<String, Value>>,
) -> PaymentRequirements {
    let network = SOLANA_DEVNET.parse().unwrap();
    let draft = PaymentRequirements {
        scheme: "exact".parse().unwrap(),
        network,
        amount: amount.into(),
        asset: token.mint.to_string(),
        pay_to: actors.merchant.pubkey().to_string(),
        max_timeout_seconds: 60,
        extra,
    };
    let server = ExactSvmServer::new().unwrap();
    let kind = SupportedKind {
        x402_version: X402Version,
        scheme: draft.scheme.clone(),
        network: draft.network.clone(),
        extra: actors.mechanism.kind_extra(&draft.network),
    };
    server.finish_requirements(draft, &kind).unwrap()
}

async fn request(actors: &ChainActors, finished: PaymentRequirements) -> PaymentRequest {
    let now = actors.clock.now();
    let payload = actors
        .client
        .create_payload(
            &finished,
            &PayloadContext {
                now,
                extensions: None,
            },
        )
        .await
        .unwrap();
    PaymentRequest {
        x402_version: X402Version,
        payment_payload: PaymentPayload {
            x402_version: X402Version,
            resource: None,
            accepted: finished.clone(),
            payload: payload.payload,
            extensions: None,
        },
        payment_requirements: finished,
    }
}

async fn verify_payment(
    mechanism: &Arc<dyn FacilitatorMechanism>,
    clock: &Arc<SystemClock>,
    request: &PaymentRequest,
) -> Result<Verified, r402_core::error::Rejection> {
    mechanism
        .verify(request, &VerifyContext { now: clock.now() })
        .await
        .unwrap()
}

async fn settle_on_ledger(
    mechanism: &Arc<dyn FacilitatorMechanism>,
    clock: &Arc<SystemClock>,
    request: &PaymentRequest,
    ledger: &Arc<MemoryLedger>,
) -> SettleResponse {
    let ledger_trait: Arc<dyn SettlementLedger> = Arc::<MemoryLedger>::clone(ledger);
    settle::settle(
        request,
        mechanism.settlement(),
        ledger_trait.as_ref(),
        clock.as_ref(),
        &chain::TokioSleeper,
        clock.now().saturating_add(Duration::from_secs(30)),
        Backoff {
            initial: Duration::from_millis(250),
            max: Duration::from_secs(1),
        },
    )
    .await
    .unwrap()
}

async fn settle_payment(actors: &ChainActors, request: &PaymentRequest) -> (String, String) {
    let verified = verify_payment(&actors.mechanism, &actors.clock, request)
        .await
        .unwrap();
    let payer = verified.payer.unwrap();
    let clock_trait: Arc<dyn Clock> = Arc::<SystemClock>::clone(&actors.clock);
    let ledger = Arc::new(MemoryLedger::new(8, clock_trait));
    let response = settle_on_ledger(&actors.mechanism, &actors.clock, request, &ledger).await;
    assert!(response.success, "{response:?}");
    assert!(response.transaction.parse::<Signature>().is_ok());
    (payer, response.transaction)
}

fn payload_transaction(request: &PaymentRequest) -> VersionedTransaction {
    let encoded = request
        .payment_payload
        .payload
        .get("transaction")
        .and_then(Value::as_str)
        .unwrap();
    let wire = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .unwrap();
    wincode::deserialize_exact::<VersionedTransaction>(&wire).unwrap()
}

fn replace_payload_transaction(request: &mut PaymentRequest, transaction: &VersionedTransaction) {
    let wire = wincode::serialize(transaction).unwrap();
    let encoded = base64::engine::general_purpose::STANDARD.encode(wire);
    request
        .payment_payload
        .payload
        .insert("transaction".to_owned(), Value::String(encoded));
}

fn edit_v0_message(
    request: &mut PaymentRequest,
    buyer: &Keypair,
    edit: impl FnOnce(&mut solana_message::v0::Message),
) {
    let mut transaction = payload_transaction(request);
    let VersionedMessage::V0(message) = &mut transaction.message else {
        panic!("client payload is not v0");
    };
    edit(message);
    let message_bytes = transaction.message.serialize();
    let buyer_key = buyer.pubkey();
    let buyer_index = transaction
        .message
        .static_account_keys()
        .iter()
        .position(|key| key == &buyer_key)
        .unwrap();
    *transaction.signatures.get_mut(buyer_index).unwrap() = buyer.sign_message(&message_bytes);
    replace_payload_transaction(request, &transaction);
}

fn memo_program_index(message: &solana_message::v0::Message) -> u8 {
    u8::try_from(
        message
            .account_keys
            .iter()
            .position(|key| key == &MEMO_PROGRAM)
            .unwrap(),
    )
    .unwrap()
}

fn remove_memo_instructions(request: &mut PaymentRequest, buyer: &Keypair) {
    edit_v0_message(request, buyer, |message| {
        let memo_index = memo_program_index(message);
        let before = message.instructions.len();
        message
            .instructions
            .retain(|instruction| instruction.program_id_index != memo_index);
        assert_ne!(before, message.instructions.len());
    });
}

fn corrupt_memo_instruction(request: &mut PaymentRequest, buyer: &Keypair) {
    edit_v0_message(request, buyer, |message| {
        let memo_index = memo_program_index(message);
        let mut corrupted = false;
        for instruction in &mut message.instructions {
            if instruction.program_id_index == memo_index {
                instruction.data = b"wrong-chain-memo".to_vec();
                corrupted = true;
            }
        }
        assert!(corrupted);
    });
}

fn set_memo(requirements: &mut PaymentRequirements, memo: &str) {
    requirements
        .extra
        .get_or_insert_with(Map::new)
        .insert("memo".to_owned(), Value::String(memo.to_owned()));
}

fn require_memo_after_creation(request: &mut PaymentRequest, memo: &str) {
    set_memo(&mut request.payment_requirements, memo);
    set_memo(&mut request.payment_payload.accepted, memo);
}

fn object(value: &Value) -> Map<String, Value> {
    value.as_object().unwrap().clone()
}

async fn spl_token_happy_path() {
    const INITIAL: u64 = 1_000_000;
    const AMOUNT: u64 = 123_456;
    let rpc = TestRpc::new(RPC_URL);
    let actors = actors().await;
    let token = setup_token(
        &rpc,
        &actors.buyer,
        &actors.merchant.pubkey(),
        TOKEN_PROGRAM,
        INITIAL,
    )
    .await;
    let merchant_before = rpc.token_balance(&token.merchant_ata).await;
    let buyer_before = rpc.token_balance(&token.buyer_ata).await;
    let finished = requirements(&actors, &token, AMOUNT, None);
    let request = request(&actors, finished).await;
    let (payer, transaction) = settle_payment(&actors, &request).await;
    assert_eq!(payer, actors.buyer.pubkey().to_string());
    let merchant_after = rpc.token_balance(&token.merchant_ata).await;
    let buyer_after = rpc.token_balance(&token.buyer_ata).await;
    assert_eq!(merchant_after - merchant_before, AMOUNT);
    assert_eq!(buyer_before - buyer_after, AMOUNT);
    rpc.confirm(&transaction.parse().unwrap()).await;
    println!("scenario spl-token: ok transaction={transaction} merchant +{AMOUNT} payer -{AMOUNT}");
}

async fn token_2022_happy_path() {
    const INITIAL: u64 = 1_000_000;
    const AMOUNT: u64 = 222_222;
    let rpc = TestRpc::new(RPC_URL);
    let actors = actors().await;
    let token = setup_token(
        &rpc,
        &actors.buyer,
        &actors.merchant.pubkey(),
        TOKEN_2022_PROGRAM,
        INITIAL,
    )
    .await;
    let merchant_before = rpc.token_balance(&token.merchant_ata).await;
    let buyer_before = rpc.token_balance(&token.buyer_ata).await;
    let finished = requirements(&actors, &token, AMOUNT, None);
    let request = request(&actors, finished).await;
    let (payer, transaction) = settle_payment(&actors, &request).await;
    assert_eq!(payer, actors.buyer.pubkey().to_string());
    let merchant_after = rpc.token_balance(&token.merchant_ata).await;
    let buyer_after = rpc.token_balance(&token.buyer_ata).await;
    assert_eq!(merchant_after - merchant_before, AMOUNT);
    assert_eq!(buyer_before - buyer_after, AMOUNT);
    rpc.confirm(&transaction.parse().unwrap()).await;
    println!(
        "scenario token-2022: ok transaction={transaction} merchant +{AMOUNT} payer -{AMOUNT}"
    );
}

async fn ata_creation_sponsored() {
    const INITIAL: u64 = 1_000_000;
    const AMOUNT: u64 = 75_000;
    let rpc = TestRpc::new(RPC_URL);
    let mut config = FacilitatorConfig::default();
    config.policy.ata_creation_sponsored = true;
    let actors = actors_with_config(config).await;
    let token = setup_token_without_merchant(
        &rpc,
        &actors.buyer,
        &actors.merchant.pubkey(),
        TOKEN_PROGRAM,
        INITIAL,
    )
    .await;
    let rent = rpc.rent_exemption(165).await;
    let fee_before = rpc.lamports(&actors.fee_address).await;
    let extra = Some(object(&json!({"ataCreationRequired": true})));
    let finished = requirements(&actors, &token, AMOUNT, extra);
    let request = request(&actors, finished).await;
    let (_payer, transaction) = settle_payment(&actors, &request).await;
    let merchant_after = rpc.token_balance(&token.merchant_ata).await;
    let fee_after = rpc.lamports(&actors.fee_address).await;
    assert_eq!(merchant_after, AMOUNT);
    let fee_delta = fee_before - fee_after;
    assert!(fee_delta > rent, "fee delta {fee_delta}, rent {rent}");
    rpc.confirm(&transaction.parse().unwrap()).await;
    println!(
        "scenario ata-creation-sponsored: ok transaction={transaction} ata_rent={rent} fee_delta={fee_delta}"
    );
}

async fn recipient_ata_missing_unmarked() {
    const INITIAL: u64 = 1_000_000;
    const AMOUNT: u64 = 75_000;
    let rpc = TestRpc::new(RPC_URL);
    let actors = actors().await;
    let token = setup_token_without_merchant(
        &rpc,
        &actors.buyer,
        &actors.merchant.pubkey(),
        TOKEN_PROGRAM,
        INITIAL,
    )
    .await;
    let finished = requirements(&actors, &token, AMOUNT, None);
    let request = request(&actors, finished).await;
    let rejection = verify_payment(&actors.mechanism, &actors.clock, &request)
        .await
        .unwrap_err();
    assert!(
        rejection.is(&SvmErrorCode::RecipientAtaMissing),
        "got {}",
        rejection.code()
    );
    println!(
        "scenario ata-missing-unmarked: ok rejection={}",
        rejection.code()
    );
}

async fn memo_cases() {
    const INITIAL: u64 = 1_000_000;
    const AMOUNT: u64 = 64_000;
    const MEMO: &str = "chain-required-memo";
    let rpc = TestRpc::new(RPC_URL);
    let actors = actors().await;
    let token = setup_token(
        &rpc,
        &actors.buyer,
        &actors.merchant.pubkey(),
        TOKEN_PROGRAM,
        INITIAL,
    )
    .await;

    let extra = Some(object(&json!({"memo": MEMO})));
    let finished = requirements(&actors, &token, AMOUNT, extra);
    let present = request(&actors, finished).await;
    let (_payer, transaction) = settle_payment(&actors, &present).await;
    rpc.confirm(&transaction.parse().unwrap()).await;
    println!("scenario memo-required-present: ok transaction={transaction}");

    let missing_requirements = requirements(&actors, &token, AMOUNT, None);
    let mut missing = request(&actors, missing_requirements).await;
    remove_memo_instructions(&mut missing, &actors.buyer);
    require_memo_after_creation(&mut missing, MEMO);
    let missing_rejection = verify_payment(&actors.mechanism, &actors.clock, &missing)
        .await
        .unwrap_err();
    assert!(
        missing_rejection.is(&SvmErrorCode::MemoCount),
        "got {}",
        missing_rejection.code()
    );
    println!(
        "scenario memo-required-missing: ok rejection={}",
        missing_rejection.code()
    );

    let wrong_requirements = requirements(&actors, &token, AMOUNT, None);
    let mut wrong = request(&actors, wrong_requirements).await;
    corrupt_memo_instruction(&mut wrong, &actors.buyer);
    require_memo_after_creation(&mut wrong, MEMO);
    let wrong_rejection = verify_payment(&actors.mechanism, &actors.clock, &wrong)
        .await
        .unwrap_err();
    assert!(
        wrong_rejection.is(&SvmErrorCode::MemoMismatch),
        "got {}",
        wrong_rejection.code()
    );
    println!(
        "scenario memo-required-wrong: ok rejection={}",
        wrong_rejection.code()
    );
}

async fn replayed_transaction() {
    const INITIAL: u64 = 1_000_000;
    const AMOUNT: u64 = 81_000;
    let rpc = TestRpc::new(RPC_URL);
    let actors = actors().await;
    let token = setup_token(
        &rpc,
        &actors.buyer,
        &actors.merchant.pubkey(),
        TOKEN_PROGRAM,
        INITIAL,
    )
    .await;
    let finished = requirements(&actors, &token, AMOUNT, None);
    let request = request(&actors, finished).await;
    let buyer_initial = rpc.token_balance(&token.buyer_ata).await;
    let clock_trait: Arc<dyn Clock> = Arc::<SystemClock>::clone(&actors.clock);
    let ledger = Arc::new(MemoryLedger::new(8, clock_trait));

    let first = settle_on_ledger(&actors.mechanism, &actors.clock, &request, &ledger).await;
    assert!(first.success, "{first:?}");
    let second = settle_on_ledger(&actors.mechanism, &actors.clock, &request, &ledger).await;
    assert!(second.success, "{second:?}");
    assert_eq!(second.transaction, first.transaction);
    let buyer_after_replays = rpc.token_balance(&token.buyer_ata).await;

    let fresh = fresh_mechanism(&actors);
    let fresh_clock_trait: Arc<dyn Clock> = Arc::<SystemClock>::clone(&actors.clock);
    let fresh_ledger = Arc::new(MemoryLedger::new(8, fresh_clock_trait));
    let replayed = settle_on_ledger(&fresh, &actors.clock, &request, &fresh_ledger).await;
    assert!(!replayed.success, "{replayed:?}");
    assert_eq!(
        replayed.error_reason.as_deref(),
        Some(SvmErrorCode::TransactionSimulationFailed.as_str())
    );
    let buyer_final = rpc.token_balance(&token.buyer_ata).await;
    assert_eq!(buyer_final, buyer_after_replays);
    assert_eq!(buyer_initial - buyer_final, AMOUNT);
    println!(
        "scenario replayed-transaction: ok same_ledger_transaction={} fresh_ledger_rejection={} one_landing",
        first.transaction,
        replayed.error_reason.unwrap()
    );
}

async fn insufficient_funds() {
    const AMOUNT: u64 = 99_999;
    let rpc = TestRpc::new(RPC_URL);
    let actors = actors().await;
    let token = setup_token(
        &rpc,
        &actors.buyer,
        &actors.merchant.pubkey(),
        TOKEN_PROGRAM,
        AMOUNT - 1,
    )
    .await;
    let finished = requirements(&actors, &token, AMOUNT, None);
    let request = request(&actors, finished).await;
    let rejection = verify_payment(&actors.mechanism, &actors.clock, &request)
        .await
        .unwrap_err();
    assert!(
        rejection.is(&ErrorCode::InsufficientFunds),
        "got {}",
        rejection.code()
    );
    println!(
        "scenario insufficient-funds: ok rejection={}",
        rejection.code()
    );
}

/// req: SCHEME-EXACT-SVM-016
/// req: SCHEME-EXACT-SVM-017
/// req: SCHEME-EXACT-SVM-157
#[tokio::test(flavor = "multi_thread")]
async fn validator_chain_scenarios() {
    let Some(mut validator) = Validator::start() else {
        println!("{SKIP_MESSAGE}");
        return;
    };
    let rpc = TestRpc::new(RPC_URL);
    validator.wait_ready(&rpc).await;
    spl_token_happy_path().await;
    token_2022_happy_path().await;
    ata_creation_sponsored().await;
    recipient_ata_missing_unmarked().await;
    memo_cases().await;
    replayed_transaction().await;
    insufficient_funds().await;
}

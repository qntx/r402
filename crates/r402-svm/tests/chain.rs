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

use chain::{RPC_URL, SKIP_MESSAGE, SystemClock, TestRpc, TestToken, Validator, setup_token};
use r402_core::ledger::MemoryLedger;
use r402_core::mechanism::{
    ClientMechanism, FacilitatorMechanism, PayloadContext, ServerMechanism, VerifyContext,
};
use r402_core::settle::{self, Backoff};
use r402_core::settlement::SettlementLedger;
use r402_core::time::Clock;
use r402_core::version::X402Version;
use r402_core::wire::{PaymentPayload, PaymentRequest, PaymentRequirements, SupportedKind};
use r402_svm::client::{ClientConfig, ExactSvmClient};
use r402_svm::facilitator::{ExactSvmFacilitator, FacilitatorConfig};
use r402_svm::networks::SOLANA_DEVNET;
use r402_svm::programs::{TOKEN_2022_PROGRAM, TOKEN_PROGRAM};
use r402_svm::provider::{Provider, Submitter};
use r402_svm::rpc::{RpcClient, RpcConfig, RpcSubmitter};
use r402_svm::server::ExactSvmServer;
use r402_svm::signer::{LocalSigner, Signer};
use solana_keypair::{Keypair, Signer as _};
use solana_signature::Signature;

fn local_signer(keypair: &Keypair) -> Arc<dyn Signer> {
    let mut bytes = keypair.insecure_clone().to_bytes();
    Arc::new(LocalSigner::from_keypair_bytes(&mut bytes).unwrap())
}

struct ChainActors {
    buyer: Keypair,
    merchant: Keypair,
    client: ExactSvmClient,
    mechanism: Arc<dyn FacilitatorMechanism>,
    clock: Arc<SystemClock>,
}

async fn actors() -> ChainActors {
    let buyer = Keypair::new();
    let merchant = Keypair::new();
    let fee = Keypair::new();
    let test_rpc = TestRpc::new(RPC_URL);
    test_rpc.airdrop(&buyer.pubkey(), 2_000_000_000).await;
    test_rpc.airdrop(&fee.pubkey(), 2_000_000_000).await;

    let rpc = Arc::new(RpcClient::new(RPC_URL, RpcConfig::default()).unwrap());
    let provider: Arc<dyn Provider> = Arc::<RpcClient>::clone(&rpc);
    let submitter = Arc::new(RpcSubmitter::new(
        Arc::<RpcClient>::clone(&rpc),
        vec![local_signer(&fee)],
    ));
    let submitter_trait: Arc<dyn Submitter> = submitter;
    let clock = Arc::new(SystemClock);
    let clock_trait: Arc<dyn Clock> = Arc::<SystemClock>::clone(&clock);
    let facilitator = ExactSvmFacilitator::new(
        SOLANA_DEVNET.parse().unwrap(),
        Arc::<dyn Provider>::clone(&provider),
        submitter_trait,
        clock_trait,
        FacilitatorConfig::default(),
    )
    .unwrap();
    let mechanism: Arc<dyn FacilitatorMechanism> = Arc::new(facilitator);
    let client =
        ExactSvmClient::new(local_signer(&buyer), provider, ClientConfig::default()).unwrap();
    ChainActors {
        buyer,
        merchant,
        client,
        mechanism,
        clock,
    }
}

fn requirements(actors: &ChainActors, token: &TestToken, amount: u64) -> PaymentRequirements {
    let network = SOLANA_DEVNET.parse().unwrap();
    let draft = PaymentRequirements {
        scheme: "exact".parse().unwrap(),
        network,
        amount: amount.into(),
        asset: token.mint.to_string(),
        pay_to: actors.merchant.pubkey().to_string(),
        max_timeout_seconds: 60,
        extra: None,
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

async fn settle_payment(actors: &ChainActors, request: &PaymentRequest) -> (String, String) {
    let verified = actors
        .mechanism
        .verify(
            request,
            &VerifyContext {
                now: actors.clock.now(),
            },
        )
        .await
        .unwrap()
        .unwrap();
    let payer = verified.payer.unwrap();
    let clock_trait: Arc<dyn Clock> = Arc::<SystemClock>::clone(&actors.clock);
    let ledger = Arc::new(MemoryLedger::new(8, clock_trait));
    let ledger_trait: Arc<dyn SettlementLedger> = ledger;
    let response = settle::settle(
        request,
        actors.mechanism.settlement(),
        ledger_trait.as_ref(),
        actors.clock.as_ref(),
        &chain::TokioSleeper,
        actors.clock.now().saturating_add(Duration::from_secs(30)),
        Backoff {
            initial: Duration::from_millis(250),
            max: Duration::from_secs(1),
        },
    )
    .await
    .unwrap();
    assert!(response.success, "{response:?}");
    assert!(response.transaction.parse::<Signature>().is_ok());
    (payer, response.transaction)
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
    let finished = requirements(&actors, &token, AMOUNT);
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
    let finished = requirements(&actors, &token, AMOUNT);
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
}

//! Buyer payload-construction behaviour.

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
    reason = "test assertions and builders"
)]

mod common;

use std::sync::{Arc, Mutex};

use base64::Engine;
use common::{Ctx, FakeProvider, devnet, requirements, unique};
use r402_core::entropy::{Entropy, OsEntropy};
use r402_core::error::{Fault, FaultKind};
use r402_core::mechanism::{ClientMechanism, CreatePayloadError, PayloadContext};
use r402_core::time::UnixTime;
use r402_svm::client::{ClientConfig, ConfigError, ExactSvmClient};
use r402_svm::programs::{ATA_PROGRAM, TOKEN_2022_PROGRAM};
use r402_svm::provider::{LatestBlockhash, Provider};
use r402_svm::signer::{Signer, SignerError};
use r402_svm::verify::{Policy, Verifier};
use r402_svm::wire::ExactSvmPayload;
use solana_address::Address;
use solana_hash::Hash;
use solana_keypair::{Keypair, Signer as _};
use solana_message::VersionedMessage;
use solana_signature::Signature;
use solana_transaction::versioned::VersionedTransaction;

struct CountingSigner {
    keypair: Keypair,
    address: Address,
    calls: Mutex<usize>,
}

impl CountingSigner {
    fn new(keypair: Keypair) -> Self {
        Self {
            address: keypair.pubkey(),
            keypair,
            calls: Mutex::new(0),
        }
    }

    fn calls(&self) -> usize {
        *self.calls.lock().unwrap()
    }
}

impl Signer for CountingSigner {
    fn address(&self) -> &Address {
        &self.address
    }

    fn sign_message<'a>(
        &'a self,
        message: &'a [u8],
    ) -> r402_core::BoxFuture<'a, Result<Signature, SignerError>> {
        *self.calls.lock().unwrap() += 1;
        Box::pin(async move { Ok(self.keypair.sign_message(message)) })
    }
}

struct FixedEntropy;

impl Entropy for FixedEntropy {
    fn fill(&self, out: &mut [u8]) -> Result<(), Fault> {
        const BYTES: [u8; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
        out.copy_from_slice(&BYTES[..out.len()]);
        Ok(())
    }
}

#[derive(Default)]
struct FailingEntropy {
    calls: Mutex<usize>,
}

impl FailingEntropy {
    fn calls(&self) -> usize {
        *self.calls.lock().unwrap()
    }
}

impl Entropy for FailingEntropy {
    fn fill(&self, _out: &mut [u8]) -> Result<(), Fault> {
        *self
            .calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) += 1;
        Err(Fault::bare(FaultKind::Randomness))
    }
}

struct Fixture {
    ctx: Ctx,
    provider: Arc<FakeProvider>,
    signer: Arc<CountingSigner>,
    client: ExactSvmClient,
    requirements: r402_core::wire::PaymentRequirements,
}

fn make_fixture() -> Fixture {
    make_fixture_with_entropy(Arc::new(OsEntropy))
}

fn make_fixture_with_entropy(entropy: Arc<dyn Entropy>) -> Fixture {
    let ctx = Ctx::new();
    let provider = FakeProvider::new(LatestBlockhash {
        blockhash: ctx.hash.clone(),
        last_valid_block_height: 100,
    });
    provider.add_happy_accounts(&ctx);
    let provider = Arc::new(provider);
    let signer = Arc::new(CountingSigner::new(ctx.payer.insecure_clone()));
    let provider_trait: Arc<dyn Provider> = Arc::<FakeProvider>::clone(&provider);
    let client = ExactSvmClient::new(
        Arc::<CountingSigner>::clone(&signer),
        provider_trait,
        entropy,
        ClientConfig::default(),
    )
    .unwrap();
    let requirements = requirements(&ctx);
    Fixture {
        ctx,
        provider,
        signer,
        client,
        requirements,
    }
}

const fn payload_context() -> PayloadContext<'static> {
    PayloadContext {
        now: UnixTime::from_secs(1_000),
        extensions: None,
    }
}

async fn create(fixture: &Fixture) -> r402_core::wire::Object {
    fixture
        .client
        .create_payload(&fixture.requirements, &payload_context())
        .await
        .unwrap()
        .payload
}

fn transaction(object: &r402_core::wire::Object) -> VersionedTransaction {
    let payload = ExactSvmPayload::from_object(object).unwrap();
    let wire = base64::engine::general_purpose::STANDARD
        .decode(payload.transaction)
        .unwrap();
    wincode::deserialize(&wire).unwrap()
}

fn program(tx: &VersionedTransaction, instruction: usize) -> Address {
    let compiled = &tx.message.instructions()[instruction];
    tx.message.static_account_keys()[compiled.program_id_index as usize]
}

fn memo_data(tx: &VersionedTransaction) -> Vec<u8> {
    tx.message.instructions().last().unwrap().data.clone()
}

async fn verify(fixture: &Fixture, object: r402_core::wire::Object, sponsored: bool) -> bool {
    let mut request = common::payment_request(&fixture.ctx, String::new());
    request.payment_payload.payload = object;
    request.payment_requirements = fixture.requirements.clone();
    request.payment_payload.accepted = fixture.requirements.clone();
    let provider: Arc<dyn Provider> = Arc::<FakeProvider>::clone(&fixture.provider);
    let policy = Policy {
        ata_creation_sponsored: sponsored,
        ..Policy::default()
    };
    let verifier = Verifier::new(devnet(), provider, vec![fixture.ctx.fee_address()], policy);
    verifier.check(&request).await.unwrap().is_ok()
}

/// req: SCHEME-EXACT-SVM-007
/// req: SCHEME-EXACT-SVM-009
/// req: SCHEME-EXACT-SVM-010
/// req: SCHEME-EXACT-SVM-058
/// req: SCHEME-EXACT-SVM-101
#[tokio::test]
async fn produced_transaction_passes_our_own_verify() {
    let fixture = make_fixture();
    let payload = create(&fixture).await;
    assert!(matches!(
        transaction(&payload).message,
        VersionedMessage::V0(_)
    ));
    assert!(verify(&fixture, payload, false).await);
    assert_eq!(fixture.signer.calls(), 1);
}

/// req: SCHEME-EXACT-SVM-024
/// req: SCHEME-EXACT-SVM-025
/// req: SCHEME-EXACT-SVM-027
/// req: SCHEME-EXACT-SVM-115
#[tokio::test]
async fn memo_comes_from_extra_when_present() {
    let fixture = make_fixture();
    let payload = create(&fixture).await;
    assert_eq!(memo_data(&transaction(&payload)), fixture.ctx.memo);
}

/// req: SCHEME-EXACT-SVM-220
/// req: SCHEME-EXACT-SVM-115
#[tokio::test]
async fn absent_memo_is_random_lowercase_hex_and_differs_between_payloads() {
    let mut fixture = make_fixture();
    fixture.requirements.extra.as_mut().unwrap().remove("memo");
    let first = create(&fixture).await;
    let second = create(&fixture).await;
    let first_memo = memo_data(&transaction(&first));
    let second_memo = memo_data(&transaction(&second));
    assert_eq!(first_memo.len(), 32);
    assert!(
        first_memo
            .iter()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    );
    assert_ne!(first_memo, second_memo);
}

#[tokio::test]
async fn absent_memo_uses_the_injected_entropy_bytes() {
    let mut fixture = make_fixture_with_entropy(Arc::new(FixedEntropy));
    fixture.requirements.extra.as_mut().unwrap().remove("memo");
    let payload = create(&fixture).await;
    assert_eq!(
        memo_data(&transaction(&payload)),
        b"000102030405060708090a0b0c0d0e0f".to_vec()
    );
}

#[tokio::test]
async fn absent_memo_reports_entropy_failure() {
    let entropy = Arc::new(FailingEntropy::default());
    let mut fixture = make_fixture_with_entropy(Arc::<FailingEntropy>::clone(&entropy));
    fixture.requirements.extra.as_mut().unwrap().remove("memo");
    let error = fixture
        .client
        .create_payload(&fixture.requirements, &payload_context())
        .await
        .unwrap_err();
    match error {
        CreatePayloadError::Unsupported { reason } => {
            assert_eq!(reason, "randomness unavailable");
        }
        CreatePayloadError::Signer(_) => panic!("entropy failure is not a signer failure"),
    }
    assert_eq!(entropy.calls(), 1);
}

#[tokio::test]
async fn explicit_memo_bypasses_entropy() {
    let entropy = Arc::new(FailingEntropy::default());
    let fixture = make_fixture_with_entropy(Arc::<FailingEntropy>::clone(&entropy));
    let payload = create(&fixture).await;
    assert_eq!(memo_data(&transaction(&payload)), fixture.ctx.memo);
    assert_eq!(entropy.calls(), 0);
}

/// req: SCHEME-EXACT-SVM-008
/// req: SCHEME-EXACT-SVM-028
/// req: SCHEME-EXACT-SVM-029
#[tokio::test]
async fn valid_recent_blockhash_is_used_without_a_provider_fetch() {
    let mut fixture = make_fixture();
    let hash = Hash::new_from_array([44; 32]);
    fixture.requirements.extra.as_mut().unwrap().insert(
        "recentBlockhash".to_owned(),
        serde_json::json!(hash.to_string()),
    );
    let before = fixture.provider.calls().len();
    create(&fixture).await;
    assert!(
        !fixture.provider.calls()[before..]
            .iter()
            .any(|call| call == "latest_blockhash")
    );
}

/// req: SCHEME-EXACT-SVM-008
/// req: SCHEME-EXACT-SVM-030
#[tokio::test]
async fn absent_or_malformed_recent_blockhash_fetches_from_provider() {
    for value in [None, Some(serde_json::json!("not-a-hash"))] {
        let mut fixture = make_fixture();
        if let Some(value) = value {
            fixture
                .requirements
                .extra
                .as_mut()
                .unwrap()
                .insert("recentBlockhash".to_owned(), value);
        }
        create(&fixture).await;
        assert!(
            fixture
                .provider
                .calls()
                .iter()
                .any(|call| call == "latest_blockhash")
        );
    }
}

#[test]
fn supports_requires_solana_v0_decodable_extra_and_a_supported_flow() {
    let fixture = make_fixture();
    assert!(fixture.client.supports(&fixture.requirements));

    let mut version_one = fixture.requirements.clone();
    version_one
        .extra
        .as_mut()
        .unwrap()
        .insert("transactionVersions".to_owned(), serde_json::json!([1]));
    assert!(!fixture.client.supports(&version_one));

    let mut implicit_versions = fixture.requirements.clone();
    implicit_versions
        .extra
        .as_mut()
        .unwrap()
        .remove("transactionVersions");
    assert!(fixture.client.supports(&implicit_versions));

    let mut wrong_network = fixture.requirements.clone();
    wrong_network.network = "eip155:84532".parse().unwrap();
    assert!(!fixture.client.supports(&wrong_network));

    let mut escrow = fixture.requirements.clone();
    escrow
        .extra
        .as_mut()
        .unwrap()
        .insert("paymentFlow".to_owned(), serde_json::json!("escrow"));
    assert!(!fixture.client.supports(&escrow));

    let mut unknown_method = fixture.requirements.clone();
    unknown_method.extra.as_mut().unwrap().insert(
        "assetTransferMethod".to_owned(),
        serde_json::json!("eip3009"),
    );
    assert!(!fixture.client.supports(&unknown_method));

    let mut null_method = fixture.requirements.clone();
    null_method
        .extra
        .as_mut()
        .unwrap()
        .insert("assetTransferMethod".to_owned(), serde_json::Value::Null);
    assert!(!fixture.client.supports(&null_method));

    let mut missing_fee_payer = fixture.requirements.clone();
    missing_fee_payer.extra.as_mut().unwrap().remove("feePayer");
    assert!(!fixture.client.supports(&missing_fee_payer));
}

#[tokio::test]
async fn create_payload_rejects_unsupported_static_terms_before_signing() {
    let fixture = make_fixture();
    let mut wrong_network = fixture.requirements.clone();
    wrong_network.network = "eip155:84532".parse().unwrap();
    let mut unknown_method = fixture.requirements.clone();
    unknown_method.extra.as_mut().unwrap().insert(
        "assetTransferMethod".to_owned(),
        serde_json::json!("eip3009"),
    );
    let mut escrow = fixture.requirements.clone();
    escrow
        .extra
        .as_mut()
        .unwrap()
        .insert("paymentFlow".to_owned(), serde_json::json!("escrow"));

    for requirements in [wrong_network, unknown_method, escrow] {
        assert!(
            fixture
                .client
                .create_payload(&requirements, &payload_context())
                .await
                .is_err()
        );
    }
    assert_eq!(fixture.signer.calls(), 0);
}

/// req: SCHEME-EXACT-SVM-044
/// req: SCHEME-EXACT-SVM-057
/// req: SCHEME-EXACT-SVM-060
/// req: SCHEME-EXACT-SVM-061
#[tokio::test]
async fn version_one_only_is_unsupported_transaction_version() {
    let mut fixture = make_fixture();
    fixture
        .requirements
        .extra
        .as_mut()
        .unwrap()
        .insert("transactionVersions".to_owned(), serde_json::json!([1]));
    let error = fixture
        .client
        .create_payload(&fixture.requirements, &payload_context())
        .await
        .unwrap_err();
    let CreatePayloadError::Unsupported { reason } = error else {
        panic!("expected unsupported");
    };
    assert!(
        reason.contains("unsupported_transaction_version"),
        "{reason}"
    );
}

fn add_splits(fixture: &mut Fixture, count: usize, mark_one: bool) {
    let splits = (0..count)
        .map(|index| {
            serde_json::json!({
                "payTo": unique(50 + u8::try_from(index).unwrap()).to_string(),
                "amount": "100",
                "ataCreationRequired": mark_one && index == 0,
            })
        })
        .collect::<Vec<_>>();
    fixture
        .requirements
        .extra
        .as_mut()
        .unwrap()
        .insert("splits".to_owned(), serde_json::Value::Array(splits));
}

/// req: SCHEME-EXACT-SVM-171
/// req: SCHEME-EXACT-SVM-172
/// req: SCHEME-EXACT-SVM-202
#[tokio::test]
async fn invalid_splits_fail_before_the_signer_is_called() {
    let mut fixture = make_fixture();
    fixture.requirements.extra.as_mut().unwrap().insert(
        "splits".to_owned(),
        serde_json::json!([{ "payTo": unique(50).to_string(), "amount": fixture.ctx.amount.to_string() }]),
    );
    assert!(
        fixture
            .client
            .create_payload(&fixture.requirements, &payload_context())
            .await
            .is_err()
    );
    assert_eq!(fixture.signer.calls(), 0);
}

/// req: SCHEME-EXACT-SVM-069
#[tokio::test]
async fn missing_fee_payer_is_rejected_before_signing() {
    let mut fixture = make_fixture();
    fixture
        .requirements
        .extra
        .as_mut()
        .unwrap()
        .remove("feePayer");
    assert!(
        fixture
            .client
            .create_payload(&fixture.requirements, &payload_context())
            .await
            .is_err()
    );
    assert_eq!(fixture.signer.calls(), 0);
}

/// req: SCHEME-EXACT-SVM-165
#[tokio::test]
async fn split_memos_are_not_emitted_on_chain() {
    let mut fixture = make_fixture();
    fixture.requirements.extra.as_mut().unwrap().insert(
        "splits".to_owned(),
        serde_json::json!([{
            "payTo": unique(50).to_string(),
            "amount": "100",
            "memo": "platform fee"
        }]),
    );
    let payload = create(&fixture).await;
    assert_eq!(memo_data(&transaction(&payload)), fixture.ctx.memo);
    assert_ne!(memo_data(&transaction(&payload)), b"platform fee");
}

/// req: SCHEME-EXACT-SVM-038
/// req: SCHEME-EXACT-SVM-039
/// req: SCHEME-EXACT-SVM-040
/// req: SCHEME-EXACT-SVM-187
/// req: SCHEME-EXACT-SVM-188
/// req: SCHEME-EXACT-SVM-190
#[tokio::test]
async fn marked_missing_recipient_gets_fee_payer_funded_create_and_verifies() {
    let mut fixture = make_fixture();
    fixture
        .requirements
        .extra
        .as_mut()
        .unwrap()
        .insert("ataCreationRequired".to_owned(), serde_json::json!(true));
    fixture.provider.remove_account(&fixture.ctx.merchant_ata());
    let payload = create(&fixture).await;
    let tx = transaction(&payload);
    assert_eq!(program(&tx, 2), ATA_PROGRAM);
    assert_eq!(tx.message.instructions()[2].data, vec![1]);
    assert!(verify(&fixture, payload, true).await);
}

/// req: SCHEME-EXACT-SVM-187
/// req: SCHEME-EXACT-SVM-192
#[tokio::test]
async fn existing_recipient_ata_means_no_create_instruction() {
    let mut fixture = make_fixture();
    fixture
        .requirements
        .extra
        .as_mut()
        .unwrap()
        .insert("ataCreationRequired".to_owned(), serde_json::json!(true));
    let payload = create(&fixture).await;
    let tx = transaction(&payload);
    assert_eq!(program(&tx, 2), r402_svm::programs::TOKEN_PROGRAM);
}

/// req: SCHEME-EXACT-SVM-090
#[test]
fn compute_unit_price_is_bounded_at_construction() {
    let fixture = make_fixture();
    let signer: Arc<dyn Signer> = Arc::<CountingSigner>::clone(&fixture.signer);
    let provider: Arc<dyn Provider> = Arc::<FakeProvider>::clone(&fixture.provider);
    assert_eq!(Policy::default().max_compute_unit_price, 5_000_000);
    assert!(
        ExactSvmClient::new(
            Arc::clone(&signer),
            Arc::clone(&provider),
            Arc::new(OsEntropy),
            ClientConfig {
                compute_unit_price: 5_000_000,
            },
        )
        .is_ok()
    );
    let error = ExactSvmClient::new(
        signer,
        provider,
        Arc::new(OsEntropy),
        ClientConfig {
            compute_unit_price: 5_000_001,
        },
    )
    .unwrap_err();
    assert_eq!(error, ConfigError::ComputeUnitPriceTooHigh);
}

/// req: SCHEME-EXACT-SVM-198
/// req: SCHEME-EXACT-SVM-203
/// req: SCHEME-EXACT-SVM-207
/// req: SCHEME-EXACT-SVM-212
#[tokio::test]
async fn compute_unit_limit_formula_uses_splits_and_creates() {
    let fixture = make_fixture();
    let payload = create(&fixture).await;
    let tx = transaction(&payload);
    assert_eq!(tx.message.instructions()[0].data, vec![2, 32, 78, 0, 0]);

    let mut split = make_fixture();
    add_splits(&mut split, 2, true);
    let payload = create(&split).await;
    let tx = transaction(&payload);
    assert_eq!(tx.message.instructions()[0].data, vec![2, 144, 95, 1, 0]);
    let transfer_discriminator = r402_svm::programs::encode_transfer_checked(0, 0)[0];
    let transfers = tx
        .message
        .instructions()
        .iter()
        .filter(|ix| ix.data.len() == 10 && ix.data[0] == transfer_discriminator)
        .count();
    assert_eq!(transfers, 3);
    let creates = tx
        .message
        .instructions()
        .iter()
        .filter(|ix| ix.data == vec![1])
        .collect::<Vec<_>>();
    assert_eq!(creates.len(), 1);
    let owner_index = usize::from(creates[0].accounts[2]);
    assert_eq!(tx.message.static_account_keys()[owner_index], unique(50));
}

#[tokio::test]
async fn token_2022_mint_uses_the_token_2022_program() {
    let fixture = make_fixture();
    fixture
        .provider
        .update_account(&fixture.ctx.mint, |account| {
            account.owner = TOKEN_2022_PROGRAM;
        });
    let payload = create(&fixture).await;
    let tx = transaction(&payload);
    assert_eq!(program(&tx, 2), TOKEN_2022_PROGRAM);
}

/// req: SCHEME-EXACT-SVM-064
/// req: SCHEME-EXACT-SVM-175
#[tokio::test]
async fn oversized_transaction_is_unsupported() {
    let mut fixture = make_fixture();
    let splits = (0..8)
        .map(|index| {
            serde_json::json!({
                "payTo": unique(50 + index).to_string(),
                "amount": "100",
                "ataCreationRequired": true,
            })
        })
        .collect::<Vec<_>>();
    fixture
        .requirements
        .extra
        .as_mut()
        .unwrap()
        .insert("splits".to_owned(), serde_json::Value::Array(splits));
    fixture
        .requirements
        .extra
        .as_mut()
        .unwrap()
        .insert("memo".to_owned(), serde_json::json!("x".repeat(256)));
    let error = fixture
        .client
        .create_payload(&fixture.requirements, &payload_context())
        .await
        .unwrap_err();
    let CreatePayloadError::Unsupported { reason } = error else {
        panic!("expected unsupported");
    };
    assert!(reason.contains("transaction_size_exceeded"), "{reason}");
}

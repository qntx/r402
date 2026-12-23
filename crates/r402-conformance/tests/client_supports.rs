//! Client selection across several mechanisms of one scheme.

#![allow(
    unused_crate_dependencies,
    reason = "each test binary uses a subset of the dependencies"
)]
#![allow(
    clippy::tests_outside_test_module,
    reason = "requirement-linked test file"
)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::missing_assert_message,
    clippy::clone_on_ref_ptr,
    clippy::shadow_unrelated,
    clippy::redundant_clone,
    reason = "test assertions"
)]

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use alloy_primitives::Address as EvmAddress;
use r402_client::{AssetKey, Budget, Client, PayError, Payment, Policy, Refusal};
use r402_core::BoxFuture;
use r402_core::amount::Amount;
use r402_core::entropy::OsEntropy;
use r402_core::error::{Fault, FaultKind};
use r402_core::mechanism::ClientMechanism;
use r402_core::time::UnixTime;
use r402_core::version::X402Version;
use r402_core::wire::{Object, PaymentRequired, PaymentRequirements, ResourceInfo};
use r402_evm::client::{ExactEvmClient, LocalSigner, Signer as EvmSigner};
use r402_evm::eip712::TypedData;
use r402_svm::client::{ClientConfig, ExactSvmClient};
use r402_svm::programs::{TOKEN_PROGRAM, associated_token_address};
use r402_svm::provider::{
    Account, Commitment, ConfirmedTransactionEvidence, LatestBlockhash, Provider, SignatureStatus,
    Simulation,
};
use r402_svm::signer::{Signer as SvmSigner, SignerError};
use r402_svm::transaction::MessageVersion;
use r402_testkit::runtime::ManualRuntime;
use r402_testkit::time::ManualClock;
use serde_json::Value;
use solana_address::Address;
use solana_hash::Hash;
use solana_keypair::Keypair;
use solana_signature::Signature;

const START: UnixTime = UnixTime::from_secs(10_000);

struct CountingEvmSigner {
    inner: LocalSigner,
    calls: Arc<AtomicUsize>,
}

impl EvmSigner for CountingEvmSigner {
    fn address(&self) -> EvmAddress {
        <LocalSigner as EvmSigner>::address(&self.inner)
    }

    fn sign_typed_data<'a>(
        &'a self,
        typed_data: &'a TypedData,
    ) -> BoxFuture<'a, Result<[u8; 65], Box<dyn std::error::Error + Send + Sync>>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        <LocalSigner as EvmSigner>::sign_typed_data(&self.inner, typed_data)
    }
}

fn evm_mechanism() -> (
    ExactEvmClient<CountingEvmSigner, OsEntropy>,
    Arc<AtomicUsize>,
) {
    let mut key = [0_u8; 32];
    key[31] = 2;
    let calls = Arc::new(AtomicUsize::new(0));
    let signer = CountingEvmSigner {
        inner: LocalSigner::from_bytes(key).unwrap(),
        calls: Arc::clone(&calls),
    };
    (ExactEvmClient::new(signer, OsEntropy), calls)
}

const fn svm_address(byte: u8) -> Address {
    Address::new_from_array([byte; 32])
}

struct CountingSvmSigner {
    keypair: Keypair,
    address: Address,
    calls: Arc<AtomicUsize>,
}

impl CountingSvmSigner {
    fn new() -> Self {
        use solana_keypair::Signer as _;

        let keypair = Keypair::new_from_array([3; 32]);
        Self {
            address: keypair.pubkey(),
            keypair,
            calls: Arc::new(AtomicUsize::new(0)),
        }
    }
}

impl SvmSigner for CountingSvmSigner {
    fn address(&self) -> &Address {
        &self.address
    }

    fn sign_message<'a>(
        &'a self,
        message: &'a [u8],
    ) -> BoxFuture<'a, Result<Signature, SignerError>> {
        use solana_keypair::Signer as _;

        self.calls.fetch_add(1, Ordering::SeqCst);
        let signature = self.keypair.sign_message(message);
        Box::pin(async move { Ok(signature) })
    }
}

struct StaticProvider {
    accounts: BTreeMap<Address, Account>,
    latest: LatestBlockhash,
}

impl Provider for StaticProvider {
    fn account<'a>(
        &'a self,
        address: &'a Address,
    ) -> BoxFuture<'a, Result<Option<Account>, Fault>> {
        let account = self.accounts.get(address).cloned();
        Box::pin(async move { Ok(account) })
    }

    fn latest_blockhash(&self) -> BoxFuture<'_, Result<LatestBlockhash, Fault>> {
        let latest = self.latest.clone();
        Box::pin(async move { Ok(latest) })
    }

    fn block_height(&self, _commitment: Commitment) -> BoxFuture<'_, Result<u64, Fault>> {
        Box::pin(async { Err(Fault::bare(FaultKind::Network)) })
    }

    fn simulate<'a>(
        &'a self,
        _transaction: &'a [u8],
        _sig_verify: bool,
        _inner_instructions: bool,
    ) -> BoxFuture<'a, Result<Simulation, Fault>> {
        Box::pin(async { Err(Fault::bare(FaultKind::Network)) })
    }

    fn confirmed_transaction<'a>(
        &'a self,
        _signature: &'a Signature,
        _commitment: Commitment,
    ) -> BoxFuture<'a, Result<Option<ConfirmedTransactionEvidence>, Fault>> {
        Box::pin(async { Err(Fault::bare(FaultKind::Network)) })
    }

    fn signature_status<'a>(
        &'a self,
        _signature: &'a Signature,
    ) -> BoxFuture<'a, Result<Option<SignatureStatus>, Fault>> {
        Box::pin(async { Err(Fault::bare(FaultKind::Network)) })
    }

    fn minimum_balance(&self, _space: u64) -> BoxFuture<'_, Result<u64, Fault>> {
        Box::pin(async { Err(Fault::bare(FaultKind::Network)) })
    }
    fn genesis_hash(&self) -> BoxFuture<'_, Result<Hash, Fault>> {
        Box::pin(async { Err(Fault::bare(FaultKind::Network)) })
    }

    fn balance<'a>(&'a self, _address: &'a Address) -> BoxFuture<'a, Result<u64, Fault>> {
        Box::pin(async { Err(Fault::bare(FaultKind::Network)) })
    }
}

struct SvmFixture {
    mechanism: ExactSvmClient,
    requirements: PaymentRequirements,
    signer_calls: Arc<AtomicUsize>,
}

fn svm_fixture() -> SvmFixture {
    let fee_payer = svm_address(1);
    let merchant = svm_address(3);
    let mint = svm_address(4);
    let hash = Hash::new_from_array([7; 32]);
    let counting = CountingSvmSigner::new();
    let signer_calls = Arc::clone(&counting.calls);
    let signer: Arc<dyn SvmSigner> = Arc::new(counting);

    let mut mint_data = vec![0_u8; 82];
    mint_data[44] = 6;
    mint_data[45] = 1;
    let merchant_ata = associated_token_address(&merchant, &mint, &TOKEN_PROGRAM).unwrap();
    let accounts = BTreeMap::from([
        (
            mint,
            Account {
                owner: TOKEN_PROGRAM,
                lamports: 1,
                data: mint_data,
            },
        ),
        (
            merchant_ata,
            Account {
                owner: TOKEN_PROGRAM,
                lamports: 1,
                data: vec![0_u8; 165],
            },
        ),
    ]);
    let provider: Arc<dyn Provider> = Arc::new(StaticProvider {
        accounts,
        latest: LatestBlockhash {
            blockhash: hash.clone(),
            last_valid_block_height: 100,
        },
    });
    let mechanism = ExactSvmClient::new(
        signer,
        provider,
        Arc::new(OsEntropy),
        ClientConfig::default(),
    )
    .unwrap();

    let mut extra = Object::new();
    extra.insert("feePayer".to_owned(), Value::from(fee_payer.to_string()));
    extra.insert("memo".to_owned(), Value::from("invoice-1"));
    extra.insert("recentBlockhash".to_owned(), Value::from(hash.to_string()));
    extra.insert("transactionVersions".to_owned(), serde_json::json!([0]));
    let requirements = PaymentRequirements {
        scheme: "exact".parse().unwrap(),
        network: r402_svm::networks::SOLANA_DEVNET.parse().unwrap(),
        amount: Amount::from(1_000_000_u64),
        asset: mint.to_string(),
        pay_to: merchant.to_string(),
        max_timeout_seconds: 60,
        extra: Some(extra),
    };
    SvmFixture {
        mechanism,
        requirements,
        signer_calls,
    }
}

fn evm_requirements(method: &str, flow: Option<&str>) -> PaymentRequirements {
    let mut value = common::requirements();
    let extra = value
        .get_mut("extra")
        .and_then(Value::as_object_mut)
        .unwrap();
    extra.insert("assetTransferMethod".to_owned(), Value::from(method));
    if let Some(flow) = flow {
        extra.insert("paymentFlow".to_owned(), Value::from(flow));
    }
    serde_json::from_value(value).unwrap()
}

fn required(accepts: Vec<PaymentRequirements>) -> PaymentRequired {
    PaymentRequired {
        x402_version: X402Version,
        error: None,
        resource: ResourceInfo {
            url: "https://example.test/resource".to_owned(),
            description: None,
            mime_type: None,
            service_name: None,
            tags: None,
            icon_url: None,
        },
        accepts,
        extensions: None,
    }
}

fn pay(client: &Client, runtime: &ManualRuntime, required: &PaymentRequired) -> Payment {
    let client = client.clone();
    let required = required.clone();
    runtime.block_on(async move { client.pay("host", &required).await.unwrap() })
}

fn budgeted_to(requirements: &PaymentRequirements) -> Policy {
    Policy {
        budget: Some(Budget {
            window: Duration::from_secs(60),
            limits: BTreeMap::from([(
                AssetKey {
                    network: requirements.network.clone(),
                    asset: requirements.asset.clone(),
                },
                requirements.amount.clone(),
            )]),
            max_hosts: 8,
        }),
        ..Policy::default()
    }
}

fn evm_test_client(policy: Policy) -> (Client, Arc<ManualRuntime>, Arc<AtomicUsize>) {
    let clock = Arc::new(ManualClock::new(START));
    let runtime = ManualRuntime::new(clock.clone());
    let (mechanism, calls) = evm_mechanism();
    let client = Client::builder(clock)
        .mechanism(Arc::new(mechanism))
        .policy(policy)
        .build()
        .unwrap();
    (client, runtime, calls)
}

#[test]
fn one_client_holding_evm_and_svm_exact_pays_entries_of_both_networks() {
    let clock = Arc::new(ManualClock::new(START));
    let runtime = ManualRuntime::new(clock.clone());
    let (evm_mechanism, evm_calls) = evm_mechanism();
    let svm = svm_fixture();
    let svm_calls = Arc::clone(&svm.signer_calls);
    let svm_requirements = svm.requirements.clone();
    let evm: Arc<dyn ClientMechanism> = Arc::new(evm_mechanism);
    let svm_mechanism: Arc<dyn ClientMechanism> = Arc::new(svm.mechanism);
    let client = Client::builder(clock)
        .mechanism(evm)
        .mechanism(svm_mechanism)
        .build()
        .unwrap();

    let evm_requirements = evm_requirements("eip3009", None);
    let evm_payment = pay(&client, &runtime, &required(vec![evm_requirements.clone()]));
    assert_eq!(evm_payment.requirements, evm_requirements);
    assert_eq!(evm_payment.requirements.network.namespace(), "eip155");
    assert!(
        evm_payment
            .payload
            .payload
            .get("signature")
            .and_then(Value::as_str)
            .is_some_and(|signature| signature.starts_with("0x") && signature.len() == 132)
    );
    assert!(evm_payment.payload.payload.contains_key("authorization"));
    assert_eq!(evm_calls.load(Ordering::SeqCst), 1);

    let svm_payment = pay(&client, &runtime, &required(vec![svm_requirements.clone()]));
    assert_eq!(svm_payment.requirements, svm_requirements);
    assert_eq!(svm_payment.requirements.network.namespace(), "solana");
    let transaction = svm_payment
        .payload
        .payload
        .get("transaction")
        .and_then(Value::as_str)
        .unwrap();
    let decoded = r402_svm::transaction::decode(transaction).unwrap();
    assert_eq!(decoded.version(), MessageVersion::V0);
    assert_eq!(
        decoded.transaction().signatures[0],
        Signature::default(),
        "the fee-payer signature slot stays empty"
    );
    assert_ne!(
        decoded.transaction().signatures[1],
        Signature::default(),
        "the buyer signature is present"
    );
    assert_eq!(svm_calls.load(Ordering::SeqCst), 1);
}

/// req: CORE-144
#[test]
fn erc7710_is_skipped_for_eip3009_without_calling_the_signer_for_it() {
    let (client, runtime, calls) = evm_test_client(Policy::default());
    let unsupported = evm_requirements("erc7710", Some("authorization"));
    let supported = evm_requirements("eip3009", None);
    let payment = pay(
        &client,
        &runtime,
        &required(vec![unsupported, supported.clone()]),
    );
    assert_eq!(payment.requirements, supported);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "only the selected eip3009 entry was signed"
    );
}

/// req: CORE-144
#[test]
fn erc7710_only_is_unsupported_and_reserves_no_budget() {
    let unsupported = evm_requirements("erc7710", None);
    let (client, runtime, calls) = evm_test_client(budgeted_to(&unsupported));
    let error = {
        let client = client.clone();
        let required = required(vec![unsupported]);
        runtime
            .block_on(async move { client.pay("host", &required).await })
            .unwrap_err()
    };
    assert!(matches!(
        error,
        PayError::NothingAcceptable(refusals) if refusals == vec![Refusal::Unsupported]
    ));

    let supported = evm_requirements("eip3009", None);
    let payment = pay(&client, &runtime, &required(vec![supported]));
    assert_eq!(payment.requirements.network.namespace(), "eip155");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "the unsupported entry left the full budget for the supported payment"
    );
}

/// req: CORE-144
#[test]
fn transaction_proof_upfront_is_skipped() {
    let (client, runtime, calls) = evm_test_client(Policy::default());
    let unsupported = evm_requirements("transaction-proof", Some("upfront"));
    let supported = evm_requirements("eip3009", Some("upfront"));
    let payment = pay(
        &client,
        &runtime,
        &required(vec![unsupported, supported.clone()]),
    );
    assert_eq!(payment.requirements, supported);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

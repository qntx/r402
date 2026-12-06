//! End-to-end exact-EVM settlement tests against anvil.

#![cfg(all(feature = "facilitator", feature = "client", feature = "local-signer"))]
#![allow(
    unused_crate_dependencies,
    clippy::tests_outside_test_module,
    clippy::unwrap_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::missing_assert_message,
    clippy::unwrap_in_result,
    clippy::expect_used,
    clippy::redundant_clone,
    clippy::clone_on_ref_ptr,
    clippy::items_after_statements,
    clippy::missing_const_for_fn,
    clippy::too_many_lines,
    clippy::excessive_nesting,
    reason = "chain integration tests use concise panic-driven fixtures"
)]

use std::future::Future;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::{Duration, SystemTime};

use alloy_primitives::{Address, B256, U256, address, b256, keccak256};
use alloy_sol_types::SolValue;
use alloy_transport_http::reqwest;
use r402_core::ledger::MemoryLedger;
use r402_core::mechanism::{ClientMechanism as _, PayloadContext};
use r402_core::network::Network;
use r402_core::settle::{Backoff, settle};
use r402_core::time::{Clock, Sleeper, UnixTime};
use r402_core::version::X402Version;
use r402_core::wire::{Object, PaymentPayload, PaymentRequest, PaymentRequirements};
use r402_evm::client::{ExactEvmClient, LocalSigner, Signer as _};
use r402_evm::entropy::Entropy;
use r402_evm::networks::{EXACT_PERMIT2_PROXY, MULTICALL3, PERMIT2};
use r402_evm::provider::Provider;
use r402_evm::rpc::{RpcConfig, RpcEndpoint, RpcProvider};
use r402_evm::submitter::{AccountSubmitter, FacilitatorAccount, FeePolicy, Submitter};
use r402_evm::verify::{ChainConfig, ExactEvmFacilitator};
use serde_json::{Value, json};

const CHAIN_ID: u64 = 31337;
const CREATE2_DEPLOYER: Address = address!("4e59b44847b379578588920cA78FbF26c0B4956C");
const PERMIT2_SALT: B256 =
    b256!("0000000000000000000000000000000000000000d3af2663da51c10215000000");
const EXACT_SALT: B256 = b256!("0000000000000000000000000000000000000000000000003000000007263b0e");
const FACILITATOR_KEY: &str = "ac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
const PAYER_KEY: &str = "59c6995e998f97a5a0044966f094538e9dae1670fc1b60e3866d52f8d3a3d53d";
const DEPLOYER_ACCOUNT: Address = address!("f39Fd6e51aad88F6F4ce6aB8827279cffFb92266");
const PAY_TO: Address = address!("3C44CdDdB6a900fa2b585dd299e03d12FA4293BC");
const FIRST_PORT: u16 = 18450;
const LAST_PORT: u16 = 18499;

static PORT_OFFSET: AtomicU16 = AtomicU16::new(0);

struct TokioClock;

impl Clock for TokioClock {
    fn now(&self) -> UnixTime {
        UnixTime::from_duration(
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default(),
        )
    }
}

struct TokioSleeper;

impl Sleeper for TokioSleeper {
    fn sleep(&self, duration: Duration) -> r402_core::BoxFuture<'_, ()> {
        Box::pin(tokio::time::sleep(duration))
    }
}

struct FixedEntropy(u8);

impl Entropy for FixedEntropy {
    fn fill(&self, out: &mut [u8]) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        out.fill(self.0);
        Ok(())
    }
}

struct Anvil {
    child: Child,
    url: String,
}

impl Anvil {
    fn start() -> Option<Self> {
        let path =
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".foundry/bin/anvil");
        if !path.exists() {
            return None;
        }
        let pid_offset = u16::try_from(std::process::id() % 50).unwrap_or(0);
        let ordinal = PORT_OFFSET.fetch_add(1, Ordering::Relaxed);
        let port = FIRST_PORT + (pid_offset + ordinal) % (LAST_PORT - FIRST_PORT + 1);
        let child = Command::new(path)
            .args([
                "--host",
                "127.0.0.1",
                "--port",
                &port.to_string(),
                "--chain-id",
                &CHAIN_ID.to_string(),
                "--silent",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        Some(Self {
            child,
            url: format!("http://127.0.0.1:{port}"),
        })
    }
}

impl Drop for Anvil {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn block_on<F: Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime")
        .block_on(future)
}

async fn rpc(url: &str, method: &str, params: Value) -> Value {
    let response: Value = reqwest::Client::new()
        .post(url)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        }))
        .send()
        .await
        .unwrap_or_else(|error| panic!("{method} transport failed: {error}"))
        .json()
        .await
        .unwrap_or_else(|error| panic!("{method} response decode failed: {error}"));
    if let Some(error) = response.get("error") {
        panic!("{method} failed: {error}");
    }
    response.get("result").cloned().unwrap_or(Value::Null)
}

async fn wait_ready(anvil: &Anvil) {
    for _ in 0..100 {
        let client = reqwest::Client::new();
        let ready = client
            .post(&anvil.url)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "eth_chainId",
                "params": [],
            }))
            .send()
            .await
            .is_ok();
        if ready {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("anvil did not become ready");
}

fn artifact(name: &str) -> Vec<u8> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/contracts/artefacts")
        .join(name);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()));
    alloy_primitives::hex::decode(text.trim())
        .unwrap_or_else(|error| panic!("invalid hex in {}: {error}", path.display()))
}

fn selector(signature: &str) -> [u8; 4] {
    keccak256(signature.as_bytes())[..4].try_into().unwrap()
}

fn call_data(signature: &str, encoded_args: &[u8]) -> Vec<u8> {
    let mut out = selector(signature).to_vec();
    out.extend_from_slice(encoded_args);
    out
}

fn create2_address(deployer: Address, salt: B256, initcode: &[u8]) -> Address {
    let init_hash = keccak256(initcode);
    let mut input = Vec::with_capacity(1 + 20 + 32 + 32);
    input.push(0xff);
    input.extend_from_slice(deployer.as_slice());
    input.extend_from_slice(salt.as_slice());
    input.extend_from_slice(init_hash.as_slice());
    Address::from_slice(&keccak256(input)[12..])
}

fn parse_hex_bytes(value: &Value) -> Vec<u8> {
    alloy_primitives::hex::decode(
        value
            .as_str()
            .unwrap_or_else(|| panic!("expected hex string, got {value}"))
            .strip_prefix("0x")
            .unwrap_or_default(),
    )
    .unwrap_or_else(|error| panic!("invalid hex string: {error}"))
}

async fn send_transaction(
    url: &str,
    from: Address,
    to: Option<Address>,
    data: &[u8],
    gas: u64,
) -> B256 {
    let mut tx = json!({
        "from": from.to_string(),
        "data": format!("0x{}", alloy_primitives::hex::encode(data)),
        "gas": format!("0x{gas:x}"),
    });
    if let Some(to) = to {
        tx.as_object_mut()
            .unwrap()
            .insert("to".to_owned(), Value::String(to.to_string()));
    }
    let hash = rpc(url, "eth_sendTransaction", json!([tx])).await;
    hash.as_str()
        .unwrap_or_else(|| panic!("transaction hash missing: {hash}"))
        .parse()
        .unwrap_or_else(|error| panic!("invalid transaction hash: {error}"))
}

async fn receipt(url: &str, hash: B256) -> Value {
    for _ in 0..100 {
        let receipt = rpc(url, "eth_getTransactionReceipt", json!([hash.to_string()])).await;
        if !receipt.is_null() {
            return receipt;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("transaction {hash} was not mined");
}

async fn deploy_creation(url: &str, creation: &[u8]) -> Address {
    let hash = send_transaction(url, DEPLOYER_ACCOUNT, None, creation, 8_000_000).await;
    let receipt = receipt(url, hash).await;
    assert_eq!(receipt.get("status").and_then(Value::as_str), Some("0x1"));
    receipt
        .get("contractAddress")
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("missing contract address: {receipt}"))
        .parse()
        .unwrap_or_else(|error| panic!("invalid contract address: {error}"))
}

async fn code(url: &str, address: Address) -> Vec<u8> {
    let result = rpc(url, "eth_getCode", json!([address.to_string(), "latest"])).await;
    parse_hex_bytes(&result)
}

async fn deploy_canonical(url: &str, name: &str, salt: B256, expected: Address) {
    let initcode = artifact(name);
    let predicted = create2_address(CREATE2_DEPLOYER, salt, &initcode);
    assert_eq!(
        predicted, expected,
        "{name} canonical CREATE2 address mismatch"
    );
    if !code(url, expected).await.is_empty() {
        return;
    }
    let mut input = salt.to_vec();
    input.extend_from_slice(&initcode);
    let hash = send_transaction(
        url,
        DEPLOYER_ACCOUNT,
        Some(CREATE2_DEPLOYER),
        &input,
        8_000_000,
    )
    .await;
    let receipt = receipt(url, hash).await;
    assert_eq!(receipt.get("status").and_then(Value::as_str), Some("0x1"));
    assert!(
        !code(url, expected).await.is_empty(),
        "{name} was not deployed"
    );
}

async fn install_multicall3(url: &str) {
    if !code(url, MULTICALL3).await.is_empty() {
        return;
    }
    let runtime = artifact("Multicall3-runtime.hex");
    rpc(
        url,
        "anvil_setCode",
        json!([
            MULTICALL3.to_string(),
            format!("0x{}", alloy_primitives::hex::encode(runtime)),
        ]),
    )
    .await;
    assert!(!code(url, MULTICALL3).await.is_empty());
}

async fn eth_call_decoded(url: &str, to: Address, data: &[u8]) -> Vec<u8> {
    let result = rpc(
        url,
        "eth_call",
        json!([
            {
                "to": to.to_string(),
                "data": format!("0x{}", alloy_primitives::hex::encode(data)),
            },
            "latest"
        ]),
    )
    .await;
    parse_hex_bytes(&result)
}

async fn balance(url: &str, token: Address, owner: Address) -> U256 {
    let data = call_data("balanceOf(address)", &(owner,).abi_encode_params());
    let output = eth_call_decoded(url, token, &data).await;
    U256::from_be_bytes::<32>(output.try_into().expect("balance word"))
}

struct ChainHarness {
    anvil: Anvil,
    facilitator: ExactEvmFacilitator,
    ledger: MemoryLedger,
    clock: Arc<TokioClock>,
    sleeper: Arc<TokioSleeper>,
    network: Network,
}

impl ChainHarness {
    async fn start() -> Option<Self> {
        let anvil = Anvil::start()?;
        wait_ready(&anvil).await;
        deploy_canonical(&anvil.url, "Permit2.hex", PERMIT2_SALT, PERMIT2).await;
        deploy_canonical(
            &anvil.url,
            "ExactProxy.hex",
            EXACT_SALT,
            EXACT_PERMIT2_PROXY,
        )
        .await;
        install_multicall3(&anvil.url).await;

        let network: Network = format!("eip155:{CHAIN_ID}").parse().unwrap();
        let endpoint = RpcEndpoint::parse(&anvil.url).unwrap();
        let sleeper = Arc::new(TokioSleeper);
        let clock = Arc::new(TokioClock);
        let rpc = Arc::new(
            RpcProvider::new(
                vec![endpoint],
                RpcConfig {
                    timeout: Duration::from_secs(5),
                    retries: 1,
                    backoff_initial: Duration::from_millis(10),
                    backoff_max: Duration::from_millis(50),
                    sleeper: sleeper.clone(),
                    entropy: Arc::new(FixedEntropy(3)),
                },
            )
            .unwrap(),
        );
        let provider: Arc<dyn Provider> = rpc;
        let account = FacilitatorAccount::from_hex(FACILITATOR_KEY).unwrap();
        let fee_policy = FeePolicy {
            max_fee_per_gas: 100_000_000_000,
            max_priority_fee_per_gas: 2_000_000_000,
            legacy: false,
        };
        let submitter: Arc<dyn Submitter> = Arc::new(
            AccountSubmitter::new(vec![account], provider.clone(), fee_policy, &network).unwrap(),
        );
        let facilitator = ExactEvmFacilitator::new(
            network.clone(),
            ChainConfig {
                provider,
                confirmations: 1,
                legacy: false,
                max_fee_per_gas: fee_policy.max_fee_per_gas,
                max_priority_fee_per_gas: fee_policy.max_priority_fee_per_gas,
                gas_cap: 2_000_000,
            },
            submitter,
        )
        .unwrap();
        Some(Self {
            anvil,
            facilitator,
            ledger: MemoryLedger::new(128, clock.clone()),
            clock,
            sleeper,
            network,
        })
    }

    async fn deploy_token(&self) -> Address {
        let mut creation = artifact("TestUSDC.hex");
        creation.extend_from_slice(&("USDC".to_owned(), "2".to_owned()).abi_encode_params());
        deploy_creation(&self.anvil.url, &creation).await
    }

    async fn mint(&self, token: Address, to: Address, amount: U256) {
        let data = call_data("mint(address,uint256)", &(to, amount).abi_encode_params());
        let hash = send_transaction(
            &self.anvil.url,
            DEPLOYER_ACCOUNT,
            Some(token),
            &data,
            200_000,
        )
        .await;
        let receipt = receipt(&self.anvil.url, hash).await;
        assert_eq!(receipt.get("status").and_then(Value::as_str), Some("0x1"));
    }
}

fn requirements(network: &Network, token: Address, amount: u64) -> PaymentRequirements {
    let mut extra = Object::new();
    extra.insert(
        "assetTransferMethod".to_owned(),
        Value::String("eip3009".to_owned()),
    );
    extra.insert("name".to_owned(), Value::String("USDC".to_owned()));
    extra.insert("version".to_owned(), Value::String("2".to_owned()));
    PaymentRequirements {
        scheme: "exact".parse().unwrap(),
        network: network.clone(),
        amount: amount.into(),
        asset: token.to_string(),
        pay_to: PAY_TO.to_string(),
        max_timeout_seconds: 300,
        extra: Some(extra),
    }
}

fn make_request(requirements: &PaymentRequirements, payload: Object) -> PaymentRequest {
    PaymentRequest {
        x402_version: X402Version,
        payment_payload: PaymentPayload {
            x402_version: X402Version,
            resource: None,
            accepted: requirements.clone(),
            payload,
            extensions: None,
        },
        payment_requirements: requirements.clone(),
    }
}

fn assert_transfer_event(
    receipt: &Value,
    token: Address,
    from: Address,
    to: Address,
    amount: U256,
) {
    let topic = keccak256("Transfer(address,address,uint256)".as_bytes());
    let logs = receipt
        .get("logs")
        .and_then(Value::as_array)
        .expect("receipt logs");
    let found = logs.iter().any(|log| {
        let topics = log
            .get("topics")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let data = log
            .get("data")
            .and_then(Value::as_str)
            .and_then(|data| {
                alloy_primitives::hex::decode(data.strip_prefix("0x").unwrap_or(data)).ok()
            })
            .unwrap_or_default();
        topics.len() == 3
            && log
                .get("address")
                .and_then(Value::as_str)
                .and_then(|value| value.parse::<Address>().ok())
                == Some(token)
            && topics[0].as_str().and_then(|v| v.parse::<B256>().ok()) == Some(topic)
            && topics[1]
                .as_str()
                .and_then(|v| v.parse::<B256>().ok())
                .map(|v| Address::from_slice(&v[12..]))
                == Some(from)
            && topics[2]
                .as_str()
                .and_then(|v| v.parse::<B256>().ok())
                .map(|v| Address::from_slice(&v[12..]))
                == Some(to)
            && data.len() == 32
            && U256::from_be_bytes::<32>(data.try_into().unwrap_or([0_u8; 32])) == amount
    });
    assert!(found, "expected Transfer event in {receipt}");
}

fn skipped_or_required() -> bool {
    if std::env::var("R402_REQUIRE_ANVIL").ok().as_deref() == Some("1") {
        panic!("anvil not found on PATH; R402_REQUIRE_ANVIL=1");
    }
    eprintln!("SKIPPED: anvil not found on PATH; chain tests did not run");
    true
}

/// req: SCHEME-EXACT-EVM-012, CORE-128
#[test]
fn eip3009_eoa_happy_path_settles_on_chain() {
    block_on(async {
        let Some(harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        assert_eq!(harness.network.as_str(), format!("eip155:{CHAIN_ID}"));
        assert!(!code(&harness.anvil.url, PERMIT2).await.is_empty());
        assert!(
            !code(&harness.anvil.url, EXACT_PERMIT2_PROXY)
                .await
                .is_empty()
        );
        assert!(!code(&harness.anvil.url, MULTICALL3).await.is_empty());

        let token = harness.deploy_token().await;
        let payer_signer = LocalSigner::from_hex(PAYER_KEY).unwrap();
        let payer = payer_signer.address();
        let amount = U256::from(10_000_u64);
        harness.mint(token, payer, amount).await;
        assert_eq!(balance(&harness.anvil.url, token, payer).await, amount);
        assert_eq!(balance(&harness.anvil.url, token, PAY_TO).await, U256::ZERO);

        let requirements = requirements(&harness.network, token, 10_000);
        let client = ExactEvmClient::new(payer_signer, FixedEntropy(9));
        let payload = client
            .create_payload(
                &requirements,
                &PayloadContext {
                    now: harness.clock.now(),
                    extensions: None,
                },
            )
            .await
            .unwrap()
            .payload;
        let request = make_request(&requirements, payload);
        let deadline = harness.clock.now().saturating_add(Duration::from_secs(20));
        let response = settle(
            &request,
            &harness.facilitator,
            &harness.ledger,
            harness.clock.as_ref(),
            harness.sleeper.as_ref(),
            deadline,
            Backoff {
                initial: Duration::from_millis(50),
                max: Duration::from_millis(200),
            },
        )
        .await
        .unwrap();
        assert!(response.success, "settlement failed: {response:?}");
        assert_eq!(response.payer.as_deref(), Some(payer.to_string().as_str()));
        assert_eq!(balance(&harness.anvil.url, token, payer).await, U256::ZERO);
        assert_eq!(balance(&harness.anvil.url, token, PAY_TO).await, amount);

        let hash: B256 = response.transaction.parse().unwrap();
        let receipt = receipt(&harness.anvil.url, hash).await;
        assert_eq!(receipt.get("status").and_then(Value::as_str), Some("0x1"));
        assert_transfer_event(&receipt, token, payer, PAY_TO, amount);
    });
}

//! End-to-end upto-EVM Permit2 settlement tests against anvil.

#![cfg(all(feature = "facilitator", feature = "client", feature = "local-signer"))]
#![allow(
    unused_crate_dependencies,
    clippy::tests_outside_test_module,
    clippy::unwrap_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::missing_assert_message,
    clippy::assert_is_empty,
    clippy::shadow_unrelated,
    clippy::print_stderr,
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
use std::sync::atomic::{AtomicU16, AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use alloy_primitives::{Address, B256, Bytes, U256, address, b256, keccak256};
use alloy_sol_types::SolValue;
use r402_core::entropy::Entropy;
use r402_core::error::Fault;
use r402_core::ledger::MemoryLedger;
use r402_core::mechanism::{ClientMechanism as _, PayloadContext};
use r402_core::network::Network;
use r402_core::settle::{Backoff, settle};
use r402_core::time::{Clock, Sleeper, UnixTime};
use r402_core::version::X402Version;
use r402_core::wire::{
    Object, PaymentPayload, PaymentRequest, PaymentRequirements, SettleResponse,
};
use r402_evm::client::{LocalSigner, Signer as _};
use r402_evm::eip712::TypedData;
use r402_evm::networks::{PERMIT2, UPTO_ERC3009_PROXY, UPTO_PERMIT2_PROXY};
use r402_evm::provider::Provider;
use r402_evm::rpc::{RpcConfig, RpcProvider};
use r402_evm::submitter::{AccountSubmitter, FacilitatorAccount, FeePolicy, Submitter};
use r402_evm::upto::client::UptoEvmClient;
use r402_evm::upto::verify::UptoEvmFacilitator;
use r402_evm::verify::ChainConfig;
use r402_evm::wire::{
    Eip3009Authorization, TokenPermissions, UptoEip3009Payload, UptoPermit2Authorization,
    UptoPermit2Payload, UptoPermit2Witness, upto_eip3009_nonce_commitment,
};
use r402_transport::{Endpoint as RpcEndpoint, ReqwestTransport};
use serde_json::{Value, json};

const CHAIN_ID: u64 = 31337;
const CREATE2_DEPLOYER: Address = address!("4e59b44847b379578588920cA78FbF26c0B4956C");
const PERMIT2_SALT: B256 =
    b256!("0000000000000000000000000000000000000000d3af2663da51c10215000000");
const UPTO_SALT: B256 = b256!("000000000000000000000000000000000000000000000000b000000001db633d");
const UPTO_ERC3009_SALT: B256 =
    b256!("00000000000000000000000000000000000000000000000080000000107b139b");
const FACILITATOR_KEY: &str = "ac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
const SECOND_FACILITATOR_KEY: &str =
    "7c852118294e51e653712a81e05800f419141751be58f605c371e15141b007a6";
const PAYER_KEY: &str = "59c6995e998f97a5a0044966f0945389dc9e86dae88c7a8412f4603b6b78690d";
const DEPLOYER_ACCOUNT: Address = address!("f39Fd6e51aad88F6F4ce6aB8827279cffFb92266");
const SECOND_FACILITATOR: Address = address!("90F79bf6EB2c4f870365E785982E1f101E93b906");
const PAY_TO: Address = address!("3C44CdDdB6a900fa2b585dd299e03d12FA4293BC");
const FIRST_PORT: u16 = 18450;
const LAST_PORT: u16 = 18499;

static PORT_OFFSET: AtomicU16 = AtomicU16::new(0);

struct ChainClock {
    offset: AtomicU64,
}

impl ChainClock {
    fn new() -> Self {
        Self {
            offset: AtomicU64::new(0),
        }
    }

    fn advance(&self, seconds: u64) {
        self.offset.fetch_add(seconds, Ordering::Relaxed);
    }
}

impl Clock for ChainClock {
    fn now(&self) -> UnixTime {
        UnixTime::from_duration(
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default()
                + Duration::from_secs(self.offset.load(Ordering::Relaxed)),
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
    fn fill(&self, out: &mut [u8]) -> Result<(), Fault> {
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
        let pid_offset = u16::try_from(std::process::id() % 50).unwrap_or(0);
        let ordinal = PORT_OFFSET.fetch_add(1, Ordering::Relaxed);
        let port = FIRST_PORT + (pid_offset + ordinal) % (LAST_PORT - FIRST_PORT + 1);
        let args = [
            "--host".to_owned(),
            "127.0.0.1".to_owned(),
            "--port".to_owned(),
            port.to_string(),
            "--chain-id".to_owned(),
            CHAIN_ID.to_string(),
            "--silent".to_owned(),
        ];
        let spawn = |program: &str| {
            Command::new(program)
                .args(&args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
        };
        let child = spawn("anvil").or_else(|_| {
            let path = PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
                .join(".foundry/bin/anvil");
            spawn(path.as_os_str().to_str().unwrap_or_default())
        });
        let Ok(child) = child else {
            return None;
        };
        Some(Self {
            child,
            url: format!("http://127.0.0.1:{port}"),
        })
    }
}

impl Drop for Anvil {
    fn drop(&mut self) {
        drop(self.child.kill());
        drop(self.child.wait());
    }
}

fn block_on<F: Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime")
        .block_on(future)
}

fn probe_client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("probe client")
}

async fn rpc(url: &str, method: &str, params: Value) -> Value {
    let response: Value = probe_client()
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
    let client = probe_client();
    for _ in 0..600 {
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
    use r402_evm::networks::MULTICALL3;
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

async fn transaction_count(url: &str, account: Address, pending: bool) -> u64 {
    let tag = if pending { "pending" } else { "latest" };
    let value = rpc(
        url,
        "eth_getTransactionCount",
        json!([account.to_string(), tag]),
    )
    .await;
    u64::from_str_radix(value.as_str().unwrap().trim_start_matches("0x"), 16).unwrap()
}

async fn transaction_from(url: &str, hash: B256) -> Address {
    let tx = rpc(url, "eth_getTransactionByHash", json!([hash.to_string()])).await;
    tx.get("from")
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("missing transaction sender: {tx}"))
        .parse()
        .unwrap_or_else(|error| panic!("invalid transaction sender: {error}"))
}

async fn set_automine(url: &str, enabled: bool) {
    rpc(url, "evm_setAutomine", json!([enabled])).await;
}

async fn mine_one(url: &str) {
    rpc(url, "evm_mine", json!([])).await;
}

async fn set_next_block_timestamp(url: &str, timestamp: u64) {
    rpc(url, "evm_setNextBlockTimestamp", json!([timestamp])).await;
}

async fn chain_time(url: &str) -> u64 {
    let block = rpc(url, "eth_getBlockByNumber", json!(["latest", false])).await;
    u64::from_str_radix(
        block
            .get("timestamp")
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("missing block timestamp: {block}"))
            .trim_start_matches("0x"),
        16,
    )
    .unwrap()
}

struct ChainHarness {
    anvil: Anvil,
    facilitator: Arc<UptoEvmFacilitator>,
    ledger: Arc<MemoryLedger>,
    clock: Arc<ChainClock>,
    sleeper: Arc<TokioSleeper>,
    network: Network,
}

impl ChainHarness {
    async fn start() -> Option<Self> {
        Self::start_with_keys(&[FACILITATOR_KEY]).await
    }

    async fn start_with_keys(keys: &[&str]) -> Option<Self> {
        let anvil = Anvil::start()?;
        wait_ready(&anvil).await;
        deploy_canonical(&anvil.url, "Permit2.hex", PERMIT2_SALT, PERMIT2).await;
        deploy_canonical(&anvil.url, "UptoProxy.hex", UPTO_SALT, UPTO_PERMIT2_PROXY).await;
        deploy_canonical(
            &anvil.url,
            "UptoERC3009Proxy.hex",
            UPTO_ERC3009_SALT,
            UPTO_ERC3009_PROXY,
        )
        .await;
        install_multicall3(&anvil.url).await;

        let network: Network = format!("eip155:{CHAIN_ID}").parse().unwrap();
        let endpoint = RpcEndpoint::parse(&anvil.url).unwrap();
        let sleeper = Arc::new(TokioSleeper);
        let clock = Arc::new(ChainClock::new());
        let rpc = Arc::new(
            RpcProvider::new(
                &network,
                vec![endpoint],
                Arc::new(ReqwestTransport::new().unwrap()),
                RpcConfig {
                    timeout: Duration::from_secs(5),
                    retries: 1,
                    backoff_initial: Duration::from_millis(10),
                    backoff_max: Duration::from_millis(50),
                    max_response_bytes: 1024 * 1024,
                    sleeper: sleeper.clone(),
                    entropy: Arc::new(FixedEntropy(3)),
                },
            )
            .unwrap(),
        );
        let provider: Arc<dyn Provider> = rpc;
        let accounts: Vec<FacilitatorAccount> = keys
            .iter()
            .map(|key| FacilitatorAccount::from_hex(key).unwrap())
            .collect();
        let fee_policy = FeePolicy {
            max_fee_per_gas: 100_000_000_000,
            max_priority_fee_per_gas: 2_000_000_000,
            legacy: false,
        };
        let submitter: Arc<dyn Submitter> = Arc::new(
            AccountSubmitter::new(accounts, provider.clone(), fee_policy, &network).unwrap(),
        );
        let facilitator = UptoEvmFacilitator::new(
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
            facilitator: Arc::new(facilitator),
            ledger: Arc::new(MemoryLedger::new(128, clock.clone())),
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

    async fn deploy_permit_token(&self) -> Address {
        let mut creation = artifact("TestUSDCPermit.hex");
        creation.extend_from_slice(&("USDC".to_owned(), "2".to_owned()).abi_encode_params());
        deploy_creation(&self.anvil.url, &creation).await
    }

    fn fresh_provider(&self) -> Arc<dyn Provider> {
        let endpoint = RpcEndpoint::parse(&self.anvil.url).unwrap();
        Arc::new(
            RpcProvider::new(
                &self.network,
                vec![endpoint],
                Arc::new(ReqwestTransport::new().unwrap()),
                RpcConfig {
                    timeout: Duration::from_secs(5),
                    retries: 1,
                    backoff_initial: Duration::from_millis(10),
                    backoff_max: Duration::from_millis(50),
                    max_response_bytes: 1024 * 1024,
                    sleeper: self.sleeper.clone(),
                    entropy: Arc::new(FixedEntropy(3)),
                },
            )
            .unwrap(),
        )
    }

    async fn native_balance(&self, account: Address) -> U256 {
        let result = rpc(
            &self.anvil.url,
            "eth_getBalance",
            json!([account.to_string(), "latest"]),
        )
        .await;
        let text = result.as_str().expect("balance hex");
        U256::from_str_radix(text.trim_start_matches("0x"), 16).expect("balance value")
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

    async fn send_as(&self, from: Address, token: Address, data: &[u8]) {
        let hash = send_transaction(&self.anvil.url, from, Some(token), data, 300_000).await;
        let receipt = receipt(&self.anvil.url, hash).await;
        assert_eq!(receipt.get("status").and_then(Value::as_str), Some("0x1"));
    }

    async fn approve_permit2(&self, token: Address, owner: Address) {
        let approve = call_data(
            "approve(address,uint256)",
            &(PERMIT2, U256::MAX).abi_encode_params(),
        );
        self.send_as(owner, token, &approve).await;
    }

    async fn settle_once(&self, request: &PaymentRequest, deadline_secs: u64) -> SettleResponse {
        settle(
            request,
            None,
            self.facilitator.as_ref(),
            self.ledger.as_ref(),
            self.clock.as_ref(),
            self.sleeper.as_ref(),
            self.clock
                .now()
                .saturating_add(Duration::from_secs(deadline_secs)),
            Backoff {
                initial: Duration::from_millis(50),
                max: Duration::from_millis(200),
            },
        )
        .await
        .unwrap()
    }

    fn reset_ledger(&mut self) {
        self.ledger = Arc::new(MemoryLedger::new(128, self.clock.clone()));
    }
}

fn spawn_settlement(
    harness: &ChainHarness,
    request: PaymentRequest,
    deadline_secs: u64,
) -> tokio::task::JoinHandle<SettleResponse> {
    let facilitator = harness.facilitator.clone();
    let ledger = harness.ledger.clone();
    let clock = harness.clock.clone();
    let sleeper = harness.sleeper.clone();
    tokio::spawn(async move {
        settle(
            &request,
            None,
            facilitator.as_ref(),
            ledger.as_ref(),
            clock.as_ref(),
            sleeper.as_ref(),
            clock
                .now()
                .saturating_add(Duration::from_secs(deadline_secs)),
            Backoff {
                initial: Duration::from_millis(50),
                max: Duration::from_millis(200),
            },
        )
        .await
        .unwrap()
    })
}

fn requirements(
    network: &Network,
    token: Address,
    amount: u64,
    facilitator: Address,
) -> PaymentRequirements {
    let mut extra = Object::new();
    extra.insert(
        "assetTransferMethod".to_owned(),
        Value::String("permit2".to_owned()),
    );
    extra.insert(
        "facilitatorAddress".to_owned(),
        Value::String(facilitator.to_string()),
    );
    extra.insert("name".to_owned(), Value::String("USDC".to_owned()));
    extra.insert("version".to_owned(), Value::String("2".to_owned()));
    PaymentRequirements {
        scheme: "upto".parse().unwrap(),
        network: network.clone(),
        amount: amount.into(),
        asset: token.to_string(),
        pay_to: PAY_TO.to_string(),
        max_timeout_seconds: 300,
        extra: Some(extra),
    }
}

fn make_settle_request(
    accepted: &PaymentRequirements,
    settle_amount: u64,
    payload: Object,
) -> PaymentRequest {
    let mut requirements = accepted.clone();
    requirements.amount = settle_amount.into();
    PaymentRequest {
        x402_version: X402Version,
        payment_payload: PaymentPayload {
            x402_version: X402Version,
            resource: None,
            accepted: accepted.clone(),
            payload,
            extensions: None,
        },
        payment_requirements: requirements,
    }
}

fn requirement_address(text: &str) -> Address {
    text.parse().unwrap()
}

async fn upto_payload_custom(
    signer: &LocalSigner,
    payer: Address,
    requirements: &PaymentRequirements,
    nonce: U256,
    valid_after: U256,
    deadline: U256,
    facilitator: Address,
) -> Object {
    let amount: U256 = requirements.amount.as_str().parse().unwrap();
    let authorization = UptoPermit2Authorization {
        permitted: TokenPermissions {
            token: requirement_address(&requirements.asset),
            amount,
        },
        from: payer,
        spender: UPTO_PERMIT2_PROXY,
        nonce,
        deadline,
        witness: UptoPermit2Witness {
            to: requirement_address(&requirements.pay_to),
            facilitator,
            valid_after,
        },
    };
    let typed = TypedData::upto_permit2(CHAIN_ID, &authorization);
    let signature = signer.sign_typed_data(&typed).await.unwrap();
    let payload = UptoPermit2Payload {
        signature: Bytes::copy_from_slice(&signature),
        permit2_authorization: authorization,
    };
    payload.to_object()
}

async fn upto_payload(
    signer: &LocalSigner,
    payer: Address,
    requirements: &PaymentRequirements,
    nonce: u64,
    facilitator: Address,
    now: UnixTime,
) -> Object {
    upto_payload_custom(
        signer,
        payer,
        requirements,
        U256::from(nonce),
        U256::from(now.as_secs().saturating_sub(600)),
        U256::from(now.as_secs() + requirements.max_timeout_seconds),
        facilitator,
    )
    .await
}

fn decode_upto(payload: &Object) -> UptoPermit2Payload {
    UptoPermit2Payload::decode(payload).unwrap()
}

fn error_code(response: &SettleResponse) -> &str {
    response.error_reason.as_deref().unwrap()
}

async fn assert_rejection(
    harness: &ChainHarness,
    request: &PaymentRequest,
    expected: &str,
) -> SettleResponse {
    let response = harness.settle_once(request, 10).await;
    assert!(!response.success, "unexpected success: {response:?}");
    assert_eq!(error_code(&response), expected, "{response:?}");
    response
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

fn assert_completion_event(receipt: &Value, topic: B256) {
    let found = receipt
        .get("logs")
        .and_then(Value::as_array)
        .expect("receipt logs")
        .iter()
        .any(|log| {
            let topics = log
                .get("topics")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            log.get("address")
                .and_then(Value::as_str)
                .and_then(|value| value.parse::<Address>().ok())
                == Some(UPTO_PERMIT2_PROXY)
                && topics.len() == 1
                && topics[0].as_str().and_then(|v| v.parse::<B256>().ok()) == Some(topic)
        });
    assert!(found, "expected proxy Settled event in {receipt}");
}

fn skipped_or_required() -> bool {
    assert!(
        std::env::var("R402_REQUIRE_ANVIL").ok().as_deref() != Some("1"),
        "anvil not found on PATH; R402_REQUIRE_ANVIL=1"
    );
    eprintln!("SKIPPED: anvil not found on PATH; chain tests did not run");
    true
}

const MAXIMUM: u64 = 10_000;

struct PaidSetup {
    token: Address,
    payer: Address,
    signer: LocalSigner,
}

async fn funded_payer(harness: &ChainHarness, amount: U256) -> PaidSetup {
    let token = harness.deploy_token().await;
    let signer = LocalSigner::from_hex(PAYER_KEY).unwrap();
    let payer = signer.address();
    harness.mint(token, payer, amount).await;
    harness.approve_permit2(token, payer).await;
    PaidSetup {
        token,
        payer,
        signer,
    }
}

struct SettledCharge {
    response: SettleResponse,
    receipt: Value,
}

async fn assert_settled_charge(
    harness: &ChainHarness,
    request: &PaymentRequest,
    token: Address,
    payer: Address,
    amount: U256,
) -> SettledCharge {
    assert_charge_with_topic(
        harness,
        request,
        token,
        payer,
        amount,
        keccak256(b"Settled()"),
    )
    .await
}

async fn assert_charge_with_topic(
    harness: &ChainHarness,
    request: &PaymentRequest,
    token: Address,
    payer: Address,
    amount: U256,
    completion: B256,
) -> SettledCharge {
    let before_payer = balance(&harness.anvil.url, token, payer).await;
    let before_pay_to = balance(&harness.anvil.url, token, PAY_TO).await;
    let response = harness.settle_once(request, 20).await;
    assert!(response.success, "settlement failed: {response:?}");
    assert_eq!(response.payer.as_deref(), Some(payer.to_string().as_str()));
    assert_eq!(response.network, harness.network);
    assert_eq!(response.amount, Some(amount.to_string().parse().unwrap()));
    assert_eq!(
        balance(&harness.anvil.url, token, payer).await,
        before_payer - amount
    );
    assert_eq!(
        balance(&harness.anvil.url, token, PAY_TO).await,
        before_pay_to + amount
    );
    let hash: B256 = response.transaction.parse().unwrap();
    let receipt = receipt(&harness.anvil.url, hash).await;
    assert_eq!(receipt.get("status").and_then(Value::as_str), Some("0x1"));
    assert_transfer_event(&receipt, token, payer, PAY_TO, amount);
    assert_completion_event(&receipt, completion);
    SettledCharge { response, receipt }
}

fn requirements_eip3009(
    network: &Network,
    token: Address,
    amount: u64,
    facilitator: Address,
) -> PaymentRequirements {
    let mut requirements = requirements(network, token, amount, facilitator);
    let extra = requirements.extra.as_mut().expect("requirements extra");
    extra.insert(
        "assetTransferMethod".to_owned(),
        Value::String("eip3009".to_owned()),
    );
    requirements
}

/// A payer funded without any Permit2 approval: EIP-3009 settlement pulls
/// through `receiveWithAuthorization`, so no allowance is ever required.
async fn funded_payer_eip3009(harness: &ChainHarness, amount: U256) -> PaidSetup {
    let token = harness.deploy_token().await;
    let signer = LocalSigner::from_hex(PAYER_KEY).unwrap();
    let payer = signer.address();
    harness.mint(token, payer, amount).await;
    PaidSetup {
        token,
        payer,
        signer,
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "each argument is a distinct signed authorization field"
)]
async fn eip3009_payload_custom(
    signer: &LocalSigner,
    requirements: &PaymentRequirements,
    salt: B256,
    value: U256,
    valid_after: U256,
    valid_before: U256,
    facilitator: Address,
) -> Object {
    let asset = requirement_address(&requirements.asset);
    let pay_to = requirement_address(&requirements.pay_to);
    let nonce = upto_eip3009_nonce_commitment(CHAIN_ID, asset, pay_to, facilitator, salt);
    let authorization = Eip3009Authorization {
        from: signer.address(),
        to: UPTO_ERC3009_PROXY,
        value,
        valid_after,
        valid_before,
        nonce,
    };
    let typed = TypedData::upto_eip3009(
        "USDC".to_owned(),
        "2".to_owned(),
        CHAIN_ID,
        asset,
        &authorization,
    );
    let signature = signer.sign_typed_data(&typed).await.unwrap();
    UptoEip3009Payload {
        signature: Bytes::copy_from_slice(&signature),
        authorization,
        salt,
    }
    .to_object()
}

async fn eip3009_payload(
    signer: &LocalSigner,
    requirements: &PaymentRequirements,
    salt_byte: u8,
    facilitator: Address,
    now: UnixTime,
) -> Object {
    let amount: U256 = requirements.amount.as_str().parse().unwrap();
    eip3009_payload_custom(
        signer,
        requirements,
        B256::with_last_byte(salt_byte),
        amount,
        U256::from(now.as_secs().saturating_sub(600)),
        U256::from(now.as_secs() + requirements.max_timeout_seconds),
        facilitator,
    )
    .await
}

fn assert_eip3009_settled_event(
    receipt: &Value,
    token: Address,
    payer: Address,
    amount: U256,
    refund: U256,
) {
    let topic = keccak256(b"Settled(address,address,address,bytes32,uint256,uint256)");
    let logs = receipt
        .get("logs")
        .and_then(Value::as_array)
        .expect("receipt logs");
    let matching: Vec<&Value> = logs
        .iter()
        .filter(|log| {
            log.get("address")
                .and_then(Value::as_str)
                .and_then(|value| value.parse::<Address>().ok())
                == Some(UPTO_ERC3009_PROXY)
        })
        .collect();
    assert_eq!(
        matching.len(),
        1,
        "exactly one proxy log (the rich Settled) must be emitted: {receipt}"
    );
    let log = matching[0];
    let topics = log
        .get("topics")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let topic_address = |index: usize| {
        topics[index]
            .as_str()
            .and_then(|v| v.parse::<B256>().ok())
            .map(|v| Address::from_slice(&v[12..]))
    };
    assert_eq!(
        topics.len(),
        4,
        "Settled has three indexed fields plus the selector"
    );
    assert_eq!(
        topics[0].as_str().and_then(|v| v.parse::<B256>().ok()),
        Some(topic)
    );
    assert_eq!(topic_address(1), Some(token), "Settled token");
    assert_eq!(topic_address(2), Some(payer), "Settled payer");
    assert_eq!(topic_address(3), Some(PAY_TO), "Settled recipient");
    let data = log
        .get("data")
        .and_then(Value::as_str)
        .and_then(|data| {
            alloy_primitives::hex::decode(data.strip_prefix("0x").unwrap_or(data)).ok()
        })
        .unwrap_or_default();
    assert_eq!(data.len(), 96, "nonce, amount and refund words");
    assert_eq!(
        U256::from_be_bytes::<32>(data[32..64].try_into().unwrap()),
        amount,
        "Settled amount"
    );
    assert_eq!(
        U256::from_be_bytes::<32>(data[64..96].try_into().unwrap()),
        refund,
        "Settled refund"
    );
}

struct Eip3009Charge {
    response: SettleResponse,
    receipt: Value,
}

/// The EIP-3009 exact-movement invariant: the payer loses only the metered
/// charge, the recipient gains exactly it, and the proxy retains nothing.
async fn assert_settled_charge_eip3009(
    harness: &ChainHarness,
    request: &PaymentRequest,
    token: Address,
    payer: Address,
    maximum: U256,
    amount: U256,
) -> Eip3009Charge {
    let before_payer = balance(&harness.anvil.url, token, payer).await;
    let before_pay_to = balance(&harness.anvil.url, token, PAY_TO).await;
    let response = harness.settle_once(request, 20).await;
    assert!(response.success, "settlement failed: {response:?}");
    assert_eq!(response.payer.as_deref(), Some(payer.to_string().as_str()));
    assert_eq!(
        balance(&harness.anvil.url, token, payer).await,
        before_payer - amount,
        "the payer must lose exactly the metered charge, never the signed maximum"
    );
    assert_eq!(
        balance(&harness.anvil.url, token, PAY_TO).await,
        before_pay_to + amount
    );
    assert_eq!(
        balance(&harness.anvil.url, token, UPTO_ERC3009_PROXY).await,
        U256::ZERO,
        "the proxy must not retain tokens"
    );
    let hash: B256 = response.transaction.parse().unwrap();
    let receipt = receipt(&harness.anvil.url, hash).await;
    assert_eq!(receipt.get("status").and_then(Value::as_str), Some("0x1"));
    assert_eq!(
        receipt
            .get("to")
            .and_then(Value::as_str)
            .and_then(|value| value.parse::<Address>().ok()),
        Some(UPTO_ERC3009_PROXY)
    );
    let refund = maximum - amount;
    assert_transfer_event(&receipt, token, payer, UPTO_ERC3009_PROXY, maximum);
    assert_transfer_event(&receipt, token, UPTO_ERC3009_PROXY, PAY_TO, amount);
    if refund != U256::ZERO {
        assert_transfer_event(&receipt, token, UPTO_ERC3009_PROXY, payer, refund);
    }
    assert_eip3009_settled_event(&receipt, token, payer, amount, refund);
    Eip3009Charge { response, receipt }
}

/// req: SCHEME-UPTO-EVM-097, SCHEME-UPTO-EVM-098, SCHEME-UPTO-EVM-116, SCHEME-UPTO-EVM-119, SCHEME-UPTO-EVM-120, SCHEME-UPTO-EVM-121, CORE-128
#[test]
fn upto_permit2_full_charge_settles_on_chain() {
    block_on(async {
        let Some(harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        assert!(!code(&harness.anvil.url, PERMIT2).await.is_empty());
        assert!(
            !code(&harness.anvil.url, UPTO_PERMIT2_PROXY)
                .await
                .is_empty()
        );

        let setup = funded_payer(&harness, U256::from(MAXIMUM)).await;
        let requirements = requirements(&harness.network, setup.token, MAXIMUM, DEPLOYER_ACCOUNT);
        let client = UptoEvmClient::new(LocalSigner::from_hex(PAYER_KEY).unwrap(), FixedEntropy(9));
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
        let decoded = decode_upto(&payload);
        assert_eq!(
            decoded.permit2_authorization.witness.facilitator,
            DEPLOYER_ACCOUNT
        );
        let request = make_settle_request(&requirements, MAXIMUM, payload);
        let charge = assert_settled_charge(
            &harness,
            &request,
            setup.token,
            setup.payer,
            U256::from(MAXIMUM),
        )
        .await;
        let hash: B256 = charge.response.transaction.parse().unwrap();
        assert_eq!(
            transaction_from(&harness.anvil.url, hash).await,
            DEPLOYER_ACCOUNT,
            "the settlement must be sent from the witness-named facilitator account"
        );
        assert_eq!(
            charge
                .receipt
                .get("to")
                .and_then(Value::as_str)
                .and_then(|value| value.parse::<Address>().ok()),
            Some(UPTO_PERMIT2_PROXY)
        );
    });
}

/// req: SCHEME-UPTO-EVM-097, SCHEME-UPTO-EVM-098, SCHEME-UPTO-EVM-116, SCHEME-UPTO-EVM-119, SCHEME-UPTO-EVM-120, SCHEME-UPTO-EVM-121, SCHEME-UPTO-EVM-141, CORE-128
#[test]
fn upto_permit2_partial_charge_moves_exact_amounts() {
    block_on(async {
        let Some(harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        let setup = funded_payer(&harness, U256::from(MAXIMUM)).await;
        let requirements = requirements(&harness.network, setup.token, MAXIMUM, DEPLOYER_ACCOUNT);
        let payload = upto_payload(
            &setup.signer,
            setup.payer,
            &requirements,
            21,
            DEPLOYER_ACCOUNT,
            harness.clock.now(),
        )
        .await;
        let partial = 7_000_u64;
        let request = make_settle_request(&requirements, partial, payload);
        assert_settled_charge(
            &harness,
            &request,
            setup.token,
            setup.payer,
            U256::from(partial),
        )
        .await;
    });
}

/// req: SCHEME-UPTO-003, SCHEME-UPTO-004, SCHEME-UPTO-EVM-090, SCHEME-UPTO-EVM-101, SCHEME-UPTO-EVM-102, SCHEME-UPTO-EVM-116, SCHEME-UPTO-EVM-119, SCHEME-UPTO-EVM-120, SCHEME-UPTO-EVM-121, SCHEME-UPTO-EVM-132, SCHEME-UPTO-EVM-133, CORE-128
#[test]
fn upto_zero_charge_sends_nothing_then_the_same_authorization_settles_nonzero_exactly_once() {
    block_on(async {
        let Some(mut harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        let setup = funded_payer(&harness, U256::from(MAXIMUM * 2)).await;
        let requirements = requirements(&harness.network, setup.token, MAXIMUM, DEPLOYER_ACCOUNT);
        let payload = upto_payload(
            &setup.signer,
            setup.payer,
            &requirements,
            22,
            DEPLOYER_ACCOUNT,
            harness.clock.now(),
        )
        .await;

        let before_nonce = transaction_count(&harness.anvil.url, DEPLOYER_ACCOUNT, false).await;
        let before_payer = balance(&harness.anvil.url, setup.token, setup.payer).await;
        let zero = make_settle_request(&requirements, 0, payload.clone());
        let response = harness.settle_once(&zero, 10).await;
        assert!(response.success, "zero charge failed: {response:?}");
        assert!(
            response.transaction.is_empty(),
            "a zero charge must not send a transaction: {response:?}"
        );
        assert_eq!(response.network, harness.network);
        assert_eq!(response.amount, Some("0".parse().unwrap()));
        assert_eq!(
            transaction_count(&harness.anvil.url, DEPLOYER_ACCOUNT, false).await,
            before_nonce,
            "a zero charge must not consume a facilitator nonce"
        );
        assert_eq!(
            balance(&harness.anvil.url, setup.token, setup.payer).await,
            before_payer,
            "a zero charge must not move funds"
        );

        let partial = 6_000_u64;
        let charge_request = make_settle_request(&requirements, partial, payload.clone());
        let charge = assert_settled_charge(
            &harness,
            &charge_request,
            setup.token,
            setup.payer,
            U256::from(partial),
        )
        .await;
        assert!(!charge.response.transaction.is_empty());
        assert_eq!(
            transaction_count(&harness.anvil.url, DEPLOYER_ACCOUNT, false).await,
            before_nonce + 1,
            "the nonzero charge must send exactly one transaction"
        );

        harness.reset_ledger();
        let replay = make_settle_request(&requirements, partial, payload);
        let nonce_before_replay =
            transaction_count(&harness.anvil.url, DEPLOYER_ACCOUNT, false).await;
        assert_rejection(&harness, &replay, "permit2_invalid_nonce").await;
        assert_eq!(
            transaction_count(&harness.anvil.url, DEPLOYER_ACCOUNT, false).await,
            nonce_before_replay,
            "the consumed authorization must never settle a second time"
        );
    });
}

/// req: SCHEME-UPTO-012, SCHEME-UPTO-013, SCHEME-UPTO-020, SCHEME-UPTO-EVM-089, SCHEME-UPTO-EVM-096, SCHEME-UPTO-EVM-122
#[test]
fn upto_amount_above_the_signed_maximum_is_rejected_before_any_send() {
    block_on(async {
        let Some(harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        let setup = funded_payer(&harness, U256::from(MAXIMUM * 2)).await;
        let requirements = requirements(&harness.network, setup.token, MAXIMUM, DEPLOYER_ACCOUNT);
        let payload = upto_payload(
            &setup.signer,
            setup.payer,
            &requirements,
            23,
            DEPLOYER_ACCOUNT,
            harness.clock.now(),
        )
        .await;
        let before = transaction_count(&harness.anvil.url, DEPLOYER_ACCOUNT, false).await;
        let request = make_settle_request(&requirements, MAXIMUM + 1, payload);
        assert_rejection(
            &harness,
            &request,
            "invalid_upto_evm_payload_settlement_exceeds_amount",
        )
        .await;
        assert_eq!(
            transaction_count(&harness.anvil.url, DEPLOYER_ACCOUNT, false).await,
            before,
            "an above-maximum charge must be rejected before anything is sent"
        );
    });
}

/// req: SCHEME-UPTO-EVM-071, SCHEME-UPTO-EVM-072, SCHEME-UPTO-EVM-073
#[test]
fn upto_witness_facilitator_outside_the_pool_is_rejected_before_any_send() {
    block_on(async {
        let Some(harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        let setup = funded_payer(&harness, U256::from(MAXIMUM)).await;
        let requirements = requirements(&harness.network, setup.token, MAXIMUM, DEPLOYER_ACCOUNT);
        let outsider: Address = "0x00000000000000000000000000000000000000CC"
            .parse()
            .unwrap();
        let payload = upto_payload(
            &setup.signer,
            setup.payer,
            &requirements,
            24,
            outsider,
            harness.clock.now(),
        )
        .await;
        let before = transaction_count(&harness.anvil.url, DEPLOYER_ACCOUNT, false).await;
        let request = make_settle_request(&requirements, MAXIMUM, payload);
        assert_rejection(&harness, &request, "upto_facilitator_mismatch").await;
        assert_eq!(
            transaction_count(&harness.anvil.url, DEPLOYER_ACCOUNT, false).await,
            before
        );
    });
}

/// req: SCHEME-UPTO-003, SCHEME-UPTO-004, SCHEME-UPTO-EVM-132, SCHEME-UPTO-EVM-133
#[test]
fn upto_reused_nonce_is_rejected_once_the_bitmap_bit_is_set() {
    block_on(async {
        let Some(mut harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        let setup = funded_payer(&harness, U256::from(MAXIMUM)).await;
        let requirements = requirements(&harness.network, setup.token, MAXIMUM, DEPLOYER_ACCOUNT);
        let payload = upto_payload(
            &setup.signer,
            setup.payer,
            &requirements,
            25,
            DEPLOYER_ACCOUNT,
            harness.clock.now(),
        )
        .await;
        let request = make_settle_request(&requirements, MAXIMUM, payload.clone());
        assert_settled_charge(
            &harness,
            &request,
            setup.token,
            setup.payer,
            U256::from(MAXIMUM),
        )
        .await;

        harness.reset_ledger();
        harness
            .mint(setup.token, setup.payer, U256::from(MAXIMUM))
            .await;
        let replay = make_settle_request(&requirements, MAXIMUM, payload);
        assert_rejection(&harness, &replay, "permit2_invalid_nonce").await;
    });
}

/// req: SCHEME-UPTO-007, SCHEME-UPTO-EVM-083, SCHEME-UPTO-EVM-084, SCHEME-UPTO-EVM-134
#[test]
fn upto_expired_deadline_is_rejected() {
    block_on(async {
        let Some(harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        let setup = funded_payer(&harness, U256::from(MAXIMUM)).await;
        let requirements = requirements(&harness.network, setup.token, MAXIMUM, DEPLOYER_ACCOUNT);
        let now = harness.clock.now();
        let payload = upto_payload_custom(
            &setup.signer,
            setup.payer,
            &requirements,
            U256::from(26_u64),
            U256::from(now.as_secs().saturating_sub(600)),
            U256::from(now.as_secs() + 1),
            DEPLOYER_ACCOUNT,
        )
        .await;
        harness.clock.advance(5);
        let request = make_settle_request(&requirements, MAXIMUM, payload);
        assert_rejection(&harness, &request, "permit2_deadline_expired").await;
    });
}

/// req: SCHEME-UPTO-023, SCHEME-UPTO-EVM-149, SCHEME-UPTO-EVM-150, SCHEME-UPTO-EVM-152, CORE-128
#[test]
fn upto_front_run_balance_transfer_makes_mined_settlement_revert() {
    block_on(async {
        let Some(harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        let setup = funded_payer(&harness, U256::from(MAXIMUM)).await;
        let requirements = requirements(&harness.network, setup.token, MAXIMUM, DEPLOYER_ACCOUNT);
        let payload = upto_payload(
            &setup.signer,
            setup.payer,
            &requirements,
            27,
            DEPLOYER_ACCOUNT,
            harness.clock.now(),
        )
        .await;
        let request = make_settle_request(&requirements, MAXIMUM, payload);
        set_automine(&harness.anvil.url, false).await;
        let handle = spawn_settlement(&harness, request, 10);
        tokio::time::sleep(Duration::from_millis(300)).await;
        let transfer = call_data(
            "transfer(address,uint256)",
            &(DEPLOYER_ACCOUNT, U256::from(MAXIMUM)).abi_encode_params(),
        );
        let tx = json!({
            "from": setup.payer.to_string(),
            "to": setup.token.to_string(),
            "data": format!("0x{}", alloy_primitives::hex::encode(transfer)),
            "gas": "0x30000",
            "maxFeePerGas": "0x4a817c800",
            "maxPriorityFeePerGas": "0x2540be400",
        });
        rpc(&harness.anvil.url, "eth_sendTransaction", json!([tx])).await;
        mine_one(&harness.anvil.url).await;
        let response = handle.await.unwrap();
        assert!(!response.success, "unexpected success: {response:?}");
        assert_eq!(error_code(&response), "invalid_transaction_state");
        let hash: B256 = response.transaction.parse().unwrap();
        let receipt = receipt(&harness.anvil.url, hash).await;
        assert_eq!(receipt.get("status").and_then(Value::as_str), Some("0x0"));
    });
}

/// req: CORE-128
#[test]
fn upto_delayed_receipt_is_pending_then_reconciled_without_second_transaction() {
    block_on(async {
        let Some(harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        let setup = funded_payer(&harness, U256::from(MAXIMUM)).await;
        let requirements = requirements(&harness.network, setup.token, MAXIMUM, DEPLOYER_ACCOUNT);
        let payload = upto_payload(
            &setup.signer,
            setup.payer,
            &requirements,
            28,
            DEPLOYER_ACCOUNT,
            harness.clock.now(),
        )
        .await;
        let partial = 7_500_u64;
        let request = make_settle_request(&requirements, partial, payload);
        let initial_payer = balance(&harness.anvil.url, setup.token, setup.payer).await;
        let initial_pay_to = balance(&harness.anvil.url, setup.token, PAY_TO).await;
        set_automine(&harness.anvil.url, false).await;
        let before = transaction_count(&harness.anvil.url, DEPLOYER_ACCOUNT, true).await;
        let handle = spawn_settlement(&harness, request.clone(), 1);
        tokio::time::sleep(Duration::from_millis(300)).await;
        let pending = handle.await.unwrap();
        assert!(!pending.success, "unexpected success: {pending:?}");
        assert_eq!(error_code(&pending), "settlement_pending");
        assert!(!pending.transaction.is_empty());
        mine_one(&harness.anvil.url).await;

        let before_payer = balance(&harness.anvil.url, setup.token, setup.payer).await;
        let before_pay_to = balance(&harness.anvil.url, setup.token, PAY_TO).await;
        assert_eq!(
            before_payer,
            initial_payer - U256::from(partial),
            "the mined settlement must have moved exactly the partial amount"
        );
        assert_eq!(before_pay_to, initial_pay_to + U256::from(partial));
        let reconciled = harness.settle_once(&request, 10).await;
        assert!(reconciled.success, "reconciliation failed: {reconciled:?}");
        assert_eq!(reconciled.transaction, pending.transaction);
        assert_eq!(
            transaction_count(&harness.anvil.url, DEPLOYER_ACCOUNT, true).await,
            before + 1
        );
        assert_eq!(
            balance(&harness.anvil.url, setup.token, setup.payer).await,
            before_payer,
            "reconciliation must not move funds a second time"
        );
        assert_eq!(
            balance(&harness.anvil.url, setup.token, PAY_TO).await,
            before_pay_to
        );
    });
}

/// req: SCHEME-UPTO-EVM-071, SCHEME-UPTO-EVM-072, SCHEME-UPTO-EVM-097, CORE-128
#[test]
fn upto_two_account_pool_sends_each_settlement_from_the_witness_named_account() {
    block_on(async {
        let Some(harness) =
            ChainHarness::start_with_keys(&[FACILITATOR_KEY, SECOND_FACILITATOR_KEY]).await
        else {
            skipped_or_required();
            return;
        };
        assert_eq!(
            FacilitatorAccount::from_hex(SECOND_FACILITATOR_KEY)
                .unwrap()
                .address(),
            SECOND_FACILITATOR,
            "the second pool key must match the expected anvil account"
        );
        let setup = funded_payer(&harness, U256::from(MAXIMUM * 2)).await;

        for (nonce, facilitator) in [(31_u64, DEPLOYER_ACCOUNT), (32_u64, SECOND_FACILITATOR)] {
            let requirements = requirements(&harness.network, setup.token, MAXIMUM, facilitator);
            let payload = upto_payload(
                &setup.signer,
                setup.payer,
                &requirements,
                nonce,
                facilitator,
                harness.clock.now(),
            )
            .await;
            let partial = 4_000_u64;
            let request = make_settle_request(&requirements, partial, payload);
            let charge = assert_settled_charge(
                &harness,
                &request,
                setup.token,
                setup.payer,
                U256::from(partial),
            )
            .await;
            let hash: B256 = charge.response.transaction.parse().unwrap();
            assert_eq!(
                transaction_from(&harness.anvil.url, hash).await,
                facilitator,
                "the settlement must be sent from exactly the witness-named account"
            );
        }
    });
}

/// req: SCHEME-UPTO-EVM-042, SCHEME-UPTO-EVM-043, SCHEME-UPTO-EVM-044, SCHEME-UPTO-EVM-047, SCHEME-UPTO-EVM-050, SCHEME-UPTO-EVM-053, SCHEME-UPTO-EVM-116, SCHEME-UPTO-EVM-119, SCHEME-UPTO-EVM-120, SCHEME-UPTO-EVM-121, SCHEME-UPTO-EVM-142, SCHEME-UPTO-EVM-143, SCHEME-UPTO-EVM-156, CORE-128
#[test]
fn upto_eip3009_full_charge_settles_on_chain() {
    block_on(async {
        let Some(harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        assert!(
            !code(&harness.anvil.url, UPTO_ERC3009_PROXY)
                .await
                .is_empty()
        );

        let setup = funded_payer_eip3009(&harness, U256::from(MAXIMUM)).await;
        let requirements =
            requirements_eip3009(&harness.network, setup.token, MAXIMUM, DEPLOYER_ACCOUNT);
        let client = UptoEvmClient::new(LocalSigner::from_hex(PAYER_KEY).unwrap(), FixedEntropy(9));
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
        let decoded = UptoEip3009Payload::decode(&payload).unwrap();
        assert_eq!(decoded.authorization.to, UPTO_ERC3009_PROXY);
        assert_eq!(
            decoded.authorization.nonce,
            upto_eip3009_nonce_commitment(
                CHAIN_ID,
                setup.token,
                PAY_TO,
                DEPLOYER_ACCOUNT,
                decoded.salt,
            ),
            "the client must commit the nonce to this payment's fields"
        );
        let request = make_settle_request(&requirements, MAXIMUM, payload);
        let charge = assert_settled_charge_eip3009(
            &harness,
            &request,
            setup.token,
            setup.payer,
            U256::from(MAXIMUM),
            U256::from(MAXIMUM),
        )
        .await;
        let hash: B256 = charge.response.transaction.parse().unwrap();
        assert_eq!(
            transaction_from(&harness.anvil.url, hash).await,
            DEPLOYER_ACCOUNT,
            "the settlement must be sent from the facilitator account committed through the nonce"
        );
        // A full charge never emits the refund leg.
        let proxy = UPTO_ERC3009_PROXY.to_string();
        let refund_leg = charge
            .receipt
            .get("logs")
            .and_then(Value::as_array)
            .expect("receipt logs")
            .iter()
            .any(|log| {
                log.get("address").and_then(Value::as_str) != Some(proxy.as_str())
                    && log
                        .get("topics")
                        .and_then(Value::as_array)
                        .and_then(|topics| topics.get(2))
                        .and_then(Value::as_str)
                        .and_then(|v| v.parse::<B256>().ok())
                        .map(|v| Address::from_slice(&v[12..]))
                        == Some(setup.payer)
                    && log
                        .get("topics")
                        .and_then(Value::as_array)
                        .and_then(|topics| topics.first())
                        .and_then(Value::as_str)
                        .and_then(|v| v.parse::<B256>().ok())
                        == Some(keccak256("Transfer(address,address,uint256)".as_bytes()))
            });
        assert!(!refund_leg, "a full charge must not emit a refund leg");
    });
}

/// req: SCHEME-UPTO-EVM-042, SCHEME-UPTO-EVM-044, SCHEME-UPTO-EVM-050, SCHEME-UPTO-EVM-053, SCHEME-UPTO-EVM-138, SCHEME-UPTO-EVM-144, SCHEME-UPTO-EVM-156, CORE-128
#[test]
fn upto_eip3009_partial_charge_moves_exact_amounts() {
    block_on(async {
        let Some(harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        let setup = funded_payer_eip3009(&harness, U256::from(MAXIMUM)).await;
        let requirements =
            requirements_eip3009(&harness.network, setup.token, MAXIMUM, DEPLOYER_ACCOUNT);
        let payload = eip3009_payload(
            &setup.signer,
            &requirements,
            21,
            DEPLOYER_ACCOUNT,
            harness.clock.now(),
        )
        .await;
        let partial = 4_000_u64;
        let request = make_settle_request(&requirements, partial, payload);
        assert_settled_charge_eip3009(
            &harness,
            &request,
            setup.token,
            setup.payer,
            U256::from(MAXIMUM),
            U256::from(partial),
        )
        .await;
    });
}

/// req: SCHEME-UPTO-003, SCHEME-UPTO-004, SCHEME-UPTO-EVM-041, SCHEME-UPTO-EVM-116, SCHEME-UPTO-EVM-119, SCHEME-UPTO-EVM-120, SCHEME-UPTO-EVM-121, SCHEME-UPTO-EVM-135, CORE-128
#[test]
fn upto_eip3009_zero_charge_sends_nothing_then_the_same_authorization_settles_nonzero_exactly_once()
{
    block_on(async {
        let Some(mut harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        let setup = funded_payer_eip3009(&harness, U256::from(MAXIMUM * 2)).await;
        let requirements =
            requirements_eip3009(&harness.network, setup.token, MAXIMUM, DEPLOYER_ACCOUNT);
        let payload = eip3009_payload(
            &setup.signer,
            &requirements,
            22,
            DEPLOYER_ACCOUNT,
            harness.clock.now(),
        )
        .await;

        let before_nonce = transaction_count(&harness.anvil.url, DEPLOYER_ACCOUNT, false).await;
        let before_payer = balance(&harness.anvil.url, setup.token, setup.payer).await;
        let zero = make_settle_request(&requirements, 0, payload.clone());
        let response = harness.settle_once(&zero, 10).await;
        assert!(response.success, "zero charge failed: {response:?}");
        assert!(
            response.transaction.is_empty(),
            "a zero charge must not send a transaction: {response:?}"
        );
        assert_eq!(response.amount, Some("0".parse().unwrap()));
        assert_eq!(
            transaction_count(&harness.anvil.url, DEPLOYER_ACCOUNT, false).await,
            before_nonce,
            "a zero charge must not consume a facilitator nonce"
        );
        assert_eq!(
            balance(&harness.anvil.url, setup.token, setup.payer).await,
            before_payer,
            "a zero charge must not move funds"
        );

        // The authorization survives the zero charge: the same payload now
        // settles nonzero exactly once.
        let partial = 6_000_u64;
        let charge_request = make_settle_request(&requirements, partial, payload.clone());
        let charge = assert_settled_charge_eip3009(
            &harness,
            &charge_request,
            setup.token,
            setup.payer,
            U256::from(MAXIMUM),
            U256::from(partial),
        )
        .await;
        assert!(!charge.response.transaction.is_empty());
        assert_eq!(
            transaction_count(&harness.anvil.url, DEPLOYER_ACCOUNT, false).await,
            before_nonce + 1,
            "the nonzero charge must send exactly one transaction"
        );

        harness.reset_ledger();
        harness
            .mint(setup.token, setup.payer, U256::from(MAXIMUM))
            .await;
        let replay = make_settle_request(&requirements, partial, payload);
        let nonce_before_replay =
            transaction_count(&harness.anvil.url, DEPLOYER_ACCOUNT, false).await;
        assert_rejection(&harness, &replay, "invalid_exact_evm_nonce_already_used").await;
        assert_eq!(
            transaction_count(&harness.anvil.url, DEPLOYER_ACCOUNT, false).await,
            nonce_before_replay,
            "the consumed authorization must never settle a second time"
        );
    });
}

/// req: SCHEME-UPTO-EVM-036, SCHEME-UPTO-EVM-037, SCHEME-UPTO-EVM-038
#[test]
fn upto_eip3009_amount_above_the_signed_maximum_is_rejected_before_any_send() {
    block_on(async {
        let Some(harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        let setup = funded_payer_eip3009(&harness, U256::from(MAXIMUM * 2)).await;
        let requirements =
            requirements_eip3009(&harness.network, setup.token, MAXIMUM, DEPLOYER_ACCOUNT);
        let payload = eip3009_payload(
            &setup.signer,
            &requirements,
            23,
            DEPLOYER_ACCOUNT,
            harness.clock.now(),
        )
        .await;
        let before = transaction_count(&harness.anvil.url, DEPLOYER_ACCOUNT, false).await;
        let request = make_settle_request(&requirements, MAXIMUM + 1, payload);
        assert_rejection(
            &harness,
            &request,
            "invalid_upto_evm_payload_settlement_exceeds_amount",
        )
        .await;
        assert_eq!(
            transaction_count(&harness.anvil.url, DEPLOYER_ACCOUNT, false).await,
            before,
            "an above-maximum charge must be rejected before anything is sent"
        );
    });
}

/// req: SCHEME-UPTO-EVM-023, SCHEME-UPTO-EVM-024, SCHEME-UPTO-EVM-025, SCHEME-UPTO-EVM-142
#[test]
fn upto_eip3009_facilitator_outside_the_pool_is_rejected_before_any_send() {
    block_on(async {
        let Some(harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        let setup = funded_payer_eip3009(&harness, U256::from(MAXIMUM)).await;
        let requirements =
            requirements_eip3009(&harness.network, setup.token, MAXIMUM, SECOND_FACILITATOR);
        let payload = eip3009_payload(
            &setup.signer,
            &requirements,
            24,
            SECOND_FACILITATOR,
            harness.clock.now(),
        )
        .await;
        let before = transaction_count(&harness.anvil.url, DEPLOYER_ACCOUNT, false).await;
        let request = make_settle_request(&requirements, MAXIMUM, payload);
        assert_rejection(
            &harness,
            &request,
            "invalid_upto_evm_eip3009_facilitator_mismatch",
        )
        .await;
        assert_eq!(
            transaction_count(&harness.anvil.url, DEPLOYER_ACCOUNT, false).await,
            before,
            "a foreign facilitator commitment must be rejected before anything is sent"
        );
    });
}

/// req: SCHEME-UPTO-003, SCHEME-UPTO-004, SCHEME-UPTO-EVM-030, SCHEME-UPTO-EVM-132
#[test]
fn upto_eip3009_reused_nonce_is_rejected_once_the_authorization_is_consumed() {
    block_on(async {
        let Some(mut harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        let setup = funded_payer_eip3009(&harness, U256::from(MAXIMUM)).await;
        let requirements =
            requirements_eip3009(&harness.network, setup.token, MAXIMUM, DEPLOYER_ACCOUNT);
        let payload = eip3009_payload(
            &setup.signer,
            &requirements,
            26,
            DEPLOYER_ACCOUNT,
            harness.clock.now(),
        )
        .await;
        let request = make_settle_request(&requirements, MAXIMUM, payload.clone());
        assert_settled_charge_eip3009(
            &harness,
            &request,
            setup.token,
            setup.payer,
            U256::from(MAXIMUM),
            U256::from(MAXIMUM),
        )
        .await;

        harness.reset_ledger();
        harness
            .mint(setup.token, setup.payer, U256::from(MAXIMUM))
            .await;
        let replay = make_settle_request(&requirements, MAXIMUM, payload);
        let before = transaction_count(&harness.anvil.url, DEPLOYER_ACCOUNT, false).await;
        assert_rejection(&harness, &replay, "invalid_exact_evm_nonce_already_used").await;
        assert_eq!(
            transaction_count(&harness.anvil.url, DEPLOYER_ACCOUNT, false).await,
            before,
            "a consumed authorization must be rejected before anything is sent"
        );
    });
}

/// req: SCHEME-UPTO-EVM-030, SCHEME-UPTO-EVM-031
#[test]
fn upto_eip3009_expired_valid_before_is_rejected() {
    block_on(async {
        let Some(harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        let setup = funded_payer_eip3009(&harness, U256::from(MAXIMUM)).await;
        let requirements =
            requirements_eip3009(&harness.network, setup.token, MAXIMUM, DEPLOYER_ACCOUNT);
        let now = harness.clock.now();
        let payload = eip3009_payload_custom(
            &setup.signer,
            &requirements,
            B256::with_last_byte(26),
            U256::from(MAXIMUM),
            U256::from(now.as_secs().saturating_sub(600)),
            U256::from(now.as_secs() + 1),
            DEPLOYER_ACCOUNT,
        )
        .await;
        harness.clock.advance(5);
        let request = make_settle_request(&requirements, MAXIMUM, payload);
        assert_rejection(
            &harness,
            &request,
            "invalid_exact_evm_payload_authorization_valid_before",
        )
        .await;
    });
}

/// req: SCHEME-UPTO-EVM-030, SCHEME-UPTO-EVM-031
#[test]
fn upto_eip3009_not_yet_valid_is_rejected() {
    block_on(async {
        let Some(harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        let setup = funded_payer_eip3009(&harness, U256::from(MAXIMUM)).await;
        let requirements =
            requirements_eip3009(&harness.network, setup.token, MAXIMUM, DEPLOYER_ACCOUNT);
        let now = harness.clock.now();
        let payload = eip3009_payload_custom(
            &setup.signer,
            &requirements,
            B256::with_last_byte(27),
            U256::from(MAXIMUM),
            U256::from(now.as_secs() + 120),
            U256::from(now.as_secs() + 600),
            DEPLOYER_ACCOUNT,
        )
        .await;
        let request = make_settle_request(&requirements, MAXIMUM, payload);
        assert_rejection(
            &harness,
            &request,
            "invalid_exact_evm_payload_authorization_valid_after",
        )
        .await;
    });
}

/// req: SCHEME-UPTO-EVM-007, SCHEME-UPTO-EVM-030, SCHEME-UPTO-EVM-031, SCHEME-UPTO-EVM-054, SCHEME-UPTO-EVM-147
#[test]
fn upto_eip3009_exclusive_bounds_are_enforced_on_chain() {
    block_on(async {
        let Some(harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        let token = harness.deploy_token().await;
        let signer = LocalSigner::from_hex(PAYER_KEY).unwrap();
        let payer = signer.address();
        harness.mint(token, payer, U256::from(MAXIMUM * 4)).await;

        // The token itself enforces exclusivity, and this is the evidence:
        // authorizations received at exactly validAfter or validBefore revert
        // on chain, while one second inside either bound succeeds. The signer
        // authorizes receipt by the harness-controlled deployer account so the
        // caller check `msg.sender == to` passes.
        let start = chain_time(&harness.anvil.url).await;
        let valid_after = start + 1_000;
        let valid_before = start + 2_000;
        let signer = &signer;
        let sign_case = |case: u8, valid_after: u64, valid_before: u64| async move {
            let authorization = Eip3009Authorization {
                from: payer,
                to: DEPLOYER_ACCOUNT,
                value: U256::from(1_000_u64),
                valid_after: U256::from(valid_after),
                valid_before: U256::from(valid_before),
                nonce: B256::with_last_byte(case),
            };
            let typed = TypedData::upto_eip3009(
                "USDC".to_owned(),
                "2".to_owned(),
                CHAIN_ID,
                token,
                &authorization,
            );
            let signature = signer.sign_typed_data(&typed).await.unwrap();
            (authorization, Bytes::copy_from_slice(&signature))
        };
        let encode_receive = |authorization: &Eip3009Authorization, signature: &[u8]| {
            let args = (
                authorization.from,
                authorization.to,
                authorization.value,
                authorization.valid_after,
                authorization.valid_before,
                authorization.nonce,
                Bytes::copy_from_slice(signature),
            );
            call_data(
                "receiveWithAuthorization(address,address,uint256,uint256,uint256,bytes32,bytes)",
                &args.abi_encode_params(),
            )
        };

        // One second after validAfter: valid.
        let (auth, signature) = sign_case(0xa1, valid_after, valid_before).await;
        set_next_block_timestamp(&harness.anvil.url, valid_after + 1).await;
        let data = encode_receive(&auth, &signature);
        let hash = send_transaction(
            &harness.anvil.url,
            DEPLOYER_ACCOUNT,
            Some(token),
            &data,
            300_000,
        )
        .await;
        let mined = receipt(&harness.anvil.url, hash).await;
        assert_eq!(
            mined.get("status").and_then(Value::as_str),
            Some("0x1"),
            "validAfter + 1 must be valid on chain: {mined}"
        );

        // Exactly at validAfter: not yet valid.
        let (auth, signature) = sign_case(0xa2, valid_after + 2, valid_before).await;
        set_next_block_timestamp(&harness.anvil.url, valid_after + 2).await;
        let data = encode_receive(&auth, &signature);
        let hash = send_transaction(
            &harness.anvil.url,
            DEPLOYER_ACCOUNT,
            Some(token),
            &data,
            300_000,
        )
        .await;
        let mined = receipt(&harness.anvil.url, hash).await;
        assert_eq!(
            mined.get("status").and_then(Value::as_str),
            Some("0x0"),
            "at validAfter itself the token must revert: {mined}"
        );

        // One second before validBefore: valid.
        let (auth, signature) = sign_case(0xa3, valid_after, valid_before).await;
        set_next_block_timestamp(&harness.anvil.url, valid_before - 1).await;
        let data = encode_receive(&auth, &signature);
        let hash = send_transaction(
            &harness.anvil.url,
            DEPLOYER_ACCOUNT,
            Some(token),
            &data,
            300_000,
        )
        .await;
        let mined = receipt(&harness.anvil.url, hash).await;
        assert_eq!(
            mined.get("status").and_then(Value::as_str),
            Some("0x1"),
            "validBefore - 1 must be valid on chain: {mined}"
        );

        // A caller other than the authorization's `to` is rejected: the
        // supported-token caller check the proxy relies on.
        let (auth, signature) = sign_case(0xa5, valid_after, valid_before).await;
        set_next_block_timestamp(&harness.anvil.url, valid_before - 1).await;
        let data = encode_receive(&auth, &signature);
        let hash = send_transaction(&harness.anvil.url, PAY_TO, Some(token), &data, 300_000).await;
        let mined = receipt(&harness.anvil.url, hash).await;
        assert_eq!(
            mined.get("status").and_then(Value::as_str),
            Some("0x0"),
            "a receiveWithAuthorization caller other than `to` must revert: {mined}"
        );

        // Exactly at validBefore: expired.
        let (auth, signature) = sign_case(0xa4, valid_after, valid_before).await;
        set_next_block_timestamp(&harness.anvil.url, valid_before).await;
        let data = encode_receive(&auth, &signature);
        let hash = send_transaction(
            &harness.anvil.url,
            DEPLOYER_ACCOUNT,
            Some(token),
            &data,
            300_000,
        )
        .await;
        let mined = receipt(&harness.anvil.url, hash).await;
        assert_eq!(
            mined.get("status").and_then(Value::as_str),
            Some("0x0"),
            "at validBefore itself the token must revert: {mined}"
        );
    });
}

/// req: SCHEME-UPTO-EVM-047, SCHEME-UPTO-EVM-048, SCHEME-UPTO-EVM-149, SCHEME-UPTO-EVM-150, SCHEME-UPTO-EVM-152, SCHEME-UPTO-EVM-160, CORE-128
#[test]
fn upto_eip3009_front_run_balance_transfer_makes_mined_settlement_revert() {
    block_on(async {
        let Some(harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        let setup = funded_payer_eip3009(&harness, U256::from(MAXIMUM)).await;
        let requirements =
            requirements_eip3009(&harness.network, setup.token, MAXIMUM, DEPLOYER_ACCOUNT);
        let payload = eip3009_payload(
            &setup.signer,
            &requirements,
            28,
            DEPLOYER_ACCOUNT,
            harness.clock.now(),
        )
        .await;
        let request = make_settle_request(&requirements, MAXIMUM, payload);
        set_automine(&harness.anvil.url, false).await;
        let handle = spawn_settlement(&harness, request, 10);
        tokio::time::sleep(Duration::from_millis(300)).await;
        let transfer = call_data(
            "transfer(address,uint256)",
            &(DEPLOYER_ACCOUNT, U256::from(MAXIMUM)).abi_encode_params(),
        );
        let tx = json!({
            "from": setup.payer.to_string(),
            "to": setup.token.to_string(),
            "data": format!("0x{}", alloy_primitives::hex::encode(transfer)),
            "gas": "0x30000",
            "maxFeePerGas": "0x4a817c800",
            "maxPriorityFeePerGas": "0x2540be400",
        });
        rpc(&harness.anvil.url, "eth_sendTransaction", json!([tx])).await;
        mine_one(&harness.anvil.url).await;
        let response = handle.await.unwrap();
        assert!(!response.success, "unexpected success: {response:?}");
        assert_eq!(error_code(&response), "invalid_transaction_state");
        let hash: B256 = response.transaction.parse().unwrap();
        let mined = receipt(&harness.anvil.url, hash).await;
        assert_eq!(mined.get("status").and_then(Value::as_str), Some("0x0"));
    });
}

/// req: CORE-128
#[test]
fn upto_eip3009_delayed_receipt_is_pending_then_reconciled_without_second_transaction() {
    block_on(async {
        let Some(harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        let setup = funded_payer_eip3009(&harness, U256::from(MAXIMUM)).await;
        let requirements =
            requirements_eip3009(&harness.network, setup.token, MAXIMUM, DEPLOYER_ACCOUNT);
        let payload = eip3009_payload(
            &setup.signer,
            &requirements,
            29,
            DEPLOYER_ACCOUNT,
            harness.clock.now(),
        )
        .await;
        let partial = 7_500_u64;
        let request = make_settle_request(&requirements, partial, payload);
        let initial_payer = balance(&harness.anvil.url, setup.token, setup.payer).await;
        set_automine(&harness.anvil.url, false).await;
        let before = transaction_count(&harness.anvil.url, DEPLOYER_ACCOUNT, true).await;
        let handle = spawn_settlement(&harness, request.clone(), 1);
        tokio::time::sleep(Duration::from_millis(300)).await;
        let pending = handle.await.unwrap();
        assert!(!pending.success, "unexpected success: {pending:?}");
        assert_eq!(error_code(&pending), "settlement_pending");
        assert!(!pending.transaction.is_empty());
        mine_one(&harness.anvil.url).await;

        let before_payer = balance(&harness.anvil.url, setup.token, setup.payer).await;
        assert_eq!(
            before_payer,
            initial_payer - U256::from(partial),
            "the mined settlement must have moved exactly the partial amount"
        );
        let reconciled = harness.settle_once(&request, 10).await;
        assert!(reconciled.success, "reconciliation failed: {reconciled:?}");
        assert_eq!(reconciled.transaction, pending.transaction);
        assert_eq!(
            transaction_count(&harness.anvil.url, DEPLOYER_ACCOUNT, true).await,
            before + 1
        );
        assert_eq!(
            balance(&harness.anvil.url, setup.token, setup.payer).await,
            before_payer,
            "reconciliation must not move funds a second time"
        );
    });
}

/// req: SCHEME-UPTO-EVM-142, SCHEME-UPTO-EVM-143, CORE-128
#[test]
fn upto_eip3009_two_account_pool_sends_each_settlement_from_the_committed_account() {
    block_on(async {
        let Some(harness) =
            ChainHarness::start_with_keys(&[FACILITATOR_KEY, SECOND_FACILITATOR_KEY]).await
        else {
            skipped_or_required();
            return;
        };
        let setup = funded_payer_eip3009(&harness, U256::from(MAXIMUM * 2)).await;

        for (salt, facilitator) in [(31_u8, DEPLOYER_ACCOUNT), (32_u8, SECOND_FACILITATOR)] {
            let requirements =
                requirements_eip3009(&harness.network, setup.token, MAXIMUM, facilitator);
            let payload = eip3009_payload(
                &setup.signer,
                &requirements,
                salt,
                facilitator,
                harness.clock.now(),
            )
            .await;
            let partial = 4_000_u64;
            let request = make_settle_request(&requirements, partial, payload);
            let charge = assert_settled_charge_eip3009(
                &harness,
                &request,
                setup.token,
                setup.payer,
                U256::from(MAXIMUM),
                U256::from(partial),
            )
            .await;
            let hash: B256 = charge.response.transaction.parse().unwrap();
            assert_eq!(
                transaction_from(&harness.anvil.url, hash).await,
                facilitator,
                "the settlement must be sent from exactly the committed facilitator account"
            );
        }
    });
}

// -- eip2612GasSponsoring chain tests --

/// A payer key anvil never funds: zero native gas for the whole test.
const GASLESS_KEY: [u8; 32] = [88_u8; 32];

fn server_declaration() -> r402_core::wire::Extensions {
    let mut outer = Object::new();
    outer.insert(
        "eip2612GasSponsoring".to_owned(),
        r402_extensions::eip2612_gas::declaration(),
    );
    r402_core::wire::Extensions(outer)
}

fn request_with_extensions(
    mut request: PaymentRequest,
    extensions: r402_core::wire::Extensions,
) -> PaymentRequest {
    request.payment_payload.extensions = Some(extensions);
    request
}

/// req: SCHEME-UPTO-EVM-060, SCHEME-UPTO-EVM-061, SCHEME-UPTO-EVM-100, CORE-128
#[test]
fn upto_permit2_eip2612_gasless_partial_charge_settles_on_chain() {
    block_on(async {
        let Some(harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        let token = harness.deploy_permit_token().await;
        let signer = LocalSigner::from_bytes(GASLESS_KEY).unwrap();
        let payer = signer.address();
        harness.mint(token, payer, U256::from(MAXIMUM)).await;
        assert_eq!(harness.native_balance(payer).await, U256::ZERO);

        let requirements = requirements(&harness.network, token, MAXIMUM, DEPLOYER_ACCOUNT);
        let server = server_declaration();
        let client = UptoEvmClient::new(signer, FixedEntropy(9))
            .with_eip2612_gas_sponsoring(harness.fresh_provider());
        let output = client
            .create_payload(
                &requirements,
                &PayloadContext {
                    now: harness.clock.now(),
                    extensions: Some(&server),
                },
            )
            .await
            .unwrap();
        let overlay = output
            .extensions
            .expect("client produced the permit overlay");
        let merged = r402_core::extension::merge(&server, &overlay, &[]);

        // Charge half the signed maximum: the permit covers the maximum,
        // the settlement moves only the actual amount.
        let actual = MAXIMUM / 2;
        let request = request_with_extensions(
            make_settle_request(&requirements, actual, output.payload),
            merged,
        );
        let charge = assert_charge_with_topic(
            &harness,
            &request,
            token,
            payer,
            U256::from(actual),
            keccak256(b"SettledWithPermit()"),
        )
        .await;
        assert_eq!(harness.native_balance(payer).await, U256::ZERO);
        let hash: B256 = charge.response.transaction.parse().unwrap();
        assert_eq!(
            transaction_from(&harness.anvil.url, hash).await,
            DEPLOYER_ACCOUNT,
            "settlement sent from the witness-named facilitator account"
        );
        // The settlement calldata is the atomic settleWithPermit.
        let tx = rpc(
            &harness.anvil.url,
            "eth_getTransactionByHash",
            json!([charge.response.transaction]),
        )
        .await;
        let input = tx
            .get("input")
            .and_then(Value::as_str)
            .expect("transaction input")
            .to_owned();
        let with_permit = selector(
            "settleWithPermit((uint256,uint256,bytes32,bytes32,uint8),((address,uint256),uint256,uint256),uint256,address,(address,address,uint256),bytes)",
        );
        assert!(
            input.starts_with(&format!("0x{}", alloy_primitives::hex::encode(with_permit))),
            "settlement calldata is upto settleWithPermit: {input}"
        );
    });
}

/// req: EXT-EIP2612GAS-004
#[test]
fn upto_permit2_eip2612_wrong_signer_rejected_despite_allowance() {
    block_on(async {
        let Some(harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        let token = harness.deploy_permit_token().await;
        let correct_signer = LocalSigner::from_hex(PAYER_KEY).unwrap();
        let payer = correct_signer.address();
        harness.mint(token, payer, U256::from(MAXIMUM)).await;
        harness.approve_permit2(token, payer).await;

        let requirements = requirements(&harness.network, token, MAXIMUM, DEPLOYER_ACCOUNT);
        let payload = upto_payload(
            &correct_signer,
            payer,
            &requirements,
            41,
            DEPLOYER_ACCOUNT,
            harness.clock.now(),
        )
        .await;

        let now = harness.clock.now();
        let deadline = now.as_secs() + requirements.max_timeout_seconds;
        let message = r402_evm::eip712::Eip2612PermitMessage {
            owner: payer,
            spender: PERMIT2,
            value: U256::from(MAXIMUM),
            nonce: U256::ZERO,
            deadline: U256::from(deadline),
        };
        let typed =
            TypedData::eip2612_permit("USDC".to_owned(), "2".to_owned(), CHAIN_ID, token, &message);
        let wrong_signer = LocalSigner::from_bytes(GASLESS_KEY).unwrap();
        let signature = wrong_signer.sign_typed_data(&typed).await.unwrap();
        let info = serde_json::json!({
            "from": payer.to_string(),
            "asset": token.to_string(),
            "spender": PERMIT2.to_string(),
            "amount": MAXIMUM.to_string(),
            "nonce": "0",
            "deadline": deadline.to_string(),
            "signature": format!("0x{}", alloy_primitives::hex::encode(signature)),
            "version": "1"
        });
        let server = server_declaration();
        let mut overlay = Object::new();
        overlay.insert(
            "eip2612GasSponsoring".to_owned(),
            serde_json::json!({"info": info}),
        );
        let merged =
            r402_core::extension::merge(&server, &r402_core::wire::Extensions(overlay), &[]);
        let request =
            request_with_extensions(make_settle_request(&requirements, MAXIMUM, payload), merged);
        let response = harness.settle_once(&request, 10).await;
        assert!(!response.success, "unexpected success: {response:?}");
        assert_eq!(error_code(&response), "invalid_payload", "{response:?}");
        assert_eq!(
            response.error_message.as_deref(),
            Some("eip2612 permit signature does not recover to from"),
            "{response:?}"
        );
        assert_eq!(balance(&harness.anvil.url, token, PAY_TO).await, U256::ZERO);
    });
}

/// req: EXT-EIP2612GAS-003
#[test]
fn upto_permit2_eip2612_non_permit_asset_rejected() {
    block_on(async {
        let Some(harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        // Plain TestUSDC has DOMAIN_SEPARATOR but no nonces(): exactly the
        // non-IERC20Permit shape the piecewise probe exists to catch.
        let token = harness.deploy_token().await;
        let payer = DEPLOYER_ACCOUNT;
        harness.mint(token, payer, U256::from(MAXIMUM)).await;

        let requirements = requirements(&harness.network, token, MAXIMUM, DEPLOYER_ACCOUNT);
        let signer = LocalSigner::from_hex(FACILITATOR_KEY).unwrap();
        let payload = upto_payload(
            &signer,
            payer,
            &requirements,
            42,
            DEPLOYER_ACCOUNT,
            harness.clock.now(),
        )
        .await;

        let now = harness.clock.now();
        let deadline = now.as_secs() + requirements.max_timeout_seconds;
        let message = r402_evm::eip712::Eip2612PermitMessage {
            owner: payer,
            spender: PERMIT2,
            value: U256::from(MAXIMUM),
            nonce: U256::ZERO,
            deadline: U256::from(deadline),
        };
        let typed =
            TypedData::eip2612_permit("USDC".to_owned(), "2".to_owned(), CHAIN_ID, token, &message);
        let signature = signer.sign_typed_data(&typed).await.unwrap();
        let info = serde_json::json!({
            "from": payer.to_string(),
            "asset": token.to_string(),
            "spender": PERMIT2.to_string(),
            "amount": MAXIMUM.to_string(),
            "nonce": "0",
            "deadline": deadline.to_string(),
            "signature": format!("0x{}", alloy_primitives::hex::encode(signature)),
            "version": "1"
        });
        let server = server_declaration();
        let mut overlay = Object::new();
        overlay.insert(
            "eip2612GasSponsoring".to_owned(),
            serde_json::json!({"info": info}),
        );
        let merged =
            r402_core::extension::merge(&server, &r402_core::wire::Extensions(overlay), &[]);
        let request =
            request_with_extensions(make_settle_request(&requirements, MAXIMUM, payload), merged);
        let response = harness.settle_once(&request, 10).await;
        assert!(!response.success, "unexpected success: {response:?}");
        assert_eq!(error_code(&response), "invalid_payload", "{response:?}");
        assert_eq!(
            response.error_message.as_deref(),
            Some("asset does not implement IERC20Permit"),
            "{response:?}"
        );
        assert_eq!(balance(&harness.anvil.url, token, PAY_TO).await, U256::ZERO);
    });
}

/// Builds a client-signed permit payload and merged extensions, for the
/// pure-validation rejection chain tests.
async fn upto_gasless_parts(
    harness: &ChainHarness,
    requirements: &PaymentRequirements,
) -> (Object, r402_core::wire::Extensions) {
    let signer = LocalSigner::from_bytes(GASLESS_KEY).unwrap();
    let server = server_declaration();
    let client = UptoEvmClient::new(signer, FixedEntropy(9))
        .with_eip2612_gas_sponsoring(harness.fresh_provider());
    let output = client
        .create_payload(
            requirements,
            &PayloadContext {
                now: harness.clock.now(),
                extensions: Some(&server),
            },
        )
        .await
        .unwrap();
    let overlay = output
        .extensions
        .expect("client produced the permit overlay");
    let merged = r402_core::extension::merge(&server, &overlay, &[]);
    (output.payload, merged)
}

/// Mutates one string field of the client-built permit info.
fn upto_mutate_permit_info(
    extensions: r402_core::wire::Extensions,
    key: &str,
    value: String,
) -> r402_core::wire::Extensions {
    let mut outer = extensions.0;
    let entry = outer
        .get_mut("eip2612GasSponsoring")
        .and_then(Value::as_object_mut)
        .expect("extension entry");
    let info = entry
        .get_mut("info")
        .and_then(Value::as_object_mut)
        .expect("info object");
    info.insert(key.to_owned(), Value::String(value));
    r402_core::wire::Extensions(outer)
}

/// req: EXT-EIP2612GAS-002
#[test]
fn upto_permit2_eip2612_amount_mismatch_rejected() {
    block_on(async {
        let Some(harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        let token = harness.deploy_permit_token().await;
        let payer = LocalSigner::from_bytes(GASLESS_KEY).unwrap().address();
        harness.mint(token, payer, U256::from(MAXIMUM)).await;
        let requirements = requirements(&harness.network, token, MAXIMUM, DEPLOYER_ACCOUNT);
        let (payload, extensions) = upto_gasless_parts(&harness, &requirements).await;
        let mutated = upto_mutate_permit_info(extensions, "amount", (MAXIMUM + 1).to_string());
        let request = request_with_extensions(
            make_settle_request(&requirements, MAXIMUM, payload),
            mutated,
        );
        let response = harness.settle_once(&request, 10).await;
        assert!(!response.success, "unexpected success: {response:?}");
        assert_eq!(
            error_code(&response),
            "permit2_2612_amount_mismatch",
            "{response:?}"
        );
        assert_eq!(balance(&harness.anvil.url, token, PAY_TO).await, U256::ZERO);
    });
}

/// req: EXT-EIP2612GAS-002
#[test]
fn upto_permit2_eip2612_deadline_inside_margin_rejected() {
    block_on(async {
        let Some(harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        let token = harness.deploy_permit_token().await;
        let payer = LocalSigner::from_bytes(GASLESS_KEY).unwrap().address();
        harness.mint(token, payer, U256::from(MAXIMUM)).await;
        let requirements = requirements(&harness.network, token, MAXIMUM, DEPLOYER_ACCOUNT);
        let (payload, extensions) = upto_gasless_parts(&harness, &requirements).await;
        let inside_margin = (harness.clock.now().as_secs() + 2).to_string();
        let mutated = upto_mutate_permit_info(extensions, "deadline", inside_margin);
        let request = request_with_extensions(
            make_settle_request(&requirements, MAXIMUM, payload),
            mutated,
        );
        let response = harness.settle_once(&request, 10).await;
        assert!(!response.success, "unexpected success: {response:?}");
        assert_eq!(
            error_code(&response),
            "eip2612_deadline_expired",
            "{response:?}"
        );
        assert_eq!(balance(&harness.anvil.url, token, PAY_TO).await, U256::ZERO);
    });
}

/// req: EXT-EIP2612GAS-002
#[test]
fn upto_permit2_eip2612_spender_not_permit2_rejected() {
    block_on(async {
        let Some(harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        let token = harness.deploy_permit_token().await;
        let payer = LocalSigner::from_bytes(GASLESS_KEY).unwrap().address();
        harness.mint(token, payer, U256::from(MAXIMUM)).await;
        let requirements = requirements(&harness.network, token, MAXIMUM, DEPLOYER_ACCOUNT);
        let (payload, extensions) = upto_gasless_parts(&harness, &requirements).await;
        let mutated = upto_mutate_permit_info(extensions, "spender", DEPLOYER_ACCOUNT.to_string());
        let request = request_with_extensions(
            make_settle_request(&requirements, MAXIMUM, payload),
            mutated,
        );
        let response = harness.settle_once(&request, 10).await;
        assert!(!response.success, "unexpected success: {response:?}");
        assert_eq!(
            error_code(&response),
            "eip2612_spender_not_permit2",
            "{response:?}"
        );
        assert_eq!(balance(&harness.anvil.url, token, PAY_TO).await, U256::ZERO);
    });
}

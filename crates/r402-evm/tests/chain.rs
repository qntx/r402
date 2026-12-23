//! End-to-end exact-EVM settlement tests against anvil.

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
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use alloy_primitives::{Address, B256, Bytes, U256, address, b256, keccak256};
use alloy_sol_types::SolValue;
use r402_core::entropy::Entropy;
use r402_core::error::{Fault, Rejection};
use r402_core::ledger::MemoryLedger;
use r402_core::mechanism::{ClientMechanism as _, PayloadContext};
use r402_core::network::Network;
use r402_core::settle::{Backoff, settle};
use r402_core::settlement::{
    ClaimantKey, Observation, Prepare, Prepared, SettleContext, Settlement, SettlementKey,
};
use r402_core::time::{Clock, Sleeper, UnixTime};
use r402_core::version::X402Version;
use r402_core::wire::{
    Object, PaymentPayload, PaymentRequest, PaymentRequirements, SettleResponse,
};
use r402_evm::client::{ExactEvmClient, LocalSigner, Signer as _};
use r402_evm::eip712::TypedData;
use r402_evm::error::ExactEvmError;
use r402_evm::networks::{ERC6492_MAGIC, EXACT_PERMIT2_PROXY, MULTICALL3, PERMIT2};
use r402_evm::provider::Provider;
use r402_evm::rpc::{RpcConfig, RpcProvider};
use r402_evm::submitter::{AccountSubmitter, FacilitatorAccount, FeePolicy, Submitter};
use r402_evm::verify::{ChainConfig, ExactEvmFacilitator};
use r402_evm::wire::{
    AssetTransferMethod, Eip3009Authorization, ExactEvmPayload, Permit2Authorization,
    Permit2Witness, TokenPermissions,
};
use r402_transport::{Endpoint as RpcEndpoint, ReqwestTransport};
use serde_json::{Value, json};

const CHAIN_ID: u64 = 31337;
const CREATE2_DEPLOYER: Address = address!("4e59b44847b379578588920cA78FbF26c0B4956C");
const PERMIT2_SALT: B256 =
    b256!("0000000000000000000000000000000000000000d3af2663da51c10215000000");
const EXACT_SALT: B256 = b256!("0000000000000000000000000000000000000000000000003000000007263b0e");
const FACILITATOR_KEY: &str = "ac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
const PAYER_KEY: &str = "59c6995e998f97a5a0044966f0945389dc9e86dae88c7a8412f4603b6b78690d";
const DEPLOYER_ACCOUNT: Address = address!("f39Fd6e51aad88F6F4ce6aB8827279cffFb92266");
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

struct HangingSubmit {
    inner: Arc<ExactEvmFacilitator>,
    entered: AtomicBool,
}

impl Settlement for HangingSubmit {
    fn key(&self, request: &PaymentRequest) -> Result<SettlementKey, Rejection> {
        self.inner.key(request)
    }

    fn valid_until(&self, request: &PaymentRequest) -> Result<UnixTime, Rejection> {
        self.inner.valid_until(request)
    }

    fn prepare<'a>(
        &'a self,
        request: &'a PaymentRequest,
        ctx: &'a SettleContext,
    ) -> r402_core::BoxFuture<'a, Result<Result<Prepare, Rejection>, Fault>> {
        self.inner.prepare(request, ctx)
    }

    fn submit<'a>(
        &'a self,
        prepared: &'a Prepared,
        ctx: &'a SettleContext,
    ) -> r402_core::BoxFuture<'a, Result<Result<(), Rejection>, Fault>> {
        let _ = (prepared, ctx);
        self.entered.store(true, Ordering::Relaxed);
        Box::pin(std::future::pending())
    }

    fn observe<'a>(
        &'a self,
        tx: &'a r402_core::settlement::Broadcast,
        request: &'a PaymentRequest,
        ctx: &'a SettleContext,
    ) -> r402_core::BoxFuture<'a, Result<Observation, Fault>> {
        self.inner.observe(tx, request, ctx)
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

async fn eth_call_reverts(url: &str, to: Address, data: &[u8]) -> bool {
    let response: Value = probe_client()
        .post(url)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "eth_call",
            "params": [{
                "to": to.to_string(),
                "data": format!("0x{}", alloy_primitives::hex::encode(data)),
            }, "latest"],
        }))
        .send()
        .await
        .expect("eth_call transport")
        .json()
        .await
        .expect("eth_call response");
    response.get("error").is_some()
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
    facilitator: Arc<ExactEvmFacilitator>,
    ledger: Arc<MemoryLedger>,
    clock: Arc<ChainClock>,
    sleeper: Arc<TokioSleeper>,
    network: Network,
}

impl ChainHarness {
    async fn start() -> Option<Self> {
        Self::start_with_factories(Vec::new()).await
    }

    async fn start_with_factories(factories: Vec<Address>) -> Option<Self> {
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
        let account = FacilitatorAccount::from_hex(FACILITATOR_KEY).unwrap();
        let fee_policy = FeePolicy {
            max_fee_per_gas: 100_000_000_000,
            max_priority_fee_per_gas: 2_000_000_000,
            legacy: false,
        };
        let submitter: Arc<dyn Submitter> = Arc::new(
            AccountSubmitter::new(vec![account], provider.clone(), fee_policy, &network).unwrap(),
        );
        let mut facilitator = ExactEvmFacilitator::new(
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
        for factory in factories {
            facilitator = facilitator.with_eip6492_factory(factory);
        }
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

    async fn allowance(&self, token: Address, owner: Address, spender: Address) -> U256 {
        let data = call_data(
            "allowance(address,address)",
            &(owner, spender).abi_encode_params(),
        );
        let output = eth_call_decoded(&self.anvil.url, token, &data).await;
        U256::from_be_bytes::<32>(output.try_into().expect("allowance word"))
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

    async fn deploy_factory(&self) -> Address {
        deploy_creation(&self.anvil.url, &artifact("TestWalletFactory.hex")).await
    }

    async fn deploy_wallet(&self, owner: Address) -> Address {
        let mut creation = artifact("TestWallet.hex");
        creation.extend_from_slice(&(owner,).abi_encode_params());
        deploy_creation(&self.anvil.url, &creation).await
    }

    async fn predict_wallet(&self, factory: Address, owner: Address, salt: B256) -> Address {
        let data = call_data(
            "predict(address,bytes32)",
            &(owner, salt).abi_encode_params(),
        );
        let output = eth_call_decoded(&self.anvil.url, factory, &data).await;
        Address::from_slice(&output[12..32])
    }

    async fn execute_wallet(&self, wallet: Address, target: Address, data: &[u8]) {
        let execute = call_data(
            "execute(address,bytes)",
            &(target, Bytes::copy_from_slice(data)).abi_encode_params(),
        );
        let hash = send_transaction(
            &self.anvil.url,
            DEPLOYER_ACCOUNT,
            Some(wallet),
            &execute,
            500_000,
        )
        .await;
        let receipt = receipt(&self.anvil.url, hash).await;
        assert_eq!(receipt.get("status").and_then(Value::as_str), Some("0x1"));
    }

    async fn send_token_transaction(&self, token: Address, data: &[u8]) {
        let hash = send_transaction(
            &self.anvil.url,
            DEPLOYER_ACCOUNT,
            Some(token),
            data,
            300_000,
        )
        .await;
        let receipt = receipt(&self.anvil.url, hash).await;
        assert_eq!(receipt.get("status").and_then(Value::as_str), Some("0x1"));
    }

    async fn settle_once(&self, request: &PaymentRequest, deadline_secs: u64) -> SettleResponse {
        self.settle_with_claimant(request, None, deadline_secs)
            .await
    }

    async fn settle_with_claimant(
        &self,
        request: &PaymentRequest,
        claimant: Option<&ClaimantKey>,
        deadline_secs: u64,
    ) -> SettleResponse {
        settle(
            request,
            claimant,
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

fn permit2_requirements(network: &Network, token: Address, amount: u64) -> PaymentRequirements {
    let mut requirements = requirements(network, token, amount);
    requirements.extra.as_mut().unwrap().insert(
        "assetTransferMethod".to_owned(),
        Value::String("permit2".to_owned()),
    );
    requirements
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

fn requirement_address(text: &str) -> Address {
    text.parse().unwrap()
}

fn requirement_amount(requirements: &PaymentRequirements) -> U256 {
    requirements.amount.as_str().parse().unwrap()
}

fn extra_string<'a>(requirements: &'a PaymentRequirements, key: &str) -> &'a str {
    requirements
        .extra
        .as_ref()
        .and_then(|extra| extra.get(key))
        .and_then(Value::as_str)
        .unwrap()
}

async fn eip3009_payload_custom(
    signer: &LocalSigner,
    payer: Address,
    requirements: &PaymentRequirements,
    entropy_byte: u8,
    valid_after: U256,
    valid_before: U256,
    domain_version: &str,
) -> Object {
    let authorization = Eip3009Authorization {
        from: payer,
        to: requirement_address(&requirements.pay_to),
        value: requirement_amount(requirements),
        valid_after,
        valid_before,
        nonce: B256::from([entropy_byte; 32]),
    };
    let typed = TypedData::eip3009(
        extra_string(requirements, "name").to_owned(),
        domain_version.to_owned(),
        CHAIN_ID,
        requirement_address(&requirements.asset),
        &authorization,
    );
    let signature = signer.sign_typed_data(&typed).await.unwrap();
    let payload = r402_evm::wire::Eip3009Payload {
        signature: Bytes::copy_from_slice(&signature),
        authorization,
    };
    ExactEvmPayload::Eip3009(payload).to_object()
}

async fn eip3009_payload(
    signer: &LocalSigner,
    payer: Address,
    requirements: &PaymentRequirements,
    entropy_byte: u8,
    now: UnixTime,
) -> Object {
    eip3009_payload_custom(
        signer,
        payer,
        requirements,
        entropy_byte,
        U256::from(now.as_secs().saturating_sub(600)),
        U256::from(now.as_secs() + requirements.max_timeout_seconds),
        extra_string(requirements, "version"),
    )
    .await
}

async fn permit2_payload_custom(
    signer: &LocalSigner,
    payer: Address,
    requirements: &PaymentRequirements,
    nonce: u64,
    valid_after: U256,
    deadline: U256,
) -> Object {
    let authorization = Permit2Authorization {
        permitted: TokenPermissions {
            token: requirement_address(&requirements.asset),
            amount: requirement_amount(requirements),
        },
        from: payer,
        spender: EXACT_PERMIT2_PROXY,
        nonce: U256::from(nonce),
        deadline,
        witness: Permit2Witness {
            to: requirement_address(&requirements.pay_to),
            valid_after,
        },
    };
    let typed = TypedData::permit2(CHAIN_ID, &authorization);
    let signature = signer.sign_typed_data(&typed).await.unwrap();
    let payload = r402_evm::wire::Permit2Payload {
        signature: Bytes::copy_from_slice(&signature),
        permit2_authorization: authorization,
    };
    ExactEvmPayload::Permit2(payload).to_object()
}

async fn permit2_payload(
    signer: &LocalSigner,
    payer: Address,
    requirements: &PaymentRequirements,
    nonce: u64,
    now: UnixTime,
) -> Object {
    permit2_payload_custom(
        signer,
        payer,
        requirements,
        nonce,
        U256::from(now.as_secs().saturating_sub(600)),
        U256::from(now.as_secs() + requirements.max_timeout_seconds),
    )
    .await
}

fn decode_payload(payload: &Object, method: AssetTransferMethod) -> ExactEvmPayload {
    ExactEvmPayload::decode(payload, method).unwrap()
}

fn wallet_deploy_calldata(owner: Address, salt: B256) -> Vec<u8> {
    call_data(
        "deploy(address,bytes32)",
        &(owner, salt).abi_encode_params(),
    )
}

fn wrap_erc6492(factory: Address, factory_calldata: Vec<u8>, inner: Bytes) -> Bytes {
    let mut encoded = (factory, Bytes::from(factory_calldata), inner).abi_encode_params();
    encoded.extend_from_slice(ERC6492_MAGIC.as_slice());
    Bytes::from(encoded)
}

fn replace_signature(payload: &Object, method: AssetTransferMethod, signature: Bytes) -> Object {
    match decode_payload(payload, method) {
        ExactEvmPayload::Eip3009(mut payload) => {
            payload.signature = signature;
            ExactEvmPayload::Eip3009(payload).to_object()
        }
        ExactEvmPayload::Permit2(mut payload) => {
            payload.signature = signature;
            ExactEvmPayload::Permit2(payload).to_object()
        }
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

async fn set_automine(url: &str, enabled: bool) {
    rpc(url, "evm_setAutomine", json!([enabled])).await;
}

async fn mine_one(url: &str) {
    rpc(url, "evm_mine", json!([])).await;
}

async fn increase_time(url: &str, seconds: u64) {
    rpc(url, "evm_increaseTime", json!([seconds])).await;
}

async fn transaction(url: &str, hash: &str) -> Value {
    rpc(url, "eth_getTransactionByHash", json!([hash])).await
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

async fn transaction_nonce(url: &str, hash: B256) -> u64 {
    let tx = rpc(url, "eth_getTransactionByHash", json!([hash.to_string()])).await;
    let nonce = tx.get("nonce").and_then(Value::as_str).unwrap();
    u64::from_str_radix(nonce.trim_start_matches("0x"), 16).unwrap()
}

async fn assert_settled_transfer(
    harness: &ChainHarness,
    request: &PaymentRequest,
    token: Address,
    payer: Address,
    amount: U256,
) -> SettleResponse {
    assert_settled_transfer_claimant(harness, request, None, token, payer, amount).await
}

async fn assert_settled_transfer_claimant(
    harness: &ChainHarness,
    request: &PaymentRequest,
    claimant: Option<&ClaimantKey>,
    token: Address,
    payer: Address,
    amount: U256,
) -> SettleResponse {
    let before_payer = balance(&harness.anvil.url, token, payer).await;
    let before_pay_to = balance(&harness.anvil.url, token, PAY_TO).await;
    let response = harness.settle_with_claimant(request, claimant, 20).await;
    assert!(response.success, "settlement failed: {response:?}");
    assert_eq!(response.payer.as_deref(), Some(payer.to_string().as_str()));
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
    response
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

async fn erc6492_payload(
    harness: &ChainHarness,
    factory: Address,
    owner: Address,
    salt: B256,
    requirements: &PaymentRequirements,
    entropy_byte: u8,
) -> (Address, Object) {
    let wallet = harness.predict_wallet(factory, owner, salt).await;
    let owner_signer = LocalSigner::from_hex(FACILITATOR_KEY).unwrap();
    let payload = eip3009_payload(
        &owner_signer,
        wallet,
        requirements,
        entropy_byte,
        harness.clock.now(),
    )
    .await;
    let ExactEvmPayload::Eip3009(inner) = decode_payload(&payload, AssetTransferMethod::Eip3009)
    else {
        unreachable!()
    };
    let wrapped = wrap_erc6492(
        factory,
        wallet_deploy_calldata(owner, salt),
        inner.signature,
    );
    (
        wallet,
        replace_signature(&payload, AssetTransferMethod::Eip3009, wrapped),
    )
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

fn skipped_or_required() -> bool {
    assert!(
        std::env::var("R402_REQUIRE_ANVIL").ok().as_deref() != Some("1"),
        "anvil not found on PATH; R402_REQUIRE_ANVIL=1"
    );
    eprintln!("SKIPPED: anvil not found on PATH; chain tests did not run");
    true
}

/// req: SCHEME-EXACT-EVM-003, SCHEME-EXACT-EVM-012, SCHEME-EXACT-EVM-013, SCHEME-EXACT-EVM-014, SCHEME-EXACT-EVM-015, SCHEME-EXACT-EVM-016, CORE-128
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
        let response = harness.settle_once(&request, 20).await;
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

/// req: CORE-128
#[test]
fn eip3009_erc1271_happy_path_settles_on_chain() {
    block_on(async {
        let Some(harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        let token = harness.deploy_token().await;
        let owner = DEPLOYER_ACCOUNT;
        let wallet = harness.deploy_wallet(owner).await;
        let amount = U256::from(10_000_u64);
        harness.mint(token, wallet, amount).await;
        let requirements = requirements(&harness.network, token, 10_000);
        let owner_signer = LocalSigner::from_hex(FACILITATOR_KEY).unwrap();
        let payload = eip3009_payload(
            &owner_signer,
            wallet,
            &requirements,
            11,
            harness.clock.now(),
        )
        .await;
        let request = make_request(&requirements, payload);
        assert_settled_transfer(&harness, &request, token, wallet, amount).await;
    });
}

/// req: CORE-128
#[test]
fn eip3009_erc6492_counterfactual_happy_path_settles_on_chain() {
    block_on(async {
        let factory = DEPLOYER_ACCOUNT.create(2);
        let Some(harness) = ChainHarness::start_with_factories(vec![factory]).await else {
            skipped_or_required();
            return;
        };
        assert_eq!(harness.deploy_factory().await, factory);
        let token = harness.deploy_token().await;
        let owner = DEPLOYER_ACCOUNT;
        let salt = B256::from([42_u8; 32]);
        let requirements = requirements(&harness.network, token, 10_000);
        let (wallet, payload) =
            erc6492_payload(&harness, factory, owner, salt, &requirements, 12).await;
        assert!(code(&harness.anvil.url, wallet).await.is_empty());
        let amount = U256::from(10_000_u64);
        harness.mint(token, wallet, amount).await;
        let request = make_request(&requirements, payload);
        assert_settled_transfer(&harness, &request, token, wallet, amount).await;
        assert!(!code(&harness.anvil.url, wallet).await.is_empty());
    });
}

/// req: SCHEME-EXACT-EVM-018, SCHEME-EXACT-EVM-031, SCHEME-EXACT-EVM-032, SCHEME-EXACT-EVM-033, SCHEME-EXACT-EVM-038, SCHEME-EXACT-EVM-039, SCHEME-EXACT-EVM-040, SCHEME-EXACT-EVM-041, SCHEME-EXACT-EVM-042, CORE-128
#[test]
fn permit2_eoa_happy_path_settles_on_chain() {
    block_on(async {
        let Some(harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        let token = harness.deploy_token().await;
        let payer = DEPLOYER_ACCOUNT;
        let amount = U256::from(10_000_u64);
        harness.mint(token, payer, amount).await;
        let approve = call_data(
            "approve(address,uint256)",
            &(PERMIT2, U256::MAX).abi_encode_params(),
        );
        harness.send_token_transaction(token, &approve).await;
        let requirements = permit2_requirements(&harness.network, token, 10_000);
        let signer = LocalSigner::from_hex(FACILITATOR_KEY).unwrap();
        let payload = permit2_payload(&signer, payer, &requirements, 21, harness.clock.now()).await;
        let request = make_request(&requirements, payload);
        assert_settled_transfer(&harness, &request, token, payer, amount).await;
    });
}

/// req: CORE-128
#[test]
fn permit2_erc1271_happy_path_settles_on_chain() {
    block_on(async {
        let Some(harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        let token = harness.deploy_token().await;
        let owner = DEPLOYER_ACCOUNT;
        let wallet = harness.deploy_wallet(owner).await;
        let amount = U256::from(10_000_u64);
        harness.mint(token, wallet, amount).await;
        let approve = call_data(
            "approve(address,uint256)",
            &(PERMIT2, U256::MAX).abi_encode_params(),
        );
        harness.execute_wallet(wallet, token, &approve).await;
        let requirements = permit2_requirements(&harness.network, token, 10_000);
        let owner_signer = LocalSigner::from_hex(FACILITATOR_KEY).unwrap();
        let payload = permit2_payload(
            &owner_signer,
            wallet,
            &requirements,
            22,
            harness.clock.now(),
        )
        .await;
        let request = make_request(&requirements, payload);
        assert_settled_transfer(&harness, &request, token, wallet, amount).await;
    });
}

/// req: SCHEME-EXACT-EVM-036
#[test]
fn permit2_counterfactual_wallet_requires_allowance() {
    block_on(async {
        let factory = DEPLOYER_ACCOUNT.create(2);
        let Some(harness) = ChainHarness::start_with_factories(vec![factory]).await else {
            skipped_or_required();
            return;
        };
        assert_eq!(harness.deploy_factory().await, factory);
        let token = harness.deploy_token().await;
        let owner = DEPLOYER_ACCOUNT;
        let salt = B256::from([43_u8; 32]);
        let wallet = harness.predict_wallet(factory, owner, salt).await;
        let requirements = permit2_requirements(&harness.network, token, 10_000);
        let owner_signer = LocalSigner::from_hex(FACILITATOR_KEY).unwrap();
        let payload = permit2_payload(
            &owner_signer,
            wallet,
            &requirements,
            23,
            harness.clock.now(),
        )
        .await;
        let ExactEvmPayload::Permit2(inner) =
            decode_payload(&payload, AssetTransferMethod::Permit2)
        else {
            unreachable!()
        };
        let wrapped = wrap_erc6492(
            factory,
            wallet_deploy_calldata(owner, salt),
            inner.signature,
        );
        let payload = replace_signature(&payload, AssetTransferMethod::Permit2, wrapped);
        let request = make_request(&requirements, payload);
        assert_rejection(&harness, &request, "permit2_allowance_required").await;
    });
}

#[test]
fn eip6492_non_allowlisted_factory_is_rejected() {
    block_on(async {
        let factory = DEPLOYER_ACCOUNT.create(2);
        let Some(harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        assert_eq!(harness.deploy_factory().await, factory);
        let token = harness.deploy_token().await;
        let owner = DEPLOYER_ACCOUNT;
        let salt = B256::from([44_u8; 32]);
        let requirements = requirements(&harness.network, token, 10_000);
        let (_wallet, payload) =
            erc6492_payload(&harness, factory, owner, salt, &requirements, 13).await;
        let request = make_request(&requirements, payload);
        assert_rejection(&harness, &request, "eip6492_factory_not_allowed").await;
    });
}

/// req: CORE-126
#[test]
fn eip3009_replayed_nonce_replays_stored_outcome_then_chain_rejects_new_check() {
    block_on(async {
        let Some(mut harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        let token = harness.deploy_token().await;
        let signer = LocalSigner::from_hex(PAYER_KEY).unwrap();
        let payer = signer.address();
        let amount = U256::from(10_000_u64);
        harness.mint(token, payer, amount + amount).await;
        let requirements = requirements(&harness.network, token, 10_000);
        let payload = eip3009_payload(&signer, payer, &requirements, 14, harness.clock.now()).await;
        let request = make_request(&requirements, payload);
        let claimant = ClaimantKey::new("evm-replay-test").unwrap();
        let first = assert_settled_transfer_claimant(
            &harness,
            &request,
            Some(&claimant),
            token,
            payer,
            amount,
        )
        .await;
        let nonce_count = transaction_count(&harness.anvil.url, DEPLOYER_ACCOUNT, false).await;

        let second = harness
            .settle_with_claimant(&request, Some(&claimant), 10)
            .await;
        assert!(
            second.success,
            "stored outcome was not replayed: {second:?}"
        );
        assert_eq!(second.transaction, first.transaction);
        assert_eq!(
            transaction_count(&harness.anvil.url, DEPLOYER_ACCOUNT, false).await,
            nonce_count
        );

        harness.ledger = Arc::new(MemoryLedger::new(128, harness.clock.clone()));
        let rechecked = harness.settle_once(&request, 10).await;
        assert!(!rechecked.success);
        assert_eq!(
            error_code(&rechecked),
            "invalid_exact_evm_nonce_already_used"
        );
    });
}

/// req: SCHEME-EXACT-EVM-010, SCHEME-EXACT-EVM-011
#[test]
fn wrong_eip712_domain_version_is_rejected_as_signature_invalid() {
    block_on(async {
        let Some(harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        let token = harness.deploy_token().await;
        let signer = LocalSigner::from_hex(PAYER_KEY).unwrap();
        let payer = signer.address();
        harness.mint(token, payer, U256::from(10_000_u64)).await;
        let requirements = requirements(&harness.network, token, 10_000);
        let now = harness.clock.now();
        let payload = eip3009_payload_custom(
            &signer,
            payer,
            &requirements,
            15,
            U256::from(now.as_secs().saturating_sub(600)),
            U256::from(now.as_secs() + 300),
            "wrong-version",
        )
        .await;
        let request = make_request(&requirements, payload);
        assert_rejection(&harness, &request, "invalid_exact_evm_payload_signature").await;
    });
}

/// req: SCHEME-EXACT-EVM-013
#[test]
fn insufficient_eip3009_balance_is_rejected() {
    block_on(async {
        let Some(harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        let token = harness.deploy_token().await;
        let signer = LocalSigner::from_hex(PAYER_KEY).unwrap();
        let payer = signer.address();
        harness.mint(token, payer, U256::from(9_999_u64)).await;
        let requirements = requirements(&harness.network, token, 10_000);
        let payload = eip3009_payload(&signer, payer, &requirements, 16, harness.clock.now()).await;
        let request = make_request(&requirements, payload);
        assert_rejection(&harness, &request, "insufficient_funds").await;
    });
}

/// req: SCHEME-EXACT-EVM-036, SCHEME-EXACT-EVM-037
#[test]
fn missing_permit2_allowance_is_rejected_then_direct_approval_retry_succeeds() {
    block_on(async {
        let Some(harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        let token = harness.deploy_token().await;
        let payer = DEPLOYER_ACCOUNT;
        harness.mint(token, payer, U256::from(10_000_u64)).await;
        let requirements = permit2_requirements(&harness.network, token, 10_000);
        let signer = LocalSigner::from_hex(FACILITATOR_KEY).unwrap();
        let payload = permit2_payload(&signer, payer, &requirements, 24, harness.clock.now()).await;
        let request = make_request(&requirements, payload);
        assert_rejection(&harness, &request, "permit2_allowance_required").await;
        let approve = call_data(
            "approve(address,uint256)",
            &(PERMIT2, U256::MAX).abi_encode_params(),
        );
        harness.send_token_transaction(token, &approve).await;
        assert_settled_transfer(&harness, &request, token, payer, U256::from(10_000_u64)).await;
    });
}

/// req: SCHEME-EXACT-EVM-014, SCHEME-EXACT-EVM-040
#[test]
fn expired_windows_are_rejected_for_both_methods() {
    block_on(async {
        let Some(harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        let token = harness.deploy_token().await;
        let signer = LocalSigner::from_hex(PAYER_KEY).unwrap();
        let now = harness.clock.now();
        let valid_after = U256::from(now.as_secs().saturating_sub(600));
        let expired = U256::from(now.as_secs() + 1);
        let requirements = requirements(&harness.network, token, 10_000);
        let payload = eip3009_payload_custom(
            &signer,
            signer.address(),
            &requirements,
            17,
            valid_after,
            expired,
            "2",
        )
        .await;
        let request = make_request(&requirements, payload);
        assert_rejection(
            &harness,
            &request,
            "invalid_exact_evm_payload_authorization_valid_before",
        )
        .await;
        let requirements = permit2_requirements(&harness.network, token, 10_000);
        let payload = permit2_payload_custom(
            &signer,
            signer.address(),
            &requirements,
            25,
            valid_after,
            expired,
        )
        .await;
        let request = make_request(&requirements, payload);
        assert_rejection(&harness, &request, "permit2_deadline_expired").await;
    });
}

/// req: SCHEME-EXACT-EVM-014, SCHEME-EXACT-EVM-040
#[test]
fn not_yet_valid_windows_are_rejected_for_both_methods() {
    block_on(async {
        let Some(harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        let token = harness.deploy_token().await;
        let signer = LocalSigner::from_hex(PAYER_KEY).unwrap();
        let now = harness.clock.now();
        let valid_after = U256::from(now.as_secs() + 100);
        let valid_before = U256::from(now.as_secs() + 300);
        let requirements = requirements(&harness.network, token, 10_000);
        let payload = eip3009_payload_custom(
            &signer,
            signer.address(),
            &requirements,
            18,
            valid_after,
            valid_before,
            "2",
        )
        .await;
        let request = make_request(&requirements, payload);
        assert_rejection(
            &harness,
            &request,
            "invalid_exact_evm_payload_authorization_valid_after",
        )
        .await;
        let requirements = permit2_requirements(&harness.network, token, 10_000);
        let payload = permit2_payload_custom(
            &signer,
            signer.address(),
            &requirements,
            26,
            valid_after,
            valid_before,
        )
        .await;
        let request = make_request(&requirements, payload);
        assert_rejection(&harness, &request, "permit2_not_yet_valid").await;
    });
}

/// req: SCHEME-EXACT-EVM-003, SCHEME-EXACT-EVM-014
#[test]
fn amount_mismatch_is_rejected() {
    block_on(async {
        let Some(harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        let token = harness.deploy_token().await;
        let signer = LocalSigner::from_hex(PAYER_KEY).unwrap();
        let mut requirements = requirements(&harness.network, token, 10_000);
        let payload = eip3009_payload(
            &signer,
            signer.address(),
            &requirements,
            19,
            harness.clock.now(),
        )
        .await;
        requirements.amount = 9_999_u64.into();
        let request = make_request(&requirements, payload);
        assert_rejection(
            &harness,
            &request,
            "invalid_exact_evm_payload_authorization_value_mismatch",
        )
        .await;
    });
}

/// req: SCHEME-EXACT-EVM-003, SCHEME-EXACT-EVM-014
#[test]
fn pay_to_mismatch_is_rejected() {
    block_on(async {
        let Some(harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        let token = harness.deploy_token().await;
        let signer = LocalSigner::from_hex(PAYER_KEY).unwrap();
        let mut requirements = requirements(&harness.network, token, 10_000);
        let payload = eip3009_payload(
            &signer,
            signer.address(),
            &requirements,
            20,
            harness.clock.now(),
        )
        .await;
        requirements.pay_to = DEPLOYER_ACCOUNT.to_string();
        let request = make_request(&requirements, payload);
        assert_rejection(
            &harness,
            &request,
            "invalid_exact_evm_payload_recipient_mismatch",
        )
        .await;
    });
}

/// req: SCHEME-EXACT-EVM-041
#[test]
fn permit2_asset_mismatch_is_rejected() {
    block_on(async {
        let Some(harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        let token = harness.deploy_token().await;
        let other = harness.deploy_token().await;
        let signer = LocalSigner::from_hex(FACILITATOR_KEY).unwrap();
        let mut requirements = permit2_requirements(&harness.network, token, 10_000);
        let payload = permit2_payload(
            &signer,
            DEPLOYER_ACCOUNT,
            &requirements,
            27,
            harness.clock.now(),
        )
        .await;
        requirements.asset = other.to_string();
        let request = make_request(&requirements, payload);
        assert_rejection(&harness, &request, "permit2_token_mismatch").await;
    });
}

/// req: SCHEME-EXACT-EVM-080
#[test]
fn permit2_proxy_rejects_an_altered_witness_recipient() {
    block_on(async {
        let Some(harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        let token = harness.deploy_token().await;
        let payer = DEPLOYER_ACCOUNT;
        harness.mint(token, payer, U256::from(10_000_u64)).await;
        let approve = call_data(
            "approve(address,uint256)",
            &(PERMIT2, U256::MAX).abi_encode_params(),
        );
        harness.send_token_transaction(token, &approve).await;
        let requirements = permit2_requirements(&harness.network, token, 10_000);
        let signer = LocalSigner::from_hex(FACILITATOR_KEY).unwrap();
        let payload = permit2_payload(&signer, payer, &requirements, 62, harness.clock.now()).await;
        let ExactEvmPayload::Permit2(inner) =
            decode_payload(&payload, AssetTransferMethod::Permit2)
        else {
            unreachable!()
        };
        let auth = inner.permit2_authorization;
        let encode_call = |witness_to: Address| {
            call_data(
                "settle(((address,uint256),uint256,uint256),address,(address,uint256),bytes)",
                &(
                    (
                        (auth.permitted.token, auth.permitted.amount),
                        auth.nonce,
                        auth.deadline,
                    ),
                    auth.from,
                    (witness_to, auth.witness.valid_after),
                    inner.signature.clone(),
                )
                    .abi_encode_params(),
            )
        };
        let unaltered = encode_call(auth.witness.to);
        assert!(
            !eth_call_reverts(&harness.anvil.url, EXACT_PERMIT2_PROXY, &unaltered).await,
            "the unaltered witness recipient must pass the proxy simulation"
        );
        let altered_to: Address = "0x000000000000000000000000000000000000dEaD"
            .parse()
            .unwrap();
        let altered = encode_call(altered_to);
        assert!(
            eth_call_reverts(&harness.anvil.url, EXACT_PERMIT2_PROXY, &altered).await,
            "the proxy accepted an altered witness recipient"
        );
    });
}

/// req: CORE-145, CORE-061, CORE-062, CORE-065
#[test]
fn facilitator_insufficient_balance_is_rejected_and_the_nonce_is_reused() {
    block_on(async {
        let Some(harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        let token = harness.deploy_token().await;
        let signer = LocalSigner::from_hex(PAYER_KEY).unwrap();
        let payer = signer.address();
        let amount = U256::from(10_000_u64);
        harness.mint(token, payer, amount).await;
        let facilitator = DEPLOYER_ACCOUNT;
        let before = transaction_count(&harness.anvil.url, facilitator, true).await;
        rpc(
            &harness.anvil.url,
            "anvil_setBalance",
            json!([facilitator.to_string(), "0x0"]),
        )
        .await;
        let requirements = requirements(&harness.network, token, 10_000);
        let payload = eip3009_payload(&signer, payer, &requirements, 28, harness.clock.now()).await;
        let request = make_request(&requirements, payload);
        let rejected = harness.settle_once(&request, 10).await;
        assert!(!rejected.success, "unexpected success: {rejected:?}");
        assert_eq!(
            error_code(&rejected),
            ExactEvmError::FacilitatorInsufficientBalance.as_str()
        );
        assert_eq!(rejected.error_message, None);
        assert_eq!(rejected.payer.as_deref(), Some(payer.to_string().as_str()));
        assert!(rejected.transaction.is_empty());
        assert_eq!(
            transaction_count(&harness.anvil.url, facilitator, true).await,
            before
        );

        rpc(
            &harness.anvil.url,
            "anvil_setBalance",
            json!([facilitator.to_string(), "0xde0b6b3a7640000"]),
        )
        .await;
        let settled = assert_settled_transfer(&harness, &request, token, payer, amount).await;
        let hash = settled.transaction.parse().unwrap();
        assert_eq!(transaction_nonce(&harness.anvil.url, hash).await, before);
    });
}

#[test]
fn concurrent_settles_of_one_payment_send_exactly_one_transaction() {
    block_on(async {
        let Some(harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        let token = harness.deploy_token().await;
        let signer = LocalSigner::from_hex(PAYER_KEY).unwrap();
        let payer = signer.address();
        harness.mint(token, payer, U256::from(10_000_u64)).await;
        let requirements = requirements(&harness.network, token, 10_000);
        let payload = eip3009_payload(&signer, payer, &requirements, 29, harness.clock.now()).await;
        let request = make_request(&requirements, payload);
        let before = transaction_count(&harness.anvil.url, DEPLOYER_ACCOUNT, false).await;
        let first = spawn_settlement(&harness, request.clone(), 10);
        let second = spawn_settlement(&harness, request, 10);
        let first = first.await.unwrap();
        let second = second.await.unwrap();
        assert!(first.success || second.success, "{first:?} {second:?}");
        assert!(
            (!first.success && error_code(&first) == "duplicate_settlement")
                || (!second.success && error_code(&second) == "duplicate_settlement")
                || (first.success && second.success),
            "{first:?} {second:?}"
        );
        if first.success && second.success {
            assert_eq!(first.transaction, second.transaction);
        }
        assert_eq!(
            transaction_count(&harness.anvil.url, DEPLOYER_ACCOUNT, false).await,
            before + 1
        );
    });
}

#[test]
fn twenty_concurrent_settles_use_consecutive_nonces_without_gaps() {
    block_on(async {
        let Some(harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        let token = harness.deploy_token().await;
        let signer = LocalSigner::from_hex(PAYER_KEY).unwrap();
        let payer = signer.address();
        harness.mint(token, payer, U256::from(200_000_u64)).await;
        let before = transaction_count(&harness.anvil.url, DEPLOYER_ACCOUNT, false).await;
        let mut handles = Vec::new();
        for index in 0..20_u8 {
            let requirements = requirements(&harness.network, token, 10_000);
            let payload = eip3009_payload(
                &signer,
                payer,
                &requirements,
                30 + index,
                harness.clock.now(),
            )
            .await;
            handles.push(spawn_settlement(
                &harness,
                make_request(&requirements, payload),
                20,
            ));
        }
        let mut hashes = Vec::new();
        for handle in handles {
            let response = handle.await.unwrap();
            assert!(response.success, "settlement failed: {response:?}");
            hashes.push(response.transaction.parse::<B256>().unwrap());
        }
        assert_eq!(
            transaction_count(&harness.anvil.url, DEPLOYER_ACCOUNT, false).await,
            before + 20
        );
        let mut nonces = Vec::new();
        for hash in hashes {
            nonces.push(transaction_nonce(&harness.anvil.url, hash).await);
        }
        nonces.sort_unstable();
        assert_eq!(
            nonces,
            (before..before + 20).collect::<Vec<_>>(),
            "nonces are not consecutive"
        );
    });
}

/// req: SCHEME-EXACT-EVM-017
#[test]
fn delayed_receipt_is_pending_then_reconciled_without_second_transaction() {
    block_on(async {
        let Some(harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        let token = harness.deploy_token().await;
        let signer = LocalSigner::from_hex(PAYER_KEY).unwrap();
        let payer = signer.address();
        harness.mint(token, payer, U256::from(10_000_u64)).await;
        let requirements = requirements(&harness.network, token, 10_000);
        let payload = eip3009_payload(&signer, payer, &requirements, 50, harness.clock.now()).await;
        let request = make_request(&requirements, payload);
        set_automine(&harness.anvil.url, false).await;
        let before = transaction_count(&harness.anvil.url, DEPLOYER_ACCOUNT, true).await;
        let handle = spawn_settlement(&harness, request.clone(), 1);
        tokio::time::sleep(Duration::from_millis(300)).await;
        let pending = handle.await.unwrap();
        assert!(!pending.success, "unexpected success: {pending:?}");
        assert_eq!(error_code(&pending), "settlement_pending");
        assert!(!pending.transaction.is_empty());
        mine_one(&harness.anvil.url).await;

        let reconciled = harness.settle_once(&request, 10).await;
        assert!(reconciled.success, "reconciliation failed: {reconciled:?}");
        assert_eq!(reconciled.transaction, pending.transaction);
        assert_eq!(
            transaction_count(&harness.anvil.url, DEPLOYER_ACCOUNT, true).await,
            before + 1
        );
    });
}

/// req: SCHEME-EXACT-EVM-048
#[test]
fn permit2_delayed_receipt_is_pending_then_reconciled_without_second_transaction() {
    block_on(async {
        let Some(harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        let token = harness.deploy_token().await;
        let payer = DEPLOYER_ACCOUNT;
        let amount = U256::from(10_000_u64);
        harness.mint(token, payer, amount).await;
        let approve = call_data(
            "approve(address,uint256)",
            &(PERMIT2, U256::MAX).abi_encode_params(),
        );
        harness.send_token_transaction(token, &approve).await;
        let requirements = permit2_requirements(&harness.network, token, 10_000);
        let signer = LocalSigner::from_hex(FACILITATOR_KEY).unwrap();
        let payload = permit2_payload(&signer, payer, &requirements, 63, harness.clock.now()).await;
        let request = make_request(&requirements, payload);
        set_automine(&harness.anvil.url, false).await;
        let before = transaction_count(&harness.anvil.url, DEPLOYER_ACCOUNT, true).await;
        let handle = spawn_settlement(&harness, request.clone(), 1);
        tokio::time::sleep(Duration::from_millis(300)).await;
        let pending = handle.await.unwrap();
        assert!(!pending.success, "unexpected success: {pending:?}");
        assert_eq!(error_code(&pending), "settlement_pending");
        assert!(!pending.transaction.is_empty());
        mine_one(&harness.anvil.url).await;

        let reconciled = harness.settle_once(&request, 10).await;
        assert!(reconciled.success, "reconciliation failed: {reconciled:?}");
        assert_eq!(reconciled.transaction, pending.transaction);
        assert_eq!(
            transaction_count(&harness.anvil.url, DEPLOYER_ACCOUNT, true).await,
            before + 1
        );
    });
}

#[test]
fn crash_between_record_and_submit_never_sends_twice_or_blocks_nonce() {
    block_on(async {
        let Some(harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        let token = harness.deploy_token().await;
        let signer = LocalSigner::from_hex(PAYER_KEY).unwrap();
        let payer = signer.address();
        harness.mint(token, payer, U256::from(20_000_u64)).await;
        let requirements = requirements(&harness.network, token, 10_000);
        let now = harness.clock.now();
        let payload = eip3009_payload_custom(
            &signer,
            payer,
            &requirements,
            60,
            U256::from(now.as_secs().saturating_sub(600)),
            U256::from(now.as_secs() + 10),
            "2",
        )
        .await;
        let request = make_request(&requirements, payload);
        let before = transaction_count(&harness.anvil.url, DEPLOYER_ACCOUNT, true).await;
        let crashing = Arc::new(HangingSubmit {
            inner: harness.facilitator.clone(),
            entered: AtomicBool::new(false),
        });
        let crash_probe = crashing.clone();
        let crash_request = request.clone();
        let ledger = harness.ledger.clone();
        let clock = harness.clock.clone();
        let sleeper = harness.sleeper.clone();
        let deadline = harness.clock.now().saturating_add(Duration::from_secs(2));
        let task = tokio::spawn(async move {
            settle(
                &crash_request,
                None,
                crashing.as_ref(),
                ledger.as_ref(),
                clock.as_ref(),
                sleeper.as_ref(),
                deadline,
                Backoff {
                    initial: Duration::from_millis(50),
                    max: Duration::from_millis(200),
                },
            )
            .await
        });
        for _ in 0..100 {
            if crash_probe.entered.load(Ordering::Relaxed) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            crash_probe.entered.load(Ordering::Relaxed),
            "settlement did not reach submit"
        );
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());

        let pending = harness.settle_once(&request, 1).await;
        assert!(!pending.success, "unexpected success: {pending:?}");
        assert_eq!(error_code(&pending), "settlement_pending");
        assert!(!pending.transaction.is_empty());
        assert_eq!(
            transaction_count(&harness.anvil.url, DEPLOYER_ACCOUNT, true).await,
            before,
            "a never-submitted transaction reached the chain"
        );

        harness.clock.advance(11);
        increase_time(&harness.anvil.url, 11).await;
        mine_one(&harness.anvil.url).await;
        let expired = harness.settle_once(&request, 1).await;
        assert!(!expired.success, "unexpected success: {expired:?}");
        assert_eq!(
            error_code(&expired),
            "invalid_exact_evm_payload_authorization_valid_before"
        );
        assert!(
            transaction(&harness.anvil.url, &pending.transaction)
                .await
                .is_null()
        );
        assert_eq!(
            transaction_count(&harness.anvil.url, DEPLOYER_ACCOUNT, true).await,
            before
        );

        harness.clock.advance(121);
        increase_time(&harness.anvil.url, 121).await;
        mine_one(&harness.anvil.url).await;
        let payload = eip3009_payload(&signer, payer, &requirements, 61, harness.clock.now()).await;
        let fresh_request = make_request(&requirements, payload);
        let settled = harness.settle_once(&fresh_request, 10).await;
        assert!(settled.success, "fresh settlement failed: {settled:?}");
        assert_eq!(
            transaction_count(&harness.anvil.url, DEPLOYER_ACCOUNT, true).await,
            before + 1
        );
        let mined: B256 = settled.transaction.parse().unwrap();
        assert_eq!(
            receipt(&harness.anvil.url, mined)
                .await
                .get("status")
                .and_then(Value::as_str),
            Some("0x1")
        );
    });
}

#[test]
fn front_run_balance_transfer_makes_mined_settlement_revert() {
    block_on(async {
        let Some(harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        let token = harness.deploy_token().await;
        let signer = LocalSigner::from_hex(PAYER_KEY).unwrap();
        let payer = signer.address();
        let amount = U256::from(10_000_u64);
        harness.mint(token, payer, amount).await;
        let requirements = requirements(&harness.network, token, 10_000);
        let payload = eip3009_payload(&signer, payer, &requirements, 51, harness.clock.now()).await;
        let request = make_request(&requirements, payload);
        set_automine(&harness.anvil.url, false).await;
        let handle = spawn_settlement(&harness, request, 10);
        tokio::time::sleep(Duration::from_millis(300)).await;
        let transfer = call_data(
            "transfer(address,uint256)",
            &(DEPLOYER_ACCOUNT, amount).abi_encode_params(),
        );
        let tx = json!({
            "from": payer.to_string(),
            "to": token.to_string(),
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

fn rpc_config(sleeper: Arc<TokioSleeper>) -> RpcConfig {
    RpcConfig {
        timeout: Duration::from_secs(5),
        retries: 1,
        backoff_initial: Duration::from_millis(10),
        backoff_max: Duration::from_millis(50),
        max_response_bytes: 1024 * 1024,
        sleeper,
        entropy: Arc::new(FixedEntropy(3)),
    }
}

/// req: CORE-128
#[test]
fn provider_chain_id_and_balance_match_the_chain() {
    block_on(async {
        let Some(harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        let endpoint = RpcEndpoint::parse(&harness.anvil.url).unwrap();
        let provider = RpcProvider::new(
            &harness.network,
            vec![endpoint],
            Arc::new(ReqwestTransport::new().unwrap()),
            rpc_config(harness.sleeper.clone()),
        )
        .unwrap();

        let raw_id = rpc(&harness.anvil.url, "eth_chainId", json!([])).await;
        let raw_id = raw_id
            .as_str()
            .unwrap()
            .strip_prefix("0x")
            .unwrap()
            .to_owned();
        assert_eq!(
            provider.chain_id().await.unwrap(),
            u64::from_str_radix(&raw_id, 16).unwrap()
        );
        assert_eq!(provider.chain_id().await.unwrap(), CHAIN_ID);

        let account = FacilitatorAccount::from_hex(FACILITATOR_KEY)
            .unwrap()
            .address();
        let raw_balance = rpc(
            &harness.anvil.url,
            "eth_getBalance",
            json!([account, "latest"]),
        )
        .await;
        let raw_text = raw_balance
            .as_str()
            .unwrap()
            .strip_prefix("0x")
            .unwrap()
            .to_owned();
        let expected = U256::from_str_radix(&raw_text, 16).unwrap();
        assert_eq!(provider.balance(account).await.unwrap(), expected);
    });
}

/// req: CORE-128
#[test]
fn a_provider_on_the_wrong_chain_fails_closed() {
    block_on(async {
        let Some(harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        let token = harness.deploy_token().await;
        let payer_signer = LocalSigner::from_hex(PAYER_KEY).unwrap();
        let payer = payer_signer.address();
        harness.mint(token, payer, U256::from(10_000_u64)).await;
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

        let wrong_network: Network = "eip155:1".parse().unwrap();
        let endpoint = RpcEndpoint::parse(&harness.anvil.url).unwrap();
        let wrong_rpc = Arc::new(
            RpcProvider::new(
                &wrong_network,
                vec![endpoint],
                Arc::new(ReqwestTransport::new().unwrap()),
                rpc_config(harness.sleeper.clone()),
            )
            .unwrap(),
        );
        let wrong_provider: Arc<dyn Provider> = wrong_rpc;
        let account = FacilitatorAccount::from_hex(FACILITATOR_KEY).unwrap();
        let fee_policy = FeePolicy {
            max_fee_per_gas: 100_000_000_000,
            max_priority_fee_per_gas: 2_000_000_000,
            legacy: false,
        };
        let submitter: Arc<dyn Submitter> = Arc::new(
            AccountSubmitter::new(
                vec![account],
                wrong_provider.clone(),
                fee_policy,
                &harness.network,
            )
            .unwrap(),
        );
        let facilitator = ExactEvmFacilitator::new(
            harness.network.clone(),
            ChainConfig {
                provider: wrong_provider,
                confirmations: 1,
                legacy: false,
                max_fee_per_gas: fee_policy.max_fee_per_gas,
                max_priority_fee_per_gas: fee_policy.max_priority_fee_per_gas,
                gas_cap: 2_000_000,
            },
            submitter,
        )
        .unwrap();

        let verified = facilitator
            .verify(
                &request,
                &r402_core::mechanism::VerifyContext {
                    now: harness.clock.now(),
                },
            )
            .await;
        let fault = verified.expect_err("verify fails closed on the wrong chain");
        assert_eq!(fault.kind(), r402_core::error::FaultKind::ChainIdentity);

        let facilitator_account = FacilitatorAccount::from_hex(FACILITATOR_KEY)
            .unwrap()
            .address();
        let nonce_before = rpc(
            &harness.anvil.url,
            "eth_getTransactionCount",
            json!([facilitator_account, "latest"]),
        )
        .await;
        let outcome = settle(
            &request,
            None,
            &facilitator,
            harness.ledger.as_ref(),
            harness.clock.as_ref(),
            harness.sleeper.as_ref(),
            harness.clock.now().saturating_add(Duration::from_secs(10)),
            Backoff {
                initial: Duration::from_millis(50),
                max: Duration::from_millis(200),
            },
        )
        .await;
        assert!(outcome.is_err(), "the settlement fails closed: {outcome:?}");
        let nonce_after = rpc(
            &harness.anvil.url,
            "eth_getTransactionCount",
            json!([facilitator_account, "latest"]),
        )
        .await;
        assert_eq!(nonce_before, nonce_after, "nothing was sent");
    });
}

// -- eip2612GasSponsoring chain tests --

/// A payer key that anvil never funds: the account holds zero native gas
/// for the whole test, which is what makes the settlement credibly gasless.
const GASLESS_KEY: [u8; 32] = [77_u8; 32];

fn gasless_signer() -> LocalSigner {
    LocalSigner::from_bytes(GASLESS_KEY).unwrap()
}

fn server_declaration() -> r402_core::wire::Extensions {
    let mut outer = Object::new();
    outer.insert(
        "eip2612GasSponsoring".to_owned(),
        r402_extensions::eip2612_gas::declaration(),
    );
    r402_core::wire::Extensions(outer)
}

fn permit2_request_with_extensions(
    requirements: &PaymentRequirements,
    payload: Object,
    extensions: r402_core::wire::Extensions,
) -> PaymentRequest {
    let mut request = make_request(requirements, payload);
    request.payment_payload.extensions = Some(extensions);
    request
}

async fn gasless_payload(
    harness: &ChainHarness,
    requirements: &PaymentRequirements,
    signer: LocalSigner,
) -> (Object, r402_core::wire::Extensions) {
    let server = server_declaration();
    let client = ExactEvmClient::new(signer, FixedEntropy(9))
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

/// req: SCHEME-EXACT-EVM-021, SCHEME-EXACT-EVM-022, EXT-EIP2612GAS-006, CORE-128
#[test]
fn permit2_eip2612_gasless_settles_on_chain() {
    block_on(async {
        let Some(harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        let token = harness.deploy_permit_token().await;
        let signer = gasless_signer();
        let payer = signer.address();
        let amount = U256::from(10_000_u64);
        harness.mint(token, payer, amount).await;
        assert_eq!(harness.native_balance(payer).await, U256::ZERO);
        assert_eq!(harness.allowance(token, payer, PERMIT2).await, U256::ZERO);

        let requirements = permit2_requirements(&harness.network, token, 10_000);
        let (payload, extensions) = gasless_payload(&harness, &requirements, signer).await;
        let request = permit2_request_with_extensions(&requirements, payload, extensions);
        let response = harness.settle_once(&request, 20).await;
        assert!(response.success, "settlement failed: {response:?}");
        assert_eq!(balance(&harness.anvil.url, token, payer).await, U256::ZERO);
        assert_eq!(balance(&harness.anvil.url, token, PAY_TO).await, amount);
        // The payer never held or spent native gas.
        assert_eq!(harness.native_balance(payer).await, U256::ZERO);

        let hash: B256 = response.transaction.parse().unwrap();
        // The settlement transaction is the atomic settleWithPermit call,
        // not a separate approval plus a plain settle.
        let tx = transaction(&harness.anvil.url, &response.transaction).await;
        let input = tx
            .get("input")
            .and_then(Value::as_str)
            .expect("transaction input");
        let settle_with_permit = selector(
            "settleWithPermit((uint256,uint256,bytes32,bytes32,uint8),((address,uint256),uint256,uint256),address,(address,uint256),bytes)",
        );
        assert!(
            input.starts_with(&format!(
                "0x{}",
                alloy_primitives::hex::encode(settle_with_permit)
            )),
            "settlement calldata is settleWithPermit: {input}"
        );
        let receipt = receipt(&harness.anvil.url, hash).await;
        assert_transfer_event(&receipt, token, payer, PAY_TO, amount);
    });
}

/// A wrong-signer permit is rejected piecewise even though the payer's
/// pre-existing allowance would make a plain settle succeed: simulation
/// alone cannot catch this case because the approval is redundant.
/// req: EXT-EIP2612GAS-004
#[test]
fn permit2_eip2612_wrong_signer_rejected_despite_allowance() {
    block_on(async {
        let Some(harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        let token = harness.deploy_permit_token().await;
        let payer = DEPLOYER_ACCOUNT;
        let amount = U256::from(10_000_u64);
        harness.mint(token, payer, amount).await;
        let approve = call_data(
            "approve(address,uint256)",
            &(PERMIT2, U256::MAX).abi_encode_params(),
        );
        harness.send_token_transaction(token, &approve).await;

        let requirements = permit2_requirements(&harness.network, token, 10_000);
        let correct_signer = LocalSigner::from_hex(FACILITATOR_KEY).unwrap();
        let payload = permit2_payload(
            &correct_signer,
            payer,
            &requirements,
            31,
            harness.clock.now(),
        )
        .await;

        // Sign the real permit digest with the wrong key.
        let now = harness.clock.now();
        let deadline = now.as_secs() + requirements.max_timeout_seconds;
        let message = r402_evm::eip712::Eip2612PermitMessage {
            owner: payer,
            spender: PERMIT2,
            value: amount,
            nonce: U256::ZERO,
            deadline: U256::from(deadline),
        };
        let typed =
            TypedData::eip2612_permit("USDC".to_owned(), "2".to_owned(), CHAIN_ID, token, &message);
        let wrong_signer = LocalSigner::from_hex(PAYER_KEY).unwrap();
        let signature = wrong_signer.sign_typed_data(&typed).await.unwrap();
        let info = serde_json::json!({
            "from": payer.to_string(),
            "asset": token.to_string(),
            "spender": PERMIT2.to_string(),
            "amount": amount.to_string(),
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
        let request = permit2_request_with_extensions(&requirements, payload, merged);
        let response = assert_rejection(&harness, &request, "invalid_payload").await;
        assert_eq!(
            response.error_message.as_deref(),
            Some("eip2612 permit signature does not recover to from"),
            "{response:?}"
        );
        assert_eq!(balance(&harness.anvil.url, token, PAY_TO).await, U256::ZERO);
    });
}

/// A token without the `IERC20Permit` surface is rejected before simulation.
/// req: EXT-EIP2612GAS-003
#[test]
fn permit2_eip2612_non_permit_asset_rejected() {
    block_on(async {
        let Some(harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        // Plain TestUSDC has DOMAIN_SEPARATOR but no nonces(): exactly the
        // non-IERC20Permit shape the piecewise probe exists to catch.
        let token = harness.deploy_token().await;
        let payer = DEPLOYER_ACCOUNT;
        let amount = U256::from(10_000_u64);
        harness.mint(token, payer, amount).await;
        let requirements = permit2_requirements(&harness.network, token, 10_000);
        let signer = LocalSigner::from_hex(FACILITATOR_KEY).unwrap();
        let payload = permit2_payload(&signer, payer, &requirements, 32, harness.clock.now()).await;
        let now = harness.clock.now();
        let deadline = now.as_secs() + requirements.max_timeout_seconds;
        let message = r402_evm::eip712::Eip2612PermitMessage {
            owner: payer,
            spender: PERMIT2,
            value: amount,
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
            "amount": amount.to_string(),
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
        let request = permit2_request_with_extensions(&requirements, payload, merged);
        let response = assert_rejection(&harness, &request, "invalid_payload").await;
        assert_eq!(
            response.error_message.as_deref(),
            Some("asset does not implement IERC20Permit"),
            "{response:?}"
        );
    });
}

/// Mutates one string field of the client-built permit info, for the
/// pure-validation rejection chain tests.
fn mutate_permit_info(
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
fn permit2_eip2612_amount_mismatch_rejected() {
    block_on(async {
        let Some(harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        let token = harness.deploy_permit_token().await;
        let signer = gasless_signer();
        let payer = signer.address();
        harness.mint(token, payer, U256::from(10_000_u64)).await;
        let requirements = permit2_requirements(&harness.network, token, 10_000);
        let (payload, extensions) = gasless_payload(&harness, &requirements, signer).await;
        let mutated = mutate_permit_info(extensions, "amount", "10001".to_owned());
        let request = permit2_request_with_extensions(&requirements, payload, mutated);
        let response = assert_rejection(&harness, &request, "permit2_2612_amount_mismatch").await;
        assert!(
            response.transaction.is_empty(),
            "nothing sent: {response:?}"
        );
        assert_eq!(balance(&harness.anvil.url, token, PAY_TO).await, U256::ZERO);
    });
}

/// req: EXT-EIP2612GAS-002
#[test]
fn permit2_eip2612_deadline_inside_margin_rejected() {
    block_on(async {
        let Some(harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        let token = harness.deploy_permit_token().await;
        let signer = gasless_signer();
        let payer = signer.address();
        harness.mint(token, payer, U256::from(10_000_u64)).await;
        let requirements = permit2_requirements(&harness.network, token, 10_000);
        let (payload, extensions) = gasless_payload(&harness, &requirements, signer).await;
        let inside_margin = (harness.clock.now().as_secs() + 2).to_string();
        let mutated = mutate_permit_info(extensions, "deadline", inside_margin);
        let request = permit2_request_with_extensions(&requirements, payload, mutated);
        let response = assert_rejection(&harness, &request, "eip2612_deadline_expired").await;
        assert!(
            response.transaction.is_empty(),
            "nothing sent: {response:?}"
        );
        assert_eq!(balance(&harness.anvil.url, token, PAY_TO).await, U256::ZERO);
    });
}

/// req: EXT-EIP2612GAS-002
#[test]
fn permit2_eip2612_spender_not_permit2_rejected() {
    block_on(async {
        let Some(harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        let token = harness.deploy_permit_token().await;
        let signer = gasless_signer();
        let payer = signer.address();
        harness.mint(token, payer, U256::from(10_000_u64)).await;
        let requirements = permit2_requirements(&harness.network, token, 10_000);
        let (payload, extensions) = gasless_payload(&harness, &requirements, signer).await;
        let mutated = mutate_permit_info(extensions, "spender", PAY_TO.to_string());
        let request = permit2_request_with_extensions(&requirements, payload, mutated);
        let response = assert_rejection(&harness, &request, "eip2612_spender_not_permit2").await;
        assert!(
            response.transaction.is_empty(),
            "nothing sent: {response:?}"
        );
        assert_eq!(balance(&harness.anvil.url, token, PAY_TO).await, U256::ZERO);
    });
}

/// req: SCHEME-EXACT-EVM-035
#[test]
fn permit2_erc20_extension_data_ignored_and_plain_settle_succeeds() {
    block_on(async {
        let Some(harness) = ChainHarness::start().await else {
            skipped_or_required();
            return;
        };
        let token = harness.deploy_token().await;
        let payer = DEPLOYER_ACCOUNT;
        let amount = U256::from(10_000_u64);
        harness.mint(token, payer, amount).await;
        let approve = call_data(
            "approve(address,uint256)",
            &(PERMIT2, U256::MAX).abi_encode_params(),
        );
        harness.send_token_transaction(token, &approve).await;
        let requirements = permit2_requirements(&harness.network, token, 10_000);
        let signer = LocalSigner::from_hex(FACILITATOR_KEY).unwrap();
        let payload = permit2_payload(&signer, payer, &requirements, 33, harness.clock.now()).await;
        let mut outer = Object::new();
        outer.insert(
            "erc20ApprovalGasSponsoring".to_owned(),
            serde_json::json!({"info": {"signedTransaction": "0xdeadbeef"}}),
        );
        let request = permit2_request_with_extensions(
            &requirements,
            payload,
            r402_core::wire::Extensions(outer),
        );
        let response = harness.settle_once(&request, 20).await;
        assert!(
            response.success,
            "plain settle with ignored erc20 data: {response:?}"
        );
        assert_eq!(balance(&harness.anvil.url, token, PAY_TO).await, amount);
    });
}

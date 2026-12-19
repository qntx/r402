//! Offline cross-implementation upto-EVM vectors.

#![cfg(all(feature = "facilitator", feature = "client", feature = "local-signer"))]
#![allow(
    unused_crate_dependencies,
    clippy::tests_outside_test_module,
    clippy::unwrap_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::missing_assert_message,
    clippy::needless_pass_by_value,
    clippy::missing_const_for_fn,
    clippy::significant_drop_tightening,
    reason = "vector integration tests use concise panic-driven fixtures"
)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use alloy_primitives::{Address, B256, Bytes, U256, address, keccak256};
use alloy_sol_types::SolValue;
use futures_executor::block_on;
use r402_core::BoxFuture;
use r402_core::error::Fault;
use r402_core::ledger::MemoryLedger;
use r402_core::mechanism::{ClientMechanism, FacilitatorMechanism, PayloadContext};
use r402_core::settle::{Backoff, settle};
use r402_core::time::{Clock, Sleeper, UnixTime};
use r402_core::version::X402Version;
use r402_core::wire::{
    Object, PaymentPayload, PaymentRequest, PaymentRequirements, SettleResponse,
};
use r402_evm::client::LocalSigner;
use r402_evm::entropy::Entropy;
use r402_evm::networks::UPTO_PERMIT2_PROXY;
use r402_evm::provider::{CallOutcome, CallRequest, FeeData, Log, Provider, Receipt, SendOutcome};
use r402_evm::submitter::{AccountSubmitter, FacilitatorAccount, FeePolicy};
use r402_evm::upto::client::UptoEvmClient;
use r402_evm::upto::verify::UptoEvmFacilitator;
use r402_evm::verify::ChainConfig;
use r402_evm::wire::UptoPermit2Payload;
use serde_json::{Value, json};

const FIXED_CLOCK: u64 = 10_000;
const FIXED_KEY: &str = "0000000000000000000000000000000000000000000000000000000000000002";
const FIXED_FACILITATOR_KEY: &str =
    "0000000000000000000000000000000000000000000000000000000000000003";
const ASSET: Address = address!("036CbD53842c5426634e7929541eC2318f3dCF7e");
const PAY_TO: Address = address!("209693Bc6afc0C5328bA36FaF03C514EF312287C");
const PAYER: Address = address!("2B5AD5c4795c026514f8317c7a215E218DcCD6cF");

struct FixedEntropy;

impl Entropy for FixedEntropy {
    fn fill(&self, out: &mut [u8]) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        out.fill(7);
        Ok(())
    }
}

fn facilitator_address() -> Address {
    FacilitatorAccount::from_hex(FIXED_FACILITATOR_KEY)
        .unwrap()
        .address()
}

fn requirements() -> PaymentRequirements {
    let mut extra = Object::new();
    extra.insert(
        "assetTransferMethod".to_owned(),
        Value::String("permit2".to_owned()),
    );
    extra.insert(
        "facilitatorAddress".to_owned(),
        Value::String(facilitator_address().to_string()),
    );
    PaymentRequirements {
        scheme: "upto".parse().unwrap(),
        network: "eip155:84532".parse().unwrap(),
        amount: 10_000_u64.into(),
        asset: ASSET.to_string(),
        pay_to: PAY_TO.to_string(),
        max_timeout_seconds: 60,
        extra: Some(extra),
    }
}

fn rust_payload_entries() -> Vec<Value> {
    let signer = LocalSigner::from_hex(FIXED_KEY).unwrap();
    let client = UptoEvmClient::new(signer, FixedEntropy);
    let requirements = requirements();
    let scheme_payload = block_on(client.create_payload(
        &requirements,
        &PayloadContext {
            now: UnixTime::from_secs(FIXED_CLOCK),
            extensions: None,
        },
    ))
    .unwrap()
    .payload;
    vec![json!({
        "id": "rust-upto-permit2",
        "method": "permit2",
        "paymentPayload": {
            "x402Version": 2,
            "accepted": serde_json::to_value(&requirements).unwrap(),
            "payload": Value::Object(scheme_payload),
        },
        "requirements": serde_json::to_value(&requirements).unwrap(),
    })]
}

fn rust_payloads_json() -> String {
    let value = json!({
        "metadata": {
            "fixedClockSeconds": FIXED_CLOCK,
            "fixedKey": format!("0x{FIXED_KEY}"),
            "fixedFacilitatorKey": format!("0x{FIXED_FACILITATOR_KEY}"),
            "fixedEntropyByte": "0x07"
        },
        "payloads": rust_payload_entries(),
    });
    format!("{}\n", serde_json::to_string_pretty(&value).unwrap())
}

fn selector(signature: &str) -> [u8; 4] {
    keccak256(signature.as_bytes())[..4].try_into().unwrap()
}

fn word(value: U256) -> Bytes {
    Bytes::from(value.to_be_bytes::<32>().to_vec())
}

fn settle_selector() -> [u8; 4] {
    selector(
        "settle(((address,uint256),uint256,uint256),uint256,address,(address,address,uint256),bytes)",
    )
}

type UptoSettleParams = (
    ((Address, U256), U256, U256),
    U256,
    Address,
    (Address, Address, U256),
    Bytes,
);

/// The calldata length of an upto `settle` call with a 65-byte signature:
/// 4 selector bytes, a 10-word static head and the dynamic signature tail.
const UPTO_INPUT_LEN: usize = 4 + 320 + 128;

fn input_of_raw(raw: &Bytes) -> Bytes {
    let selector = settle_selector();
    raw.windows(4)
        .position(|window| window == selector)
        .and_then(|index| raw.get(index..index + UPTO_INPUT_LEN))
        .map_or_default(Bytes::copy_from_slice)
}

fn settle_amount(input: &Bytes) -> U256 {
    let (_, amount, _, _, _): UptoSettleParams = SolValue::abi_decode_params(&input[4..]).unwrap();
    amount
}

fn transfer_topic() -> B256 {
    keccak256("Transfer(address,address,uint256)".as_bytes())
}

fn settled_topic() -> B256 {
    keccak256(b"Settled()")
}

fn topic_address(address: Address) -> B256 {
    let mut padded = [0_u8; 32];
    padded[12..].copy_from_slice(address.as_slice());
    B256::from(padded)
}

struct SettleState {
    landed: std::collections::BTreeMap<B256, Bytes>,
}

/// An offline chain that answers every verification read as a healthy chain
/// would, accepts one transaction, and then mines it as a strict ruling-U3-P
/// upto settlement receipt.
struct OfflineChain {
    state: Mutex<SettleState>,
}

impl OfflineChain {
    fn receipt_for(&self, hash: B256) -> Option<Receipt> {
        let input = self.state.lock().unwrap().landed.get(&hash).cloned()?;
        let amount = settle_amount(&input);
        let transfer = Log {
            address: ASSET,
            topics: vec![
                transfer_topic(),
                topic_address(PAYER),
                topic_address(PAY_TO),
            ],
            data: word(amount),
        };
        let settled = Log {
            address: UPTO_PERMIT2_PROXY,
            topics: vec![settled_topic()],
            data: Bytes::new(),
        };
        Some(Receipt {
            status: true,
            from: facilitator_address(),
            to: Some(UPTO_PERMIT2_PROXY),
            block_number: 10,
            logs: vec![settled, transfer],
        })
    }
}

impl Provider for OfflineChain {
    fn chain_id(&self) -> BoxFuture<'_, Result<u64, Fault>> {
        Box::pin(async { Ok(84_532) })
    }
    fn balance(&self, _: Address) -> BoxFuture<'_, Result<U256, Fault>> {
        Box::pin(async { Ok(U256::ZERO) })
    }
    fn code(&self, address: Address) -> BoxFuture<'_, Result<Bytes, Fault>> {
        let code = if address == PAYER {
            Bytes::new()
        } else {
            Bytes::from(vec![1])
        };
        Box::pin(std::future::ready(Ok(code)))
    }

    fn call<'a>(&'a self, request: &'a CallRequest) -> BoxFuture<'a, Result<CallOutcome, Fault>> {
        let selected = request.data.get(..4);
        let outcome = if selected == Some(&selector("balanceOf(address)"))
            || selected == Some(&selector("allowance(address,address)"))
        {
            CallOutcome::Success(word(U256::from(10_000_u64)))
        } else if selected == Some(&selector("nonceBitmap(address,uint256)")) {
            CallOutcome::Success(word(U256::ZERO))
        } else {
            CallOutcome::Success(Bytes::new())
        };
        Box::pin(std::future::ready(Ok(outcome)))
    }

    fn estimate_gas<'a>(
        &'a self,
        _request: &'a CallRequest,
    ) -> BoxFuture<'a, Result<Result<u64, Bytes>, Fault>> {
        Box::pin(std::future::ready(Ok(Ok(50_000))))
    }

    fn fees(&self) -> BoxFuture<'_, Result<FeeData, Fault>> {
        Box::pin(std::future::ready(Ok(FeeData {
            base_fee: Some(1),
            priority_fee: 1,
            gas_price: 1,
        })))
    }

    fn nonce(&self, _account: Address, _pending: bool) -> BoxFuture<'_, Result<u64, Fault>> {
        Box::pin(std::future::ready(Ok(0)))
    }

    fn send_raw<'a>(&'a self, raw: &'a Bytes) -> BoxFuture<'a, Result<SendOutcome, Fault>> {
        let hash = keccak256(raw);
        let input = input_of_raw(raw);
        self.state.lock().unwrap().landed.insert(hash, input);
        Box::pin(std::future::ready(Ok(SendOutcome::Accepted)))
    }

    fn transaction_input(
        &self,
        hash: B256,
    ) -> BoxFuture<'_, Result<Option<(Address, Bytes)>, Fault>> {
        let input = self.state.lock().unwrap().landed.get(&hash).cloned();
        Box::pin(std::future::ready(Ok(
            input.map(|input| (UPTO_PERMIT2_PROXY, input))
        )))
    }

    fn receipt(&self, hash: B256) -> BoxFuture<'_, Result<Option<Receipt>, Fault>> {
        let receipt = self.receipt_for(hash);
        Box::pin(std::future::ready(Ok(receipt)))
    }

    fn block_number(&self) -> BoxFuture<'_, Result<u64, Fault>> {
        Box::pin(std::future::ready(Ok(11)))
    }
}

struct FixedClock;

impl Clock for FixedClock {
    fn now(&self) -> UnixTime {
        UnixTime::from_secs(FIXED_CLOCK)
    }
}

struct NoopSleeper;

impl Sleeper for NoopSleeper {
    fn sleep(&self, _duration: Duration) -> BoxFuture<'_, ()> {
        Box::pin(std::future::ready(()))
    }
}

fn facilitator(chain: Arc<OfflineChain>) -> UptoEvmFacilitator {
    let account = FacilitatorAccount::from_hex(FIXED_FACILITATOR_KEY).unwrap();
    let submitter = AccountSubmitter::new(
        vec![account],
        Arc::<OfflineChain>::clone(&chain),
        FeePolicy {
            max_fee_per_gas: 1_000_000,
            max_priority_fee_per_gas: 1_000_000,
            legacy: false,
        },
        &"eip155:84532".parse().unwrap(),
    )
    .unwrap();
    UptoEvmFacilitator::new(
        "eip155:84532".parse().unwrap(),
        ChainConfig {
            provider: chain,
            confirmations: 1,
            legacy: false,
            max_fee_per_gas: 1_000_000,
            max_priority_fee_per_gas: 1_000_000,
            gas_cap: 1_000_000,
        },
        Arc::new(submitter),
    )
    .unwrap()
}

fn payment_request(entry: &Value, amount: u64) -> PaymentRequest {
    let payment_payload: PaymentPayload =
        serde_json::from_value(entry["paymentPayload"].clone()).unwrap();
    let mut payment_requirements: PaymentRequirements =
        serde_json::from_value(entry["requirements"].clone()).unwrap();
    payment_requirements.amount = amount.into();
    PaymentRequest {
        x402_version: X402Version,
        payment_payload,
        payment_requirements,
    }
}

fn verify_rust(entry: &Value) {
    let chain = Arc::new(OfflineChain {
        state: Mutex::new(SettleState {
            landed: std::collections::BTreeMap::new(),
        }),
    });
    let facilitator = facilitator(chain);
    let request = payment_request(entry, 10_000);
    let verified = block_on(FacilitatorMechanism::verify(
        &facilitator,
        &request,
        &r402_core::mechanism::VerifyContext {
            now: UnixTime::from_secs(FIXED_CLOCK),
        },
    ))
    .unwrap()
    .unwrap();
    assert_eq!(verified.payer.as_deref(), Some(PAYER.to_string().as_str()));
}

fn settle_rust(entry: &Value, amount: u64) -> SettleResponse {
    let chain = Arc::new(OfflineChain {
        state: Mutex::new(SettleState {
            landed: std::collections::BTreeMap::new(),
        }),
    });
    let facilitator = facilitator(chain);
    let clock = Arc::new(FixedClock);
    let ledger = MemoryLedger::new(128, Arc::<FixedClock>::clone(&clock));
    let request = payment_request(entry, amount);
    block_on(settle(
        &request,
        None,
        facilitator.settlement(),
        &ledger,
        clock.as_ref(),
        &NoopSleeper,
        UnixTime::from_secs(FIXED_CLOCK + 30),
        Backoff {
            initial: Duration::from_millis(1),
            max: Duration::from_millis(2),
        },
    ))
    .unwrap()
}

fn assert_payload_round_trip(entry: &Value) {
    let object = entry["paymentPayload"]["payload"].as_object().unwrap();
    let decoded = UptoPermit2Payload::decode(object).unwrap();
    assert_eq!(
        Value::Object(decoded.to_object()),
        entry["paymentPayload"]["payload"]
    );
}

#[test]
fn rust_client_payload_file_is_deterministic() {
    let generated = rust_payloads_json();
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/ximpl/upto-rust-payloads.json"
    );
    if std::env::var("R402_XIMPL_WRITE").ok().as_deref() == Some("1") {
        std::fs::write(path, generated).unwrap();
        return;
    }
    assert_eq!(include_str!("ximpl/upto-rust-payloads.json"), generated);
}

/// req: SCHEME-UPTO-009, SCHEME-UPTO-010, SCHEME-UPTO-015, SCHEME-UPTO-EVM-062, SCHEME-UPTO-EVM-063, SCHEME-UPTO-EVM-064, SCHEME-UPTO-EVM-065, SCHEME-UPTO-EVM-074, SCHEME-UPTO-EVM-082
#[test]
fn typescript_reference_payloads_verify_in_rust() {
    let vectors: Value = serde_json::from_str(include_str!("ximpl/upto-ts-payloads.json")).unwrap();
    assert_eq!(vectors["payloads"].as_array().unwrap().len(), 1);
    for entry in vectors["payloads"].as_array().unwrap() {
        assert_payload_round_trip(entry);
        verify_rust(entry);
    }
}

/// req: SCHEME-UPTO-012, SCHEME-UPTO-013, SCHEME-UPTO-016, SCHEME-UPTO-020, SCHEME-UPTO-021, SCHEME-UPTO-EVM-089, SCHEME-UPTO-EVM-092, SCHEME-UPTO-EVM-093, SCHEME-UPTO-EVM-094, SCHEME-UPTO-EVM-095, SCHEME-UPTO-EVM-096, SCHEME-UPTO-EVM-097, SCHEME-UPTO-EVM-098, SCHEME-UPTO-EVM-121
#[test]
fn typescript_reference_payloads_settle_in_rust() {
    let vectors: Value = serde_json::from_str(include_str!("ximpl/upto-ts-payloads.json")).unwrap();
    for entry in vectors["payloads"].as_array().unwrap() {
        for amount in [10_000_u64, 5_000] {
            let response = settle_rust(entry, amount);
            assert!(
                response.success,
                "upto settle of a typescript payload failed: {response:?}"
            );
            assert_ne!(response.transaction.as_str(), "");
            let expected: r402_core::amount::Amount = amount.to_string().parse().unwrap();
            assert_eq!(
                response.amount,
                Some(expected),
                "the proven receipt amount must equal the requested charge"
            );
        }
    }
}

/// req: SCHEME-UPTO-EVM-062, SCHEME-UPTO-EVM-063, SCHEME-UPTO-EVM-064, SCHEME-UPTO-EVM-065, SCHEME-UPTO-EVM-074
#[test]
fn upstream_reference_facilitator_accepts_rust_payloads() {
    let results: Value =
        serde_json::from_str(include_str!("ximpl/upto-upstream-results.json")).unwrap();
    assert_eq!(results["results"].as_array().unwrap().len(), 1);
    for result in results["results"].as_array().unwrap() {
        assert_eq!(result["valid"], Value::Bool(true), "{result}");
        assert_eq!(result["invalidReason"], Value::Null, "{result}");
    }
}

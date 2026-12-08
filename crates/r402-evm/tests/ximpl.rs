//! Offline cross-implementation exact-EVM vectors.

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
    reason = "vector integration tests use concise panic-driven fixtures"
)]

use std::sync::Arc;

use alloy_primitives::{Address, B256, Bytes, U256, address, keccak256};
use futures_executor::block_on;
use r402_core::BoxFuture;
use r402_core::error::{Fault, FaultKind};
use r402_core::mechanism::{ClientMechanism, PayloadContext};
use r402_core::time::UnixTime;
use r402_core::version::X402Version;
use r402_core::wire::{Object, PaymentPayload, PaymentRequest, PaymentRequirements};
use r402_evm::client::{ExactEvmClient, LocalSigner};
use r402_evm::entropy::Entropy;
use r402_evm::provider::{
    CallOutcome, CallRequest, FeeData, Provider, Receipt, SendOutcome, SendRejection,
};
use r402_evm::submitter::{SignedTx, Submitter, TxRequest};
use r402_evm::verify::{ChainConfig, ExactEvmFacilitator};
use r402_evm::wire::{AssetTransferMethod, ExactEvmPayload};
use serde_json::{Value, json};

const FIXED_CLOCK: u64 = 10_000;
const FIXED_KEY: &str = "0000000000000000000000000000000000000000000000000000000000000002";
const ASSET: Address = address!("036CbD53842c5426634e7929541eC2318f3dCF7e");
const PAY_TO: Address = address!("209693Bc6afc0C5328bA36FaF03C514EF312287C");
const PAYER: Address = address!("2B5AD5c4795c026514f8317c7a215E218DcCD6cF");
const FACILITATOR: Address = address!("000000000000000000000000000000000000fAc1");

struct FixedEntropy;

impl Entropy for FixedEntropy {
    fn fill(&self, out: &mut [u8]) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        out.fill(7);
        Ok(())
    }
}

fn requirements(method: &str) -> PaymentRequirements {
    let mut extra = Object::new();
    extra.insert(
        "assetTransferMethod".to_owned(),
        Value::String(method.to_owned()),
    );
    extra.insert("name".to_owned(), Value::String("USDC".to_owned()));
    extra.insert("version".to_owned(), Value::String("2".to_owned()));
    PaymentRequirements {
        scheme: "exact".parse().unwrap(),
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
    let client = ExactEvmClient::new(signer, FixedEntropy);
    ["eip3009", "permit2"]
        .into_iter()
        .map(|method| {
            let requirements = requirements(method);
            let scheme_payload = block_on(client.create_payload(
                &requirements,
                &PayloadContext {
                    now: UnixTime::from_secs(FIXED_CLOCK),
                    extensions: None,
                },
            ))
            .unwrap()
            .payload;
            json!({
                "id": format!("rust-{method}"),
                "method": method,
                "paymentPayload": {
                    "x402Version": 2,
                    "accepted": serde_json::to_value(&requirements).unwrap(),
                    "payload": Value::Object(scheme_payload),
                },
                "requirements": serde_json::to_value(&requirements).unwrap(),
            })
        })
        .collect()
}

fn rust_payloads_json() -> String {
    let value = json!({
        "metadata": {
            "fixedClockSeconds": FIXED_CLOCK,
            "fixedKey": format!("0x{FIXED_KEY}"),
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

struct OfflineProvider;

impl Provider for OfflineProvider {

    fn chain_id(&self) -> BoxFuture<'_, Result<u64, Fault>> {
        Box::pin(async { Ok(1) })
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
        } else if selected == Some(&selector("authorizationState(address,bytes32)"))
            || selected == Some(&selector("nonceBitmap(address,uint256)"))
        {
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
        Box::pin(std::future::ready(Ok(Ok(1))))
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

    fn send_raw<'a>(&'a self, _raw: &'a Bytes) -> BoxFuture<'a, Result<SendOutcome, Fault>> {
        Box::pin(std::future::ready(Ok(SendOutcome::Accepted)))
    }

    fn transaction_input(
        &self,
        _hash: B256,
    ) -> BoxFuture<'_, Result<Option<(Address, Bytes)>, Fault>> {
        Box::pin(std::future::ready(Ok(None)))
    }

    fn receipt(&self, _hash: B256) -> BoxFuture<'_, Result<Option<Receipt>, Fault>> {
        Box::pin(std::future::ready(Ok(None)))
    }

    fn block_number(&self) -> BoxFuture<'_, Result<u64, Fault>> {
        Box::pin(std::future::ready(Ok(0)))
    }
}

struct VerifyOnlySubmitter;

impl Submitter for VerifyOnlySubmitter {
    fn accounts(&self) -> Vec<Address> {
        vec![FACILITATOR]
    }

    fn chain_id(&self) -> u64 {
        84532
    }

    fn sign<'a>(
        &'a self,
        _request: &'a TxRequest,
        _ctx: &'a r402_core::settlement::SettleContext,
    ) -> BoxFuture<'a, Result<SignedTx, Fault>> {
        Box::pin(std::future::ready(Err(Fault::bare(FaultKind::Task))))
    }

    fn send<'a>(
        &'a self,
        _tx: &'a SignedTx,
        _ctx: &'a r402_core::settlement::SettleContext,
    ) -> BoxFuture<'a, Result<Result<(), SendRejection>, Fault>> {
        Box::pin(std::future::ready(Err(Fault::bare(FaultKind::Task))))
    }
}

fn facilitator() -> ExactEvmFacilitator {
    ExactEvmFacilitator::new(
        "eip155:84532".parse().unwrap(),
        ChainConfig {
            provider: Arc::new(OfflineProvider),
            confirmations: 1,
            legacy: false,
            max_fee_per_gas: 1,
            max_priority_fee_per_gas: 1,
            gas_cap: 1_000_000,
        },
        Arc::new(VerifyOnlySubmitter),
    )
    .unwrap()
}

fn payment_request(entry: &Value) -> PaymentRequest {
    let payment_payload: PaymentPayload =
        serde_json::from_value(entry["paymentPayload"].clone()).unwrap();
    let payment_requirements: PaymentRequirements =
        serde_json::from_value(entry["requirements"].clone()).unwrap();
    PaymentRequest {
        x402_version: X402Version,
        payment_payload,
        payment_requirements,
    }
}

fn verify_rust(entry: &Value) {
    let facilitator = facilitator();
    let request = payment_request(entry);
    let verified = block_on(facilitator.verify(
        &request,
        &r402_core::mechanism::VerifyContext {
            now: UnixTime::from_secs(FIXED_CLOCK),
        },
    ))
    .unwrap()
    .unwrap();
    assert_eq!(verified.payer.as_deref(), Some(PAYER.to_string().as_str()));
}

fn assert_payload_round_trip(entry: &Value) {
    let method = AssetTransferMethod::parse(entry["method"].as_str().unwrap()).unwrap();
    let object = entry["paymentPayload"]["payload"].as_object().unwrap();
    let decoded = ExactEvmPayload::decode(object, method).unwrap();
    assert_eq!(
        Value::Object(decoded.to_object()),
        entry["paymentPayload"]["payload"]
    );
}

/// req: CORE-128, SCHEME-EXACT-EVM-004, SCHEME-EXACT-EVM-005, SCHEME-EXACT-EVM-006, SCHEME-EXACT-EVM-023, SCHEME-EXACT-EVM-024, SCHEME-EXACT-EVM-025
#[test]
fn rust_client_payload_file_is_deterministic() {
    let generated = rust_payloads_json();
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/ximpl/rust-payloads.json"
    );
    if std::env::var("R402_XIMPL_WRITE").ok().as_deref() == Some("1") {
        std::fs::write(path, generated).unwrap();
        return;
    }
    assert_eq!(include_str!("ximpl/rust-payloads.json"), generated);
}

/// req: CORE-128, SCHEME-EXACT-EVM-004, SCHEME-EXACT-EVM-005, SCHEME-EXACT-EVM-006, SCHEME-EXACT-EVM-007, SCHEME-EXACT-EVM-008, SCHEME-EXACT-EVM-009, SCHEME-EXACT-EVM-010, SCHEME-EXACT-EVM-011, SCHEME-EXACT-EVM-023, SCHEME-EXACT-EVM-024, SCHEME-EXACT-EVM-025
#[test]
fn typescript_reference_payloads_verify_in_rust() {
    let vectors: Value = serde_json::from_str(include_str!("ximpl/ts-payloads.json")).unwrap();
    assert_eq!(vectors["payloads"].as_array().unwrap().len(), 2);
    for entry in vectors["payloads"].as_array().unwrap() {
        assert_payload_round_trip(entry);
        verify_rust(entry);
    }
}

/// req: CORE-128
#[test]
fn upstream_reference_facilitator_accepts_rust_payloads() {
    let results: Value = serde_json::from_str(include_str!("ximpl/upstream-results.json")).unwrap();
    assert_eq!(results["results"].as_array().unwrap().len(), 2);
    for result in results["results"].as_array().unwrap() {
        assert_eq!(result["valid"], Value::Bool(true), "{result}");
        assert_eq!(result["invalidReason"], Value::Null, "{result}");
    }
}

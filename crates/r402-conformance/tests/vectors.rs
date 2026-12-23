//! Replays every vendored wire vector according to `vectors/verdicts.json`.

#![allow(
    unused_crate_dependencies,
    reason = "each test binary uses a subset of the dependencies"
)]
#![allow(clippy::tests_outside_test_module, reason = "single vector runner")]
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::unwrap_in_result,
    clippy::panic_in_result_fn,
    clippy::expect_used,
    clippy::panic,
    clippy::missing_assert_message,
    reason = "vector fixtures may panic on failure"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;

use r402_core::error::ErrorCode;
use r402_core::error::{Fault, FaultKind};
use r402_core::header::{self, HeaderValue};
use r402_core::mechanism::{FacilitatorMechanism, VerifyContext};
use r402_core::time::UnixTime;
use r402_core::wire::{
    DecodeError, ExtensionResponses, Extensions, Message, Object, PaymentPayload, PaymentRequest,
    PaymentRequired, SettleResponse, SupportedResponse, VerifyResponse,
};
use r402_evm::error::{ExactEvmError, UptoEvmError};
use r402_evm::wire::{AssetTransferMethod, ExactEvmPayload, UptoPermit2Payload};
use r402_mcp::meta::{
    PAYMENT_META_KEY, PAYMENT_RESPONSE_META_KEY, RequiredProbe, SettlementProbe, attach_payment,
    attach_settlement, payment_required, presented_payment, settlement,
};
use r402_server::Presented;
use r402_svm::error::SvmErrorCode;
use r402_svm::facilitator::{ExactSvmFacilitator, FacilitatorConfig};
use r402_svm::networks::SOLANA_DEVNET;
use r402_svm::provider::{
    Account, Commitment, LatestBlockhash, Provider, Sent, SignatureStatus, Simulation, Submitter,
};
use r402_svm::wire::{ExactSvmExtra, ExactSvmPayload, KindExtra};
use r402_testkit::runtime::ManualRuntime;
use r402_testkit::time::ManualClock;
use rmcp::model::{CallToolRequestParams, CallToolResult, ContentBlock, RequestMetaObject};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use solana_address::Address;
use solana_hash::Hash;

const FILES: [&str; 4] = [
    "sdk-tests-go.json",
    "sdk-tests-py.json",
    "sdk-tests-ts.json",
    "spec-examples.json",
];

#[derive(Debug, Deserialize)]
struct Verdict {
    id: String,
    file: String,
    kind: String,
    #[serde(rename = "type")]
    message: Option<String>,
    header: Option<String>,
    expect: Option<String>,
    code: Option<String>,
    scheme_code: Option<String>,
    outcome: Option<bool>,
    roundtrip: Option<bool>,
    reason: Option<String>,
    disputed: Option<String>,
    differs: Option<String>,
    text_elided: Option<bool>,
    svm: Option<String>,
    svm_code: Option<String>,
    upstream_code: Option<String>,
}

fn load(name: &str) -> String {
    let path = format!("{}/vectors/{name}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"))
}

fn vectors() -> BTreeMap<(String, String), Value> {
    let mut all = BTreeMap::new();
    for file in FILES {
        let data: Value = serde_json::from_str(&load(file)).unwrap();
        for vector in data["vectors"].as_array().unwrap() {
            let id = vector["id"].as_str().unwrap().to_owned();
            assert!(
                all.insert((file.to_owned(), id.clone()), vector.clone())
                    .is_none(),
                "duplicate vector {id}"
            );
        }
    }
    all
}

fn roundtrip<T: Message + PartialEq + std::fmt::Debug>(message: &T) {
    let json = serde_json::to_vec(message).unwrap();
    let again =
        T::from_json(&json).unwrap_or_else(|e| panic!("re-decoding our own encoding failed: {e}"));
    assert_eq!(&again, message, "serialisation round trip");
    let text = String::from_utf8(json).unwrap();
    assert!(
        !text.contains(":null"),
        "serialisation emitted null: {text}"
    );
}

fn decode_as<T: Message + PartialEq + std::fmt::Debug>(bytes: &[u8]) -> Result<Value, DecodeError> {
    T::from_json(bytes).map(|message| {
        roundtrip(&message);
        serde_json::to_value(&message).unwrap()
    })
}

fn decode(message: &str, bytes: &[u8]) -> Result<Value, DecodeError> {
    match message {
        "PaymentRequired" => decode_as::<PaymentRequired>(bytes),
        "PaymentRequirements" => decode_requirements(bytes),
        "PaymentPayload" => decode_as::<PaymentPayload>(bytes),
        "PaymentRequest" => decode_as::<PaymentRequest>(bytes),
        "VerifyResponse" => decode_as::<VerifyResponse>(bytes),
        "SettleResponse" => decode_as::<SettleResponse>(bytes),
        "SupportedResponse" => decode_as::<SupportedResponse>(bytes),
        other => panic!("no decoder for {other}"),
    }
}

fn decode_requirements(bytes: &[u8]) -> Result<Value, DecodeError> {
    // PaymentRequirements is not a top-level message: it is replayed as the
    // requirements of a facilitator request around a fixed valid payload,
    // so its failures carry the code a facilitator answers with.
    let requirements: Value = serde_json::from_slice(bytes).unwrap();
    let request = serde_json::json!({
        "x402Version": 2,
        "paymentPayload": serde_json::from_str::<Value>(PAYLOAD).unwrap(),
        "paymentRequirements": requirements,
    });
    PaymentRequest::from_json(&serde_json::to_vec(&request).unwrap()).map(|r| {
        roundtrip(&r);
        serde_json::to_value(r.payment_requirements).unwrap()
    })
}

const PAYLOAD: &str = r#"{"x402Version":2,"accepted":{"scheme":"exact","network":"eip155:84532","amount":"10000","asset":"0x036CbD53842c5426634e7929541eC2318f3dCF7e","payTo":"0x209693Bc6afc0C5328bA36FaF03C514EF312287C","maxTimeoutSeconds":60},"payload":{}}"#;

fn decode_header_as<T: HeaderValue + PartialEq + std::fmt::Debug>(
    value: &str,
) -> Result<(Value, String), DecodeError> {
    header::decode::<T>(value).map(|message| {
        roundtrip(&message);
        let encoded = header::encode(&message).unwrap();
        let again: T = header::decode(&encoded).unwrap();
        assert_eq!(again, message, "header round trip");
        (serde_json::to_value(&message).unwrap(), encoded)
    })
}

fn decode_header(name: &str, value: &str) -> Result<(Value, String), DecodeError> {
    match name {
        n if n == PaymentRequired::NAME => decode_header_as::<PaymentRequired>(value),
        n if n == PaymentPayload::NAME => decode_header_as::<PaymentPayload>(value),
        n if n == SettleResponse::NAME => decode_header_as::<SettleResponse>(value),
        n if n == ExtensionResponses::NAME => decode_header_as::<ExtensionResponses>(value),
        other => panic!("no header {other}"),
    }
}

fn check_verdict<T>(verdict: &Verdict, result: Result<T, DecodeError>) -> Option<T> {
    let expect = verdict.expect.as_deref().unwrap();
    match (expect, result) {
        ("accept", Ok(value)) => Some(value),
        ("accept", Err(error)) => panic!(
            "{}: expected accept, got {error} ({})",
            verdict.id,
            error.code()
        ),
        ("reject", Ok(_)) => panic!("{}: expected reject, decoded", verdict.id),
        ("reject", Err(error)) => {
            let expected = verdict.code.as_deref().unwrap();
            assert_eq!(
                error.code().as_str(),
                expected,
                "{}: wrong code ({error})",
                verdict.id
            );
            None
        }
        (other, _) => panic!("{}: bad expectation {other}", verdict.id),
    }
}

fn check_outcome(verdict: &Verdict, decoded: &Value) {
    let Some(outcome) = verdict.outcome else {
        return;
    };
    let (flag, reason) = if decoded.get("isValid").is_some() {
        ("isValid", "invalidReason")
    } else {
        ("success", "errorReason")
    };
    assert_eq!(
        decoded[flag].as_bool(),
        Some(outcome),
        "{}: outcome flag",
        verdict.id
    );
    if let Some(code) = &verdict.code {
        assert_eq!(
            decoded[reason].as_str(),
            Some(code.as_str()),
            "{}: reason",
            verdict.id
        );
        assert!(
            ErrorCode::from_str(code).is_ok(),
            "{}: {code} is not in the core table",
            verdict.id
        );
    }
    if let Some(code) = &verdict.scheme_code {
        assert_eq!(
            decoded[reason].as_str(),
            Some(code.as_str()),
            "{}: reason",
            verdict.id
        );
        assert!(
            ErrorCode::from_str(code).is_err(),
            "{}: {code} is a core code",
            verdict.id
        );
    }
}

fn parse<T: DeserializeOwned>(value: &Value) -> Result<T, serde_json::Error> {
    T::deserialize(value)
}

/// req: SCHEME-EXACT-SVM-020
/// req: SCHEME-EXACT-SVM-021
/// req: SCHEME-EXACT-SVM-022
/// req: SCHEME-EXACT-SVM-024
/// req: SCHEME-EXACT-SVM-026
/// req: SCHEME-EXACT-SVM-028
/// req: SCHEME-EXACT-SVM-032
/// req: SCHEME-EXACT-SVM-034
/// req: SCHEME-EXACT-SVM-035
/// req: SCHEME-EXACT-SVM-038
/// req: SCHEME-EXACT-SVM-041
/// req: SCHEME-EXACT-SVM-042
/// req: SCHEME-EXACT-SVM-043
/// req: SCHEME-EXACT-SVM-044
/// req: SCHEME-EXACT-SVM-055
/// req: SCHEME-EXACT-SVM-056
/// req: SCHEME-EXACT-SVM-161
/// req: SCHEME-EXACT-SVM-162
/// req: SCHEME-EXACT-SVM-163
/// req: SCHEME-EXACT-SVM-164
#[test]
fn every_vector_is_replayed_or_listed() {
    let vectors = vectors();
    let verdicts: Vec<Verdict> = serde_json::from_str(&load("verdicts.json")).unwrap();
    let mut seen = BTreeSet::new();
    for verdict in &verdicts {
        let key = (verdict.file.clone(), verdict.id.clone());
        assert!(
            vectors.contains_key(&key),
            "verdict for unknown vector {key:?}"
        );
        assert!(seen.insert(key), "two verdicts for {}", verdict.id);
    }
    assert_eq!(seen.len(), vectors.len(), "vectors without a verdict");

    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    let mut failures = Vec::new();
    for verdict in &verdicts {
        let vector = &vectors[&(verdict.file.clone(), verdict.id.clone())];
        let replay = std::panic::catch_unwind(|| replay(verdict, vector));
        if let Err(panic) = replay {
            let message = panic
                .downcast_ref::<String>()
                .cloned()
                .unwrap_or_else(|| format!("{}: panicked", verdict.id));
            failures.push(message);
        }
        *counts
            .entry(if verdict.kind == "excluded" {
                "excluded"
            } else {
                "replayed"
            })
            .or_default() += 1;
        if verdict.disputed.is_some() {
            *counts.entry("disputed").or_default() += 1;
        }
        if verdict.differs.is_some() {
            *counts.entry("differs").or_default() += 1;
        }
    }
    println!("vectors: {} total, {counts:?}", verdicts.len());
    assert!(
        failures.is_empty(),
        "{} vectors failed:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

fn replay_exact_evm_payload(verdict: &Verdict, vector: &Value) {
    assert_eq!(
        verdict.expect.as_deref(),
        Some("accept"),
        "{}: exact-EVM payload verdict",
        verdict.id
    );
    let json = &vector["json"];
    let method = json["accepted"]
        .get("extra")
        .and_then(|extra| extra.get("assetTransferMethod"))
        .and_then(Value::as_str)
        .map_or(AssetTransferMethod::Eip3009, |method| {
            AssetTransferMethod::parse(method).unwrap()
        });
    let payload_object = json["payload"].as_object().unwrap();
    let decoded = ExactEvmPayload::decode(payload_object, method)
        .unwrap_or_else(|error| panic!("{}: exact-EVM payload rejected: {error:?}", verdict.id));
    let ExactEvmPayload::Eip3009(payload) = decoded else {
        panic!("{}: SPEC-SCHEME-EXACT-EVM-001 is not EIP-3009", verdict.id)
    };
    assert_eq!(
        payload.signature.len(),
        65,
        "{}: signature length",
        verdict.id
    );
    assert_eq!(
        payload.authorization.from.to_string(),
        "0x857b06519E91e3A54538791bDbb0E22373e36b66"
    );
    assert_eq!(
        payload.authorization.to.to_string(),
        "0x209693Bc6afc0C5328bA36FaF03C514EF312287C"
    );
    assert_eq!(payload.authorization.value.to_string(), "10000");
    assert_eq!(payload.authorization.valid_after.to_string(), "1740672089");
    assert_eq!(payload.authorization.valid_before.to_string(), "1740672154");
    assert_eq!(
        payload.authorization.nonce.to_string(),
        "0xf3746613c2d920b5fdabc0856f2aeb2d4f88ee6037b8cc5d04a71a4462f13480"
    );
}

fn replay_upto_permit2_payload(verdict: &Verdict, vector: &Value) {
    let payload_object = vector["json"]["payload"]
        .as_object()
        .unwrap_or_else(|| panic!("{}: upto vector has no payload object", verdict.id));
    let decoded = UptoPermit2Payload::decode(payload_object);
    match verdict.expect.as_deref().unwrap() {
        "accept" => {
            let payload = decoded.unwrap_or_else(|error| {
                panic!("{}: upto-EVM payload rejected: {error:?}", verdict.id)
            });
            assert_eq!(
                payload.to_object(),
                *payload_object,
                "{}: canonical serialisation differs",
                verdict.id
            );
        }
        "reject" => {
            let Err(rejection) = decoded else {
                panic!(
                    "{}: expected an upto-EVM payload rejection, decoded",
                    verdict.id
                );
            };
            assert_eq!(
                rejection.code(),
                ErrorCode::InvalidPayload.as_str(),
                "{}: upto-EVM payload rejections use the core invalid_payload code",
                verdict.id
            );
        }
        other => panic!("{}: bad upto-EVM payload expectation {other}", verdict.id),
    }
}

fn reference_evm_codes() -> BTreeSet<String> {
    #[derive(Deserialize)]
    struct Codes {
        reference_codes: Vec<ReferenceCode>,
    }
    #[derive(Deserialize)]
    struct ReferenceCode {
        code: String,
    }
    let mut out = BTreeSet::new();
    for bytes in [
        include_str!("../requirements/evm-codes.json"),
        include_str!("../requirements/upto-evm-codes.json"),
    ] {
        let codes: Codes = serde_json::from_str(bytes).unwrap();
        out.extend(codes.reference_codes.into_iter().map(|code| code.code));
    }
    out
}

fn replay_exact_evm_outcome(verdict: &Verdict, vector: &Value) {
    let json = &vector["json"];
    let (flag, reason_field) = if json.get("isValid").is_some() {
        ("isValid", "invalidReason")
    } else {
        ("success", "errorReason")
    };
    assert_eq!(
        json[flag].as_bool(),
        verdict.outcome,
        "{}: exact-EVM outcome flag",
        verdict.id
    );
    let Some(code) = &verdict.scheme_code else {
        assert!(
            verdict.outcome == Some(true),
            "{}: negative outcome without a code",
            verdict.id
        );
        return;
    };
    assert_eq!(
        json[reason_field].as_str(),
        Some(code.as_str()),
        "{}: exact-EVM outcome reason",
        verdict.id
    );
    if ExactEvmError::parse(code).is_ok()
        || UptoEvmError::parse(code).is_ok()
        || ErrorCode::from_str(code).is_ok()
    {
        return;
    }
    assert!(
        reference_evm_codes().contains(code),
        "{}: {code} is neither an r402-evm code nor a vendored reference code",
        verdict.id
    );
    assert!(
        verdict
            .differs
            .as_deref()
            .is_some_and(|reason| !reason.is_empty()),
        "{}: reference-only code {code} has no named divergence",
        verdict.id
    );
}

fn assert_svm_wire_code(verdict: &Verdict) {
    let Some(code) = &verdict.svm_code else {
        return;
    };
    assert!(
        SvmErrorCode::from_str(code).is_ok() || ErrorCode::from_str(code).is_ok(),
        "{}: {code} is not a code r402 emits",
        verdict.id
    );
}

fn object_at<'a>(value: &'a Value, path: &[&str], id: &str) -> &'a Object {
    let mut at = value;
    for key in path {
        at = &at[*key];
    }
    at.as_object()
        .unwrap_or_else(|| panic!("{id}: missing object"))
}

fn check_svm_extra(verdict: &Verdict, vector: &Value) {
    if verdict.svm.as_deref() != Some("extra") {
        return;
    }
    match verdict.message.as_deref().unwrap() {
        "PaymentRequirements" => {
            let extra = object_at(&vector["json"], &["extra"], &verdict.id);
            ExactSvmExtra::parse(Some(extra))
                .unwrap_or_else(|e| panic!("{}: requirements extra: {}", verdict.id, e.code()));
        }
        "PaymentPayload" => {
            let extra = object_at(&vector["json"], &["accepted", "extra"], &verdict.id);
            ExactSvmExtra::parse(Some(extra))
                .unwrap_or_else(|e| panic!("{}: accepted extra: {}", verdict.id, e.code()));
            let payload = object_at(&vector["json"], &["payload"], &verdict.id);
            ExactSvmPayload::from_object(payload)
                .unwrap_or_else(|e| panic!("{}: payload: {}", verdict.id, e.code()));
        }
        other => panic!("{}: svm extra on {other}", verdict.id),
    }
}

struct FaultProvider;

const fn chain_fault() -> Fault {
    Fault::bare(FaultKind::Network)
}

impl Provider for FaultProvider {
    fn genesis_hash(&self) -> r402_core::BoxFuture<'_, Result<Hash, Fault>> {
        Box::pin(async { Err(chain_fault()) })
    }

    fn balance<'a>(
        &'a self,
        _address: &'a Address,
    ) -> r402_core::BoxFuture<'a, Result<u64, Fault>> {
        Box::pin(async { Err(chain_fault()) })
    }

    fn account<'a>(
        &'a self,
        _address: &'a Address,
    ) -> r402_core::BoxFuture<'a, Result<Option<Account>, Fault>> {
        Box::pin(async { Err(chain_fault()) })
    }

    fn latest_blockhash(&self) -> r402_core::BoxFuture<'_, Result<LatestBlockhash, Fault>> {
        Box::pin(async { Err(chain_fault()) })
    }

    fn block_height(
        &self,
        _commitment: Commitment,
    ) -> r402_core::BoxFuture<'_, Result<u64, Fault>> {
        Box::pin(async { Err(chain_fault()) })
    }

    fn simulate<'a>(
        &'a self,
        _transaction: &'a [u8],
        _sig_verify: bool,
    ) -> r402_core::BoxFuture<'a, Result<Simulation, Fault>> {
        Box::pin(async { Err(chain_fault()) })
    }

    fn signature_status<'a>(
        &'a self,
        _signature: &'a solana_signature::Signature,
    ) -> r402_core::BoxFuture<'a, Result<Option<SignatureStatus>, Fault>> {
        Box::pin(async { Err(chain_fault()) })
    }
}

struct FaultSubmitter {
    fee_payers: Vec<Address>,
}

impl Submitter for FaultSubmitter {
    fn fee_payers(&self) -> &[Address] {
        &self.fee_payers
    }

    fn sign<'a>(
        &'a self,
        _fee_payer: &'a Address,
        _message: &'a [u8],
    ) -> r402_core::BoxFuture<'a, Result<solana_signature::Signature, Fault>> {
        Box::pin(async { Err(chain_fault()) })
    }

    fn send<'a>(&'a self, _transaction: &'a [u8]) -> r402_core::BoxFuture<'a, Result<Sent, Fault>> {
        Box::pin(async { Err(chain_fault()) })
    }
}

fn svm_facilitator() -> (ExactSvmFacilitator, Address) {
    let fee_payer = Address::from_str_const("EwWqGE4ZFKLofuestmU4LDdK7XM1N4ALgdZccwYugwGd");
    let clock = std::sync::Arc::new(ManualClock::new(UnixTime::from_secs(1_000_000)));
    let facilitator = ExactSvmFacilitator::new(
        SOLANA_DEVNET.parse().unwrap(),
        std::sync::Arc::new(FaultProvider),
        std::sync::Arc::new(FaultSubmitter {
            fee_payers: vec![fee_payer],
        }),
        clock,
        FacilitatorConfig::default(),
    )
    .unwrap();
    (facilitator, fee_payer)
}

fn svm_reject_request(verdict: &Verdict, vector: &Value, fee_payer: &Address) -> PaymentRequest {
    let mut payload = vector["json"].clone();
    let mut requirements = payload["accepted"].clone();
    if verdict.id == "TS-0054" {
        requirements["scheme"] = Value::String("exact".to_owned());
    }
    if verdict.id == "TS-0057" {
        payload["accepted"]["extra"]["feePayer"] = Value::String(fee_payer.to_string());
        requirements["extra"]["feePayer"] = Value::String(fee_payer.to_string());
        // The upstream placeholder payTo is not a Solana address either;
        // use a valid one so the replay reaches the asserted transaction decode.
        let pay_to = "2wKupLR9q6wXYppw8Gr2NvWxKBUqm4PPJKkQfoxHDBg4";
        payload["accepted"]["payTo"] = Value::String(pay_to.to_owned());
        requirements["payTo"] = Value::String(pay_to.to_owned());
    }
    let body = serde_json::json!({
        "x402Version": 2,
        "paymentPayload": payload,
        "paymentRequirements": requirements,
    });
    PaymentRequest::from_json(&serde_json::to_vec(&body).unwrap())
        .unwrap_or_else(|e| panic!("{}: synthetic request does not decode: {e}", verdict.id))
}

fn check_svm_reject(verdict: &Verdict, vector: &Value) {
    let (facilitator, fee_payer) = svm_facilitator();
    let request = svm_reject_request(verdict, vector, &fee_payer);
    let clock = ManualClock::new(UnixTime::from_secs(1_000_000));
    let runtime = ManualRuntime::new(std::sync::Arc::new(clock));
    let ctx = VerifyContext {
        now: UnixTime::from_secs(1_000_000),
    };
    let answer = runtime.block_on(async move { facilitator.verify(&request, &ctx).await });
    let inner = answer
        .unwrap_or_else(|e| panic!("{}: verify faulted before a chain call: {e}", verdict.id));
    let Err(rejection) = inner else {
        panic!("{}: verify accepted", verdict.id);
    };
    assert_eq!(
        rejection.code(),
        verdict.code.as_deref().unwrap(),
        "{}: wrong rejection",
        verdict.id
    );
}

fn mcp_result(verdict: &Verdict, vector: &Value) -> CallToolResult {
    let value = vector["json"]
        .get("result")
        .unwrap_or_else(|| &vector["json"]);
    serde_json::from_value(value.clone()).unwrap_or_else(|e| {
        panic!(
            "{}: MCP result does not decode as CallToolResult: {e}",
            verdict.id
        )
    })
}

fn mcp_meta(verdict: &Verdict, vector: &Value) -> RequestMetaObject {
    let params = vector["json"]
        .get("params")
        .unwrap_or_else(|| &vector["json"]);
    let meta = params
        .get("_meta")
        .unwrap_or_else(|| panic!("{}: MCP vector has no params _meta", verdict.id));
    serde_json::from_value(meta.clone())
        .unwrap_or_else(|e| panic!("{}: MCP meta does not decode: {e}", verdict.id))
}

fn first_mcp_text(result: &CallToolResult) -> Option<&str> {
    match result.content.first() {
        Some(ContentBlock::Text(text)) => Some(text.text.as_str()),
        _ => None,
    }
}

fn replay_mcp_payment(verdict: &Verdict, vector: &Value) {
    let meta = mcp_meta(verdict, vector);
    let carried = meta
        .get(PAYMENT_META_KEY)
        .unwrap_or_else(|| panic!("{}: missing payment meta", verdict.id));
    match (verdict.expect.as_deref().unwrap(), presented_payment(&meta)) {
        ("accept", Presented::Payload(payload)) => {
            roundtrip(&payload);
            assert_eq!(
                serde_json::to_value(&payload).unwrap(),
                *carried,
                "{}: payment payload canonical value",
                verdict.id
            );
            let mut params = CallToolRequestParams::new("replay");
            attach_payment(&mut params, &payload).unwrap();
            assert_eq!(
                params.meta.as_ref().unwrap().get(PAYMENT_META_KEY),
                Some(carried),
                "{}: payment re-attach",
                verdict.id
            );
        }
        ("accept", other) => panic!("{}: expected payment payload, got {other:?}", verdict.id),
        ("reject", Presented::Malformed(code)) => assert_eq!(
            code.as_str(),
            verdict.code.as_deref().unwrap(),
            "{}: wrong payment rejection",
            verdict.id
        ),
        ("reject", other) => panic!("{}: expected malformed payment, got {other:?}", verdict.id),
        (other, _) => panic!("{}: bad MCP payment expectation {other}", verdict.id),
    }
}

fn replay_mcp_required(verdict: &Verdict, vector: &Value) {
    let result = mcp_result(verdict, vector);
    let structured = result
        .structured_content
        .as_ref()
        .unwrap_or_else(|| panic!("{}: missing structuredContent", verdict.id));
    match (
        verdict.expect.as_deref().unwrap(),
        payment_required(&result),
    ) {
        ("accept", RequiredProbe::Required(required)) => {
            roundtrip(&required);
            assert_eq!(
                serde_json::to_value(&required).unwrap(),
                *structured,
                "{}: payment-required canonical value",
                verdict.id
            );
            let text = first_mcp_text(&result);
            if verdict.text_elided == Some(true) {
                assert!(
                    text.is_some_and(|text| text.contains("[...]")),
                    "{}: elided text marker",
                    verdict.id
                );
            } else if let Some(text) = text {
                assert_eq!(
                    serde_json::from_str::<Value>(text).unwrap(),
                    *structured,
                    "{}: structured/text identity",
                    verdict.id
                );
            }
        }
        ("accept", other) => panic!(
            "{}: expected payment-required offer, got {other:?}",
            verdict.id
        ),
        ("reject", RequiredProbe::Malformed(error)) => assert_eq!(
            error.code().as_str(),
            verdict.code.as_deref().unwrap(),
            "{}: wrong payment-required rejection",
            verdict.id
        ),
        ("reject", other) => panic!("{}: expected malformed offer, got {other:?}", verdict.id),
        (other, _) => panic!("{}: bad MCP required expectation {other}", verdict.id),
    }
}

fn replay_mcp_settlement(verdict: &Verdict, vector: &Value) {
    let result = mcp_result(verdict, vector);
    let carried = result
        .meta
        .as_ref()
        .and_then(|meta| meta.get(PAYMENT_RESPONSE_META_KEY))
        .unwrap_or_else(|| panic!("{}: missing settlement meta", verdict.id));
    match (verdict.expect.as_deref().unwrap(), settlement(&result)) {
        ("accept", SettlementProbe::Receipt(receipt)) => {
            roundtrip(&receipt);
            assert_eq!(
                serde_json::to_value(&receipt).unwrap(),
                *carried,
                "{}: settlement canonical value",
                verdict.id
            );
            let mut attached = result.clone();
            attached.meta = None;
            attach_settlement(&mut attached, &receipt).unwrap();
            assert_eq!(
                attached
                    .meta
                    .as_ref()
                    .and_then(|meta| meta.get(PAYMENT_RESPONSE_META_KEY)),
                Some(carried),
                "{}: settlement re-attach",
                verdict.id
            );
        }
        ("accept", other) => panic!("{}: expected settlement receipt, got {other:?}", verdict.id),
        ("reject", SettlementProbe::Malformed(error)) => assert_eq!(
            error.code().as_str(),
            verdict.code.as_deref().unwrap(),
            "{}: wrong settlement rejection",
            verdict.id
        ),
        ("reject", other) => panic!("{}: expected malformed receipt, got {other:?}", verdict.id),
        (other, _) => panic!("{}: bad MCP settlement expectation {other}", verdict.id),
    }
}

fn replay(verdict: &Verdict, vector: &Value) {
    match verdict.kind.as_str() {
        "excluded" => assert!(
            verdict.reason.as_deref().is_some_and(|r| !r.is_empty()),
            "{}: no reason",
            verdict.id
        ),
        "decode" => {
            let bytes = serde_json::to_vec(&vector["json"]).unwrap();
            let message = verdict.message.as_deref().unwrap();
            if let Some(decoded) = check_verdict(verdict, decode(message, &bytes)) {
                check_outcome(verdict, &decoded);
                check_svm_extra(verdict, vector);
            }
            assert_svm_wire_code(verdict);
        }
        "header" => {
            let value = vector["header"]["value"].as_str().unwrap();
            let name = verdict.header.as_deref().unwrap();
            if let Some((decoded, encoded)) = check_verdict(verdict, decode_header(name, value))
                && verdict.roundtrip == Some(true)
            {
                assert_eq!(
                    decoded, vector["json"],
                    "{}: decoded value differs from the spec block",
                    verdict.id
                );
                let again = decode_header(name, &encoded).unwrap().0;
                assert_eq!(
                    again, vector["json"],
                    "{}: our encoding decodes differently",
                    verdict.id
                );
            }
        }
        "code" => {
            check_outcome(verdict, &vector["json"]);
            assert_svm_wire_code(verdict);
        }
        "mcp_payment" => replay_mcp_payment(verdict, vector),
        "mcp_required" => replay_mcp_required(verdict, vector),
        "mcp_settlement" => replay_mcp_settlement(verdict, vector),
        "evm_payload" => replay_exact_evm_payload(verdict, vector),
        "upto_payload" => replay_upto_permit2_payload(verdict, vector),
        "evm_outcome" => replay_exact_evm_outcome(verdict, vector),
        "svm_payload" => {
            // The specification's transaction placeholder is not a decodable
            // Solana transaction; the vector replays the payload object shape.
            let object = object_at(&vector["json"], &[], &verdict.id);
            ExactSvmPayload::from_object(object)
                .unwrap_or_else(|e| panic!("{}: payload shape: {}", verdict.id, e.code()));
        }
        "svm_kind_extra" => {
            let object = object_at(&vector["json"], &["extra"], &verdict.id);
            let kind = KindExtra::parse(Some(object))
                .unwrap_or_else(|e| panic!("{}: kind extra: {}", verdict.id, e.code()));
            assert_eq!(
                kind.fee_payer.to_string(),
                "EwWqGE4ZFKLofuestmU4LDdK7XM1N4ALgdZccwYugwGd",
                "{}: feePayer",
                verdict.id
            );
            assert_eq!(usize::from(kind.max_splits), 8, "{}: maxSplits", verdict.id);
            assert!(
                kind.ata_creation_sponsored,
                "{}: ataCreationSponsored",
                verdict.id
            );
        }
        "svm_code" => {
            assert_svm_wire_code(verdict);
            assert_eq!(
                vector["json"]["errorReason"].as_str(),
                Some(verdict.upstream_code.as_deref().unwrap()),
                "{}: fragment reason",
                verdict.id
            );
        }
        "svm_reject" => check_svm_reject(verdict, vector),
        "extensions" => {
            let parsed = parse::<Extensions>(&vector["json"]);
            assert!(parsed.is_ok(), "{}: {parsed:?}", verdict.id);
        }
        other => panic!("{}: unknown kind {other}", verdict.id),
    }
}

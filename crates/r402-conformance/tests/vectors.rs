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
use r402_core::header::{self, HeaderValue};
use r402_core::wire::{
    DecodeError, ExtensionResponses, Extensions, Message, PaymentPayload, PaymentRequest,
    PaymentRequired, SettleResponse, SupportedResponse, VerifyResponse,
};
use r402_evm::error::ExactEvmError;
use r402_evm::wire::{AssetTransferMethod, ExactEvmPayload};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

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

fn reference_evm_codes() -> BTreeSet<String> {
    #[derive(Deserialize)]
    struct Codes {
        reference_codes: Vec<ReferenceCode>,
    }
    #[derive(Deserialize)]
    struct ReferenceCode {
        code: String,
    }
    let codes: Codes =
        serde_json::from_str(include_str!("../requirements/evm-codes.json")).unwrap();
    codes
        .reference_codes
        .into_iter()
        .map(|code| code.code)
        .collect()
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
    if ExactEvmError::parse(code).is_ok() || ErrorCode::from_str(code).is_ok() {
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
            }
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
        "code" => check_outcome(verdict, &vector["json"]),
        "evm_payload" => replay_exact_evm_payload(verdict, vector),
        "evm_outcome" => replay_exact_evm_outcome(verdict, vector),
        "extensions" => {
            let parsed = parse::<Extensions>(&vector["json"]);
            assert!(parsed.is_ok(), "{}: {parsed:?}", verdict.id);
        }
        other => panic!("{}: unknown kind {other}", verdict.id),
    }
}

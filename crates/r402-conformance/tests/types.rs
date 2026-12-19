//! Core specification §5 and §7: the wire types and their field tables.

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
    clippy::shadow_unrelated,
    clippy::indexing_slicing,
    reason = "test assertions"
)]

mod common;

use common::{
    bytes, payment_payload, payment_request, payment_required, requirements, settle_success,
    supported, with, without,
};
use r402_core::error::{ErrorCode, Rejection};
use r402_core::wire::{
    Message, PaymentPayload, PaymentRequest, PaymentRequired, ResourceInfo, ResourceInfoError,
    SettleResponse, SupportedResponse, VerifyResponse,
};
use serde_json::{Value, json};

fn code<T: Message + std::fmt::Debug>(value: &Value) -> ErrorCode {
    T::from_json(&bytes(value)).unwrap_err().code()
}

fn reencoded<T: Message>(value: &Value) -> Value {
    serde_json::to_value(T::from_json(&bytes(value)).unwrap()).unwrap()
}

/// req: CORE-014
/// req: CORE-015
#[test]
fn one_set_of_types_for_every_scheme() {
    for scheme in ["exact", "upto", "batch-settlement", "some-future-scheme"] {
        let value = with(payment_payload(), &["accepted", "scheme"], json!(scheme));
        let payload = PaymentPayload::from_json(&bytes(&value)).unwrap();
        assert_eq!(payload.accepted.scheme.as_str(), scheme);
        assert_eq!(
            serde_json::to_value(&payload.payload).unwrap(),
            value["payload"],
            "scheme data is carried verbatim"
        );
    }
}

/// req: CORE-016
/// req: CORE-019
/// req: CORE-021
/// req: CORE-022
/// req: CORE-024
#[test]
fn payment_required_fields() {
    let required = PaymentRequired::from_json(&bytes(&payment_required())).unwrap();
    assert_eq!(required.accepts.len(), 1);
    for field in ["x402Version", "resource", "accepts"] {
        assert_eq!(
            code::<PaymentRequired>(&without(payment_required(), &[field])),
            ErrorCode::InvalidPayload,
            "{field}"
        );
    }
    assert_eq!(
        code::<PaymentRequired>(&with(payment_required(), &["x402Version"], json!(1))),
        ErrorCode::InvalidX402Version
    );
    assert_eq!(
        code::<PaymentRequired>(&with(payment_required(), &["x402Version"], json!("2"))),
        ErrorCode::InvalidX402Version
    );
    assert_eq!(
        code::<PaymentRequired>(&with(payment_required(), &["accepts"], json!([]))),
        ErrorCode::InvalidPayload
    );
    assert_eq!(
        code::<PaymentRequired>(&with(payment_required(), &["accepts"], json!({}))),
        ErrorCode::InvalidPayload
    );
}

/// req: CORE-020
/// req: CORE-023
#[test]
fn payment_required_optional_fields() {
    let bare = without(without(payment_required(), &["error"]), &["extensions"]);
    let decoded = PaymentRequired::from_json(&bytes(&bare)).unwrap();
    assert_eq!((decoded.error, decoded.extensions), (None, None));
    let nulls = with(
        with(payment_required(), &["error"], Value::Null),
        &["extensions"],
        Value::Null,
    );
    assert_eq!(
        reencoded::<PaymentRequired>(&nulls),
        bare,
        "null reads as absent and is never emitted"
    );
    assert_eq!(
        code::<PaymentRequired>(&with(payment_required(), &["error"], json!(7))),
        ErrorCode::InvalidPayload
    );
}

/// req: CORE-025
/// req: CORE-026
/// req: CORE-027
/// req: CORE-028
/// req: CORE-029
/// req: CORE-030
/// req: CORE-031
#[test]
fn payment_requirements_fields() {
    let request =
        |requirements: Value| with(payment_request(), &["paymentRequirements"], requirements);
    for field in [
        "scheme",
        "network",
        "amount",
        "asset",
        "payTo",
        "maxTimeoutSeconds",
    ] {
        assert_eq!(
            code::<PaymentRequest>(&request(without(requirements(), &[field]))),
            ErrorCode::InvalidPaymentRequirements,
            "missing {field}"
        );
    }
    for (field, bad) in [
        ("scheme", json!("")),
        ("network", json!("base-sepolia")),
        ("amount", json!(10000)),
        ("amount", json!("1e4")),
        ("asset", json!("")),
        ("payTo", json!(null)),
        ("maxTimeoutSeconds", json!("60")),
        ("maxTimeoutSeconds", json!(0)),
        ("extra", json!("not an object")),
    ] {
        assert_eq!(
            code::<PaymentRequest>(&request(with(requirements(), &[field], bad.clone()))),
            ErrorCode::InvalidPaymentRequirements,
            "{field} = {bad}"
        );
    }
    let decoded =
        PaymentRequest::from_json(&bytes(&request(without(requirements(), &["extra"])))).unwrap();
    assert_eq!(decoded.payment_requirements.extra, None);
}

/// req: CORE-032
/// req: CORE-033
/// req: CORE-034
#[test]
fn resource_info_fields() {
    assert_eq!(
        code::<PaymentRequired>(&without(payment_required(), &["resource", "url"])),
        ErrorCode::InvalidPayload
    );
    assert_eq!(
        code::<PaymentRequired>(&with(payment_required(), &["resource", "url"], json!(""))),
        ErrorCode::InvalidPayload
    );
    let bare = json!({"url": "https://api.example.com/x"});
    let decoded =
        PaymentRequired::from_json(&bytes(&with(payment_required(), &["resource"], bare))).unwrap();
    assert_eq!(
        (decoded.resource.description, decoded.resource.mime_type),
        (None, None)
    );
}

fn resource(
    service_name: Option<&str>,
    tags: Option<Vec<&str>>,
    icon: Option<&str>,
) -> ResourceInfo {
    ResourceInfo {
        url: "https://api.example.com/premium-data".to_owned(),
        description: None,
        mime_type: None,
        service_name: service_name.map(str::to_owned),
        tags: tags.map(|t| t.into_iter().map(str::to_owned).collect()),
        icon_url: icon.map(str::to_owned),
    }
}

/// req: CORE-035
/// req: CORE-036
/// req: CORE-037
#[test]
fn resource_display_rules() {
    assert_eq!(
        resource(
            Some("Example Market Data"),
            Some(vec!["market-data", "finance"]),
            Some("https://api.example.com/icon.png")
        )
        .validate(),
        Ok(())
    );
    assert_eq!(
        resource(Some(&"x".repeat(33)), None, None).validate(),
        Err(ResourceInfoError::ServiceName)
    );
    assert_eq!(
        resource(Some("caf\u{e9}"), None, None).validate(),
        Err(ResourceInfoError::ServiceName)
    );
    assert_eq!(
        resource(None, Some(vec!["a", "b", "c", "d", "e", "f"]), None).validate(),
        Err(ResourceInfoError::Tags)
    );
    assert_eq!(
        resource(None, Some(vec![""]), None).validate(),
        Err(ResourceInfoError::Tags)
    );
    assert_eq!(
        resource(None, None, Some("/icon.png")).validate(),
        Err(ResourceInfoError::IconUrl)
    );
    assert_eq!(
        resource(None, None, Some("ftp://x/icon.png")).validate(),
        Err(ResourceInfoError::IconUrl)
    );
    let long = format!("https://x/{}", "a".repeat(2048));
    assert_eq!(
        resource(None, None, Some(&long)).validate(),
        Err(ResourceInfoError::IconUrl)
    );
    let lenient = with(
        payment_required(),
        &["resource", "serviceName"],
        json!("x".repeat(40)),
    );
    assert!(
        PaymentRequired::from_json(&bytes(&lenient)).is_ok(),
        "a client never refuses to pay over display metadata"
    );
}

/// req: CORE-038
/// req: CORE-039
/// req: CORE-040
#[test]
fn extension_declarations_need_info_and_schema() {
    let declare = |declaration: Value| {
        with(
            payment_required(),
            &["extensions"],
            json!({"bazaar": declaration}),
        )
    };
    let ok = declare(json!({"info": {"input": {"type": "http"}}, "schema": {"type": "object"}}));
    assert!(PaymentRequired::from_json(&bytes(&ok)).is_ok());
    for bad in [
        json!({"info": {}}),
        json!({"schema": {}}),
        json!({"info": [], "schema": {}}),
        json!({"info": {}, "schema": "s"}),
    ] {
        assert_eq!(
            code::<PaymentRequired>(&declare(bad.clone())),
            ErrorCode::InvalidPayload,
            "{bad}"
        );
    }
}

/// req: CORE-044
/// req: CORE-045
/// req: CORE-047
/// req: CORE-048
/// req: CORE-050
/// req: CORE-051
#[test]
fn payment_payload_fields() {
    let payload = PaymentPayload::from_json(&bytes(&payment_payload())).unwrap();
    assert_eq!(
        serde_json::to_value(&payload.accepted).unwrap(),
        requirements(),
        "accepted is a PaymentRequirements"
    );
    for field in ["x402Version", "accepted", "payload"] {
        assert!(
            PaymentPayload::from_json(&bytes(&without(payment_payload(), &[field]))).is_err(),
            "missing {field}"
        );
    }
    assert_eq!(
        code::<PaymentPayload>(&with(payment_payload(), &["x402Version"], json!(1))),
        ErrorCode::InvalidX402Version
    );
    assert_eq!(
        code::<PaymentPayload>(&with(payment_payload(), &["payload"], json!("opaque"))),
        ErrorCode::InvalidPayload
    );
    assert_eq!(
        code::<PaymentPayload>(&without(payment_payload(), &["accepted", "amount"])),
        ErrorCode::InvalidPayload
    );
}

/// req: CORE-046
/// req: CORE-049
#[test]
fn payment_payload_optional_fields() {
    let bare = without(without(payment_payload(), &["resource"]), &["extensions"]);
    let payload = PaymentPayload::from_json(&bytes(&bare)).unwrap();
    assert_eq!((payload.resource, payload.extensions), (None, None));
    let nulls = with(
        with(payment_payload(), &["resource"], Value::Null),
        &["extensions"],
        Value::Null,
    );
    assert_eq!(reencoded::<PaymentPayload>(&nulls), bare);
}

/// req: CORE-060
/// req: CORE-061
/// req: CORE-065
/// req: CORE-066
#[test]
fn settle_response_fields() {
    assert_eq!(
        reencoded::<SettleResponse>(&settle_success()),
        settle_success()
    );
    for field in ["success", "transaction", "network"] {
        assert_eq!(
            code::<SettleResponse>(&without(settle_success(), &[field])),
            ErrorCode::InvalidPayload,
            "{field}"
        );
    }
    let failed = json!({"success": false, "errorReason": "insufficient_funds", "transaction": "", "network": "eip155:84532"});
    assert!(
        SettleResponse::from_json(&bytes(&failed)).is_ok(),
        "an empty transaction means nothing was broadcast"
    );
    let pending = with(failed, &["errorReason"], json!("settlement_pending"));
    assert_eq!(
        code::<SettleResponse>(&pending),
        ErrorCode::InvalidPayload,
        "settlement_pending needs a transaction"
    );
    let pending = with(pending, &["transaction"], json!("0xabc"));
    assert!(SettleResponse::from_json(&bytes(&pending)).is_ok());
    assert_eq!(
        code::<SettleResponse>(&with(settle_success(), &["network"], json!("base"))),
        ErrorCode::InvalidPayload
    );
}

/// req: CORE-062
/// req: CORE-063
/// req: CORE-064
/// req: CORE-067
/// req: CORE-068
#[test]
fn settle_response_optional_fields() {
    let bare = without(settle_success(), &["payer"]);
    let decoded = SettleResponse::from_json(&bytes(&bare)).unwrap();
    assert_eq!(
        (
            decoded.error_reason,
            decoded.error_message,
            decoded.payer,
            decoded.amount,
            decoded.extensions
        ),
        (None, None, None, None, None)
    );
    let with_reason = with(
        settle_success(),
        &["errorReason"],
        json!("insufficient_funds"),
    );
    assert_eq!(
        code::<SettleResponse>(&with_reason),
        ErrorCode::InvalidPayload,
        "errorReason is omitted on success"
    );
    let full = json!({
        "success": false, "errorReason": "insufficient_funds", "errorMessage": "balance 0", "payer": "0xabc",
        "transaction": "", "network": "eip155:84532", "amount": "5", "extensions": {"bazaar": {}}
    });
    assert_eq!(reencoded::<SettleResponse>(&full), full);
    assert_eq!(
        code::<SettleResponse>(&with(full, &["amount"], json!("5.0"))),
        ErrorCode::InvalidPayload
    );
}

#[test]
fn no_charge_serializes_an_empty_transaction_zero_amount_and_no_null() {
    let response =
        SettleResponse::no_charge("eip155:84532".parse().unwrap(), Some("0xabc".to_owned()));
    let value = serde_json::to_value(&response).unwrap();
    assert_eq!(
        value,
        json!({
            "success": true,
            "payer": "0xabc",
            "transaction": "",
            "network": "eip155:84532",
            "amount": "0"
        })
    );
    let text = serde_json::to_string(&response).unwrap();
    assert!(!text.contains("null"), "serialisation emitted null: {text}");
    assert_eq!(
        SettleResponse::from_json(text.as_bytes()).unwrap(),
        response,
        "the no-charge success round-trips"
    );
}

/// req: CORE-069
/// req: CORE-070
/// req: CORE-071
/// req: CORE-072
/// req: CORE-073
/// req: CORE-074
#[test]
fn verify_response_fields() {
    let valid = json!({"isValid": true, "payer": "0x857b06519E91e3A54538791bDbb0E22373e36b66"});
    assert_eq!(reencoded::<VerifyResponse>(&valid), valid);
    let invalid = json!({
        "isValid": false, "invalidReason": "insufficient_funds", "invalidMessage": "balance 0",
        "payer": "0x857b06519E91e3A54538791bDbb0E22373e36b66", "extensions": {"x": {}}, "extra": {"k": 1}
    });
    assert_eq!(reencoded::<VerifyResponse>(&invalid), invalid);
    assert_eq!(
        code::<VerifyResponse>(&json!({"payer": "0x1"})),
        ErrorCode::InvalidPayload
    );
    assert_eq!(
        code::<VerifyResponse>(&json!({"isValid": "true"})),
        ErrorCode::InvalidPayload
    );
    assert_eq!(
        code::<VerifyResponse>(&json!({"isValid": true, "invalidReason": "x"})),
        ErrorCode::InvalidPayload
    );
    let rejection = Rejection::new(&ErrorCode::InsufficientFunds)
        .with_message("balance 0")
        .with_payer("0x1");
    let response = serde_json::to_value(VerifyResponse::invalid(&rejection)).unwrap();
    assert_eq!(
        response,
        json!({"isValid": false, "invalidReason": "insufficient_funds", "invalidMessage": "balance 0", "payer": "0x1"})
    );
}

/// req: CORE-075
/// req: FAC-016
#[test]
fn extension_responses_never_reach_buyer_types() {
    let with_sidechannel = with(
        settle_success(),
        &["extensionResponses"],
        json!({"bazaar": {"status": "ok"}}),
    );
    let decoded = SettleResponse::from_json(&bytes(&with_sidechannel)).unwrap();
    let emitted = serde_json::to_value(&decoded).unwrap();
    assert!(
        emitted.get("extensionResponses").is_none(),
        "no buyer-facing type carries extensionResponses"
    );
    let verify = VerifyResponse::from_json(&bytes(
        &json!({"isValid": true, "extensionResponses": {"b": {}}}),
    ))
    .unwrap();
    assert!(
        serde_json::to_value(verify)
            .unwrap()
            .get("extensionResponses")
            .is_none()
    );
}

/// req: FAC-010
#[test]
fn verify_and_settle_share_the_request_shape() {
    let request = PaymentRequest::from_json(&bytes(&payment_request())).unwrap();
    assert_eq!(serde_json::to_value(&request).unwrap(), payment_request());
    let top = with(payment_request(), &["x402Version"], json!(1));
    assert_eq!(code::<PaymentRequest>(&top), ErrorCode::InvalidX402Version);
    let inner = with(
        payment_request(),
        &["paymentPayload", "x402Version"],
        json!(3),
    );
    assert_eq!(
        code::<PaymentRequest>(&inner),
        ErrorCode::InvalidX402Version
    );
    assert_eq!(
        code::<PaymentRequest>(&without(payment_request(), &["paymentPayload"])),
        ErrorCode::InvalidPayload
    );
    assert_eq!(
        code::<PaymentRequest>(&without(payment_request(), &["paymentRequirements"])),
        ErrorCode::InvalidPaymentRequirements
    );
}

/// req: FAC-023
/// req: FAC-024
/// req: FAC-025
/// req: FAC-026
/// req: FAC-027
/// req: FAC-028
/// req: FAC-029
#[test]
fn supported_response_fields() {
    assert_eq!(reencoded::<SupportedResponse>(&supported()), supported());
    let empty = serde_json::to_value(SupportedResponse::default()).unwrap();
    assert_eq!(
        empty,
        json!({"kinds": [], "extensions": [], "signers": {}}),
        "all three fields are always emitted"
    );
    let lenient = without(without(supported(), &["extensions"]), &["signers"]);
    let decoded = SupportedResponse::from_json(&bytes(&lenient)).unwrap();
    assert!(decoded.extensions.is_empty() && decoded.signers.is_empty());
    assert_eq!(
        code::<SupportedResponse>(&without(supported(), &["kinds"])),
        ErrorCode::InvalidPayload
    );
    for field in ["x402Version", "scheme", "network"] {
        let kind = without(
            json!({"x402Version": 2, "scheme": "exact", "network": "eip155:1"}),
            &[field],
        );
        assert_eq!(
            code::<SupportedResponse>(&with(supported(), &["kinds"], json!([kind]))),
            ErrorCode::InvalidPayload,
            "{field}"
        );
    }
    let with_extra = json!([{"x402Version": 2, "scheme": "exact", "network": "solana:EtWTRABZaYq6iMfeYKouRu166VU2xqa1", "extra": {"feePayer": "F"}}]);
    let decoded =
        SupportedResponse::from_json(&bytes(&with(supported(), &["kinds"], with_extra))).unwrap();
    assert!(decoded.kinds[0].extra.is_some());
    let mixed = json!([{"x402Version": 1, "scheme": "exact", "network": "base"}, {"x402Version": 2, "scheme": "exact", "network": "eip155:1"}]);
    let decoded =
        SupportedResponse::from_json(&bytes(&with(supported(), &["kinds"], mixed))).unwrap();
    assert_eq!(
        decoded.kinds.len(),
        1,
        "kinds of other protocol versions are skipped"
    );
}

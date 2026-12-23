//! Feature-free MCP metadata shape tests.

#![allow(
    unused_crate_dependencies,
    reason = "each test binary uses a subset of the dependencies"
)]
#![allow(clippy::tests_outside_test_module, reason = "integration test file")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::missing_assert_message,
    reason = "test assertions"
)]

use r402_core::amount::Amount;
use r402_core::error::ErrorCode;
#[cfg(feature = "server")]
use r402_core::limits::MAX_JSON_BYTES;
use r402_core::network::Network;
use r402_core::scheme::Scheme;
use r402_core::version::X402Version;
use r402_core::wire::{
    Message, Object, PaymentPayload, PaymentRequired, PaymentRequirements, ResourceInfo,
    SettleResponse,
};
use r402_mcp::meta::{
    PAYMENT_META_KEY, PAYMENT_RESPONSE_META_KEY, RequiredProbe, SettlementProbe, attach_payment,
    attach_settlement, payment_required, payment_required_result, settlement,
};
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ContentBlock, MetaObject, RequestMetaObject,
};
use serde_json::{Value, json};

fn scheme() -> Scheme {
    "fake".parse().unwrap()
}

fn network() -> Network {
    "eip155:84532".parse().unwrap()
}

fn resource() -> ResourceInfo {
    ResourceInfo {
        url: "mcp://tool/paid".to_owned(),
        description: Some("paid tool".to_owned()),
        mime_type: Some("application/json".to_owned()),
        service_name: None,
        tags: None,
        icon_url: None,
    }
}

fn requirements() -> PaymentRequirements {
    PaymentRequirements {
        scheme: scheme(),
        network: network(),
        amount: Amount::from(1_000_u64),
        asset: "FAKE".to_owned(),
        pay_to: "merchant".to_owned(),
        max_timeout_seconds: 60,
        extra: None,
    }
}

fn required() -> PaymentRequired {
    PaymentRequired {
        x402_version: X402Version,
        error: None,
        resource: resource(),
        accepts: vec![requirements()],
        extensions: None,
    }
}

fn payload() -> PaymentPayload {
    PaymentPayload {
        x402_version: X402Version,
        resource: Some(resource()),
        accepted: requirements(),
        payload: Object::new(),
        extensions: None,
    }
}

fn receipt() -> SettleResponse {
    SettleResponse {
        success: true,
        error_reason: None,
        error_message: None,
        payer: Some("payer".to_owned()),
        transaction: "tx".to_owned(),
        network: network(),
        amount: Some(Amount::from(1_000_u64)),
        extensions: None,
        extra: None,
    }
}

fn text_of(result: &CallToolResult) -> &str {
    match result.content.first() {
        Some(ContentBlock::Text(text)) => text.text.as_str(),
        other => panic!("expected one text content block, got {other:?}"),
    }
}

fn strict_required(value: &Value) -> PaymentRequired {
    PaymentRequired::from_json(value.to_string().as_bytes()).unwrap()
}

/// req: MCP-007, MCP-008, MCP-009, MCP-010, MCP-011
#[test]
fn payment_required_result_shape() {
    let required = required();
    let result = payment_required_result(&required).unwrap();

    assert_eq!(result.is_error, Some(true));
    let structured = result.structured_content.as_ref().unwrap();
    assert!(structured.is_object());
    assert_eq!(strict_required(structured), required);
    assert_eq!(result.content.len(), 1);
    let text = text_of(&result);
    assert_ne!(text, "");
    assert!(serde_json::from_str::<Value>(text).unwrap().is_object());
}

/// req: MCP-012
#[test]
fn payment_required_text_matches_structured_content() {
    let result = payment_required_result(&required()).unwrap();
    let structured = result.structured_content.as_ref().unwrap();
    let text = text_of(&result);

    assert_eq!(text, structured.to_string());
    assert_eq!(serde_json::from_str::<Value>(text).unwrap(), *structured);
    assert!(!text.contains(":null"));
}

/// req: MCP-013
#[test]
fn extract_prefers_structured_content() {
    let text_required = required();
    let mut structured_required = required();
    structured_required.resource.description = Some("structured winner".to_owned());
    let mut result = payment_required_result(&text_required).unwrap();
    result.structured_content = Some(serde_json::to_value(&structured_required).unwrap());

    match payment_required(&result) {
        RequiredProbe::Required(found) => assert_eq!(found, structured_required),
        other => panic!("expected structured offer, got {other:?}"),
    }
}

/// req: MCP-014
#[test]
fn extract_detects_payment_required_shape() {
    let mut unrelated = CallToolResult::error(vec![]);
    unrelated.structured_content = Some(json!({"x402Version": 2}));
    assert!(matches!(
        payment_required(&unrelated),
        RequiredProbe::Absent
    ));

    unrelated.structured_content = Some(json!({"accepts": []}));
    assert!(matches!(
        payment_required(&unrelated),
        RequiredProbe::Absent
    ));

    unrelated.structured_content = Some(json!({"x402Version": 2, "accepts": []}));
    assert!(matches!(
        payment_required(&unrelated),
        RequiredProbe::Malformed(_)
    ));
}

/// req: MCP-015
#[test]
fn extract_falls_back_to_text_content() {
    let required = required();
    let value = serde_json::to_value(&required).unwrap();
    let result = CallToolResult::error(vec![ContentBlock::text(value.to_string())]);
    match payment_required(&result) {
        RequiredProbe::Required(found) => assert_eq!(found, required),
        other => panic!("expected text offer, got {other:?}"),
    }

    let non_json = CallToolResult::error(vec![ContentBlock::text("not json")]);
    assert!(matches!(payment_required(&non_json), RequiredProbe::Absent));
}

/// req: MCP-016
#[test]
fn attach_payment_uses_exact_meta_key() {
    let mut params = CallToolRequestParams::new("paid-tool");
    let mut existing_meta = RequestMetaObject::new();
    existing_meta.insert("unrelated".to_owned(), json!({"keep": true}));
    params.meta = Some(existing_meta);

    attach_payment(&mut params, &payload()).unwrap();

    let meta = params.meta.as_ref().unwrap();
    assert!(meta.contains_key(PAYMENT_META_KEY));
    assert_eq!(meta.get("unrelated"), Some(&json!({"keep": true})));
    assert_eq!(meta.len(), 2);
}

/// req: MCP-017
#[cfg(feature = "server")]
#[test]
fn payment_meta_round_trip() {
    use r402_mcp::meta::presented_payment;
    use r402_server::Presented;

    let payload = payload();
    let mut params = CallToolRequestParams::new("paid-tool");
    attach_payment(&mut params, &payload).unwrap();

    match presented_payment(params.meta.as_ref().unwrap()) {
        Presented::Payload(found) => assert_eq!(found, payload),
        other => panic!("expected payload, got {other:?}"),
    }
}

/// req: MCP-018
#[test]
fn settlement_attach_uses_exact_meta_key() {
    let mut result = CallToolResult::success(vec![]);
    let mut existing_meta = MetaObject::new();
    existing_meta.insert("unrelated".to_owned(), json!("keep"));
    result.meta = Some(existing_meta);

    attach_settlement(&mut result, &receipt()).unwrap();

    let meta = result.meta.as_ref().unwrap();
    assert!(meta.contains_key(PAYMENT_RESPONSE_META_KEY));
    assert_eq!(meta.get("unrelated"), Some(&json!("keep")));
    assert_eq!(meta.len(), 2);
}

/// req: MCP-019
#[test]
fn settlement_meta_round_trip() {
    let receipt = receipt();
    let mut result = CallToolResult::success(vec![]);
    attach_settlement(&mut result, &receipt).unwrap();

    match settlement(&result) {
        SettlementProbe::Receipt(found) => assert_eq!(found, receipt),
        other => panic!("expected receipt, got {other:?}"),
    }
}

#[cfg(feature = "server")]
#[test]
fn malformed_and_oversized_payment_meta_are_invalid_payload() {
    use r402_mcp::meta::presented_payment;
    use r402_server::Presented;

    let mut malformed = serde_json::to_value(payload()).unwrap();
    malformed.as_object_mut().unwrap().remove("accepted");
    let mut meta = RequestMetaObject::new();
    meta.insert(PAYMENT_META_KEY.to_owned(), malformed);
    match presented_payment(&meta) {
        Presented::Malformed(code) => assert_eq!(code, ErrorCode::InvalidPayload),
        other => panic!("expected malformed payload, got {other:?}"),
    }

    let mut oversized = serde_json::to_value(payload()).unwrap();
    oversized["payload"]["pad"] = Value::String("x".repeat(MAX_JSON_BYTES + 1));
    let mut oversized_meta = RequestMetaObject::new();
    oversized_meta.insert(PAYMENT_META_KEY.to_owned(), oversized);
    match presented_payment(&oversized_meta) {
        Presented::Malformed(code) => assert_eq!(code, ErrorCode::InvalidPayload),
        other => panic!("expected oversized payload failure, got {other:?}"),
    }
}

#[test]
fn malformed_payment_required_and_settlement_shapes_are_errors() {
    let mut malformed = serde_json::to_value(required()).unwrap();
    malformed.as_object_mut().unwrap().remove("resource");
    let result = CallToolResult::error(vec![ContentBlock::text(malformed.to_string())]);
    match payment_required(&result) {
        RequiredProbe::Malformed(error) => assert_eq!(error.code(), ErrorCode::InvalidPayload),
        other => panic!("expected malformed offer, got {other:?}"),
    }

    let mut receipt_result = CallToolResult::success(vec![]);
    let mut meta = MetaObject::new();
    meta.insert(
        PAYMENT_RESPONSE_META_KEY.to_owned(),
        json!({"success": true}),
    );
    receipt_result.meta = Some(meta);
    match settlement(&receipt_result) {
        SettlementProbe::Malformed(error) => assert_eq!(error.code(), ErrorCode::InvalidPayload),
        other => panic!("expected malformed receipt, got {other:?}"),
    }
}

#[test]
fn non_error_results_and_unrelated_content_are_not_offers() {
    let value = serde_json::to_value(required()).unwrap();
    let mut success = CallToolResult::success(vec![ContentBlock::text(value.to_string())]);
    success.structured_content = Some(value.clone());
    assert!(matches!(payment_required(&success), RequiredProbe::Absent));

    let mut unset_flag = CallToolResult::success(vec![]);
    unset_flag.is_error = None;
    unset_flag.structured_content = Some(value);
    assert!(matches!(
        payment_required(&unset_flag),
        RequiredProbe::Absent
    ));

    let mut unrelated = CallToolResult::error(vec![]);
    unrelated.structured_content = Some(json!({"answer": 42}));
    assert!(matches!(
        payment_required(&unrelated),
        RequiredProbe::Absent
    ));
}

#[test]
fn malformed_structured_candidate_falls_back_to_valid_text() {
    let required = required();
    let mut malformed = serde_json::to_value(&required).unwrap();
    malformed.as_object_mut().unwrap().remove("resource");
    let valid_text = serde_json::to_value(&required).unwrap().to_string();
    let mut result = CallToolResult::error(vec![ContentBlock::text(valid_text)]);
    result.structured_content = Some(malformed);

    match payment_required(&result) {
        RequiredProbe::Required(found) => assert_eq!(found, required),
        other => panic!("expected valid text fallback, got {other:?}"),
    }
}

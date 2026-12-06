//! HTTP transport header values and the `EXTENSION-RESPONSES` sidechannel:
//! base64 of UTF-8 JSON, standard alphabet with padding on emit.

#![allow(
    unused_crate_dependencies,
    reason = "each test binary uses a subset of the dependencies"
)]
#![allow(
    clippy::tests_outside_test_module,
    reason = "requirement-linked test file"
)]
#![allow(clippy::unwrap_used, reason = "test assertions")]

mod common;

use common::{bytes, payment_payload, payment_required, settle_success};
use r402_core::error::ErrorCode;
use r402_core::header::{self, HeaderValue};
use r402_core::wire::{
    ExtensionResponses, Message, PaymentPayload, PaymentRequired, SettleResponse,
};
use serde_json::json;

/// The `PAYMENT-REQUIRED` example of transports-v2/http.md.
const SPEC_PAYMENT_REQUIRED: &str = "eyJ4NDAyVmVyc2lvbiI6MiwiZXJyb3IiOiJQQVlNRU5ULVNJR05BVFVSRSBoZWFkZXIgaXMgcmVxdWlyZWQiLCJyZXNvdXJjZSI6eyJ1cmwiOiJodHRwczovL2FwaS5leGFtcGxlLmNvbS9wcmVtaXVtLWRhdGEiLCJkZXNjcmlwdGlvbiI6IkFjY2VzcyB0byBwcmVtaXVtIG1hcmtldCBkYXRhIiwibWltZVR5cGUiOiJhcHBsaWNhdGlvbi9qc29uIn0sImFjY2VwdHMiOlt7InNjaGVtZSI6ImV4YWN0IiwibmV0d29yayI6ImVpcDE1NTo4NDUzMiIsImFtb3VudCI6IjEwMDAwIiwiYXNzZXQiOiIweDAzNkNiRDUzODQyYzU0MjY2MzRlNzkyOTU0MWVDMjMxOGYzZENGN2UiLCJwYXlUbyI6IjB4MjA5NjkzQmM2YWZjMEM1MzI4YkEzNkZhRjAzQzUxNEVGMzEyMjg3QyIsIm1heFRpbWVvdXRTZWNvbmRzIjo2MCwiZXh0cmEiOnsibmFtZSI6IlVTREMiLCJ2ZXJzaW9uIjoiMiJ9fV19";

/// The success `PAYMENT-RESPONSE` example of transports-v2/http.md.
const SPEC_PAYMENT_RESPONSE: &str = "eyJzdWNjZXNzIjp0cnVlLCJ0cmFuc2FjdGlvbiI6IjB4MTIzNDU2Nzg5MGFiY2RlZjEyMzQ1Njc4OTBhYmNkZWYxMjM0NTY3ODkwYWJjZGVmMTIzNDU2Nzg5MGFiY2RlZiIsIm5ldHdvcmsiOiJlaXAxNTU6ODQ1MzIiLCJwYXllciI6IjB4ODU3YjA2NTE5RTkxZTNBNTQ1Mzg3OTFiRGJiMEUyMjM3M2UzNmI2NiJ9";

/// req: CORE-017
/// req: CORE-018
/// req: HTTP-002
/// req: HTTP-003
/// req: HTTP-008
#[test]
fn payment_required_travels_in_its_header() {
    assert_eq!(PaymentRequired::NAME, "PAYMENT-REQUIRED");
    let decoded: PaymentRequired = header::decode(SPEC_PAYMENT_REQUIRED).unwrap();
    assert_eq!(
        decoded.error.as_deref(),
        Some("PAYMENT-SIGNATURE header is required")
    );
    let original = PaymentRequired::from_json(&bytes(&payment_required())).unwrap();
    assert_eq!(
        header::decode::<PaymentRequired>(&header::encode(&original).unwrap()).unwrap(),
        original
    );
}

/// req: HTTP-005
/// req: HTTP-009
#[test]
fn payment_payload_travels_in_payment_signature() {
    assert_eq!(PaymentPayload::NAME, "PAYMENT-SIGNATURE");
    let original = PaymentPayload::from_json(&bytes(&payment_payload())).unwrap();
    let encoded = header::encode(&original).unwrap();
    assert!(
        encoded
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+/=".contains(&b)),
        "standard alphabet"
    );
    assert_eq!(encoded.len() % 4, 0, "padded");
    assert_eq!(
        header::decode::<PaymentPayload>(&encoded).unwrap(),
        original
    );
}

/// req: HTTP-007
/// req: HTTP-010
#[test]
fn settlement_response_travels_in_payment_response() {
    assert_eq!(SettleResponse::NAME, "PAYMENT-RESPONSE");
    let decoded: SettleResponse = header::decode(SPEC_PAYMENT_RESPONSE).unwrap();
    assert_eq!(serde_json::to_value(&decoded).unwrap(), settle_success());
}

/// req: FAC-017
/// req: FAC-018
/// req: FAC-019
/// req: FAC-020
/// req: FAC-021
#[test]
fn extension_responses_sidechannel() {
    assert_eq!(ExtensionResponses::NAME, "EXTENSION-RESPONSES");
    let outcome = json!({"bazaar": {"status": "indexed"}, "payment-identifier": {"id": "abc"}});
    let decoded = ExtensionResponses::from_json(&bytes(&outcome)).unwrap();
    let encoded = header::encode(&decoded).unwrap();
    assert_eq!(
        serde_json::to_value(header::decode::<ExtensionResponses>(&encoded).unwrap()).unwrap(),
        outcome
    );
    for bad in [json!([]), json!({"bazaar": "ok"}), json!({"": {}})] {
        assert!(
            ExtensionResponses::from_json(&bytes(&bad)).is_err(),
            "{bad}"
        );
    }
}

#[test]
fn base64_variants() {
    let unpadded = SPEC_PAYMENT_RESPONSE.trim_end_matches('=');
    assert!(
        header::decode::<SettleResponse>(unpadded).is_ok(),
        "unpadded input is accepted"
    );
    let padded = common::with(
        payment_payload(),
        &["payload", "memo"],
        json!("???>>>???>>>"),
    );
    let standard = header::encode(&PaymentPayload::from_json(&bytes(&padded)).unwrap()).unwrap();
    assert!(
        standard.contains('+') && standard.contains('/'),
        "fixture exercises both alphabet differences"
    );
    let url_safe = standard.replace('+', "-").replace('/', "_");
    assert_eq!(
        header::decode::<PaymentPayload>(&url_safe)
            .unwrap_err()
            .code(),
        ErrorCode::InvalidPayload
    );
    for bad in ["", " ", "eyJ9 ", "eyJ\n9", "!!!!", "W10=", "bnVsbA=="] {
        assert_eq!(
            header::decode::<PaymentPayload>(bad).unwrap_err().code(),
            ErrorCode::InvalidPayload,
            "{bad:?}"
        );
    }
    let huge = "A".repeat(64 * 1024 + 4);
    assert_eq!(
        header::decode::<PaymentPayload>(&huge).unwrap_err().code(),
        ErrorCode::InvalidPayload
    );
}

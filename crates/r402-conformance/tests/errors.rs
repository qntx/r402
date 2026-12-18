//! Core specification §4 and §9: response types and error codes.

#![allow(
    unused_crate_dependencies,
    reason = "each test binary uses a subset of the dependencies"
)]
#![allow(
    clippy::tests_outside_test_module,
    reason = "requirement-linked test file"
)]
#![allow(clippy::unwrap_used, clippy::panic, reason = "test assertions")]

mod common;

use std::collections::BTreeSet;
use std::str::FromStr;

use common::{bytes, payment_payload, payment_required, settle_success, with};
use r402_core::error::{ErrorCode, Fault, FaultKind, Rejection};
use r402_core::settlement::LedgerError;
use r402_core::wire::{Message, PaymentPayload, PaymentRequired, SettleResponse, VerifyResponse};
use serde::Deserialize;
use serde_json::json;

#[derive(Deserialize)]
struct InScope {
    error_codes: Vec<CodeSource>,
}

#[derive(Deserialize)]
struct CodeSource {
    code: String,
    requirement: String,
}

fn vendored_codes() -> Vec<CodeSource> {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/requirements/in-scope.json");
    serde_json::from_str::<InScope>(&std::fs::read_to_string(path).unwrap())
        .unwrap()
        .error_codes
}

/// req: CORE-101
/// req: CORE-106
/// req: CORE-107
/// req: CORE-108
/// req: CORE-109
/// req: CORE-110
/// req: CORE-111
/// req: CORE-145
/// req: CORE-112
/// req: CORE-113
/// req: CORE-114
/// req: CORE-115
/// req: CORE-116
/// req: CORE-117
/// req: CORE-118
/// req: CORE-119
/// req: CORE-120
/// req: CORE-121
#[test]
fn the_code_table_matches_the_specification() {
    let sources = vendored_codes();
    let vendored: BTreeSet<&str> = sources.iter().map(|s| s.code.as_str()).collect();
    let table: BTreeSet<&str> = ErrorCode::ALL.iter().map(|c| c.as_str()).collect();
    assert_eq!(
        table.len(),
        ErrorCode::ALL.len(),
        "a code appears twice in the table"
    );
    assert_eq!(
        table, vendored,
        "the table and the specification's codes differ"
    );
    for source in &sources {
        let code = ErrorCode::from_str(&source.code).unwrap();
        assert_eq!(code.as_str(), source.code, "{}", source.requirement);
    }
    assert_eq!(
        ErrorCode::Permit2AllowanceRequired.as_str(),
        "permit2_allowance_required",
        "spelled as every SDK emits it"
    );
}

/// req: CORE-102
/// req: CORE-103
/// req: CORE-104
/// req: CORE-105
#[test]
fn clients_match_codes_not_messages() {
    let a = json!({"isValid": false, "invalidReason": "insufficient_funds", "invalidMessage": "balance is 0"});
    let b = json!({"isValid": false, "invalidReason": "insufficient_funds", "invalidMessage": "Saldo insuficiente"});
    let codes: Vec<ErrorCode> = [a, b]
        .iter()
        .map(|v| VerifyResponse::from_json(&bytes(v)).unwrap())
        .map(|r| ErrorCode::from_str(r.invalid_reason.as_deref().unwrap()).unwrap())
        .collect();
    assert_eq!(
        codes,
        [ErrorCode::InsufficientFunds, ErrorCode::InsufficientFunds]
    );
    let first = Rejection::new(&ErrorCode::InsufficientFunds).with_message("one wording");
    let second = Rejection::new(&ErrorCode::InsufficientFunds).with_message("another wording");
    assert!(first.is(&ErrorCode::InsufficientFunds) && second.is(&ErrorCode::InsufficientFunds));
    assert!(
        VerifyResponse::from_json(&bytes(&json!({"isValid": false}))).is_ok(),
        "messages and reasons are optional"
    );
}

/// req: CORE-008
/// req: CORE-009
/// req: CORE-010
/// req: CORE-011
/// req: CORE-012
#[test]
fn each_response_type_has_a_core_representation() {
    let success = SettleResponse::from_json(&bytes(&settle_success())).unwrap();
    assert!(
        success.success && !success.transaction.is_empty(),
        "Success: verified and settled"
    );
    assert!(
        PaymentRequired::from_json(&bytes(&payment_required())).is_ok(),
        "Payment Required"
    );
    let invalid_payload =
        PaymentPayload::from_json(&bytes(&with(payment_payload(), &["payload"], json!(1))))
            .unwrap_err();
    assert_eq!(
        invalid_payload.code(),
        ErrorCode::InvalidPayload,
        "Invalid Request: payload"
    );
    let invalid_requirements = with(
        common::payment_request(),
        &["paymentRequirements", "amount"],
        json!("-1"),
    );
    let error =
        r402_core::wire::PaymentRequest::from_json(&bytes(&invalid_requirements)).unwrap_err();
    assert_eq!(
        error.code(),
        ErrorCode::InvalidPaymentRequirements,
        "Invalid Request: requirements"
    );
    let fault = Fault::new(
        FaultKind::Network,
        "connection refused for url (https://rpc.example/key)",
    );
    assert_eq!(
        fault.to_string(),
        "network fault",
        "Server Error: no diagnostics leak"
    );
}

#[test]
fn a_full_ledger_is_a_distinct_fault() {
    let full = Fault::from(LedgerError::Full);
    assert_eq!(full.kind(), FaultKind::LedgerFull);
    let unavailable = Fault::from(LedgerError::Unavailable("down".to_owned()));
    assert_eq!(unavailable.kind(), FaultKind::Ledger);
    assert_ne!(full.to_string(), unavailable.to_string());
    assert!(
        full.to_string().contains("full"),
        "the display names the capacity fault: {full}"
    );
}

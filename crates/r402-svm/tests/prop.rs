//! Property tests for wire shapes and decoding.

#![allow(
    unused_crate_dependencies,
    reason = "each test binary uses a subset of the dependencies"
)]
#![allow(clippy::tests_outside_test_module, reason = "single test file")]
#![allow(
    clippy::unwrap_used,
    clippy::missing_assert_message,
    clippy::shadow_unrelated,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "test assertions and builders"
)]

use base64::Engine;
use proptest::prelude::*;
use r402_svm::transaction::decode;
use r402_svm::wire::{ExactSvmPayload, TransactionVersions};
use serde_json::json;

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    #[test]
    fn payload_round_trip(transaction in "[A-Za-z0-9+/=]{0,128}") {
        let payload = ExactSvmPayload { transaction };
        let again = ExactSvmPayload::from_object(&payload.to_object()).unwrap();
        prop_assert_eq!(payload, again);
    }

    #[test]
    fn decode_never_panics(bytes in prop::collection::vec(any::<u8>(), 0..6000)) {
        let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
        drop(decode(&encoded));
    }

    #[test]
    fn decode_never_panics_on_text(text in ".*{0,256}") {
        drop(decode(&text));
    }

    #[test]
    fn versions_round_trip(v0 in any::<bool>(), v1 in any::<bool>()) {
        prop_assume!(v0 || v1);
        let mut values = Vec::new();
        if v0 { values.push(json!(0)); }
        if v1 { values.push(json!(1)); }
        let parsed = TransactionVersions::parse(&serde_json::Value::Array(values)).unwrap();
        prop_assert_eq!(parsed.contains(0), v0);
        prop_assert_eq!(parsed.contains(1), v1);
    }
}

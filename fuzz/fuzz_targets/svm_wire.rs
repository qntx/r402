//! Scheme-specific wire parsing must never panic and must round-trip stably.

#![no_main]

use libfuzzer_sys::fuzz_target;
use r402_svm::wire::{ExactSvmExtra, ExactSvmPayload, KindExtra};

fuzz_target!(|data: &[u8]| {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(data) else { return };
    let Some(object) = value.as_object() else { return };
    if let Ok(extra) = ExactSvmExtra::parse(Some(object)) {
        let encoded = extra.to_object();
        let again = ExactSvmExtra::parse(Some(&encoded)).expect("serialized ExactSvmExtra must parse");
        assert_eq!(extra, again);
    }
    if let Ok(kind) = KindExtra::parse(Some(object)) {
        let encoded = kind.to_object();
        let again = KindExtra::parse(Some(&encoded)).expect("serialized KindExtra must parse");
        assert_eq!(kind, again);
    }
    if let Ok(payload) = ExactSvmPayload::from_object(object) {
        let encoded = payload.to_object();
        let again = ExactSvmPayload::from_object(&encoded).expect("serialized payload must parse");
        assert_eq!(payload, again);
    }
});

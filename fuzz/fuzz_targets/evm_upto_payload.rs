//! Fuzz target: upto-EVM payload JSON decoding never panics.

#![no_main]

use libfuzzer_sys::fuzz_target;
use r402_evm::wire::{UptoEip3009Payload, UptoPermit2Payload};

fuzz_target!(|data: &[u8]| {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(data) else {
        return;
    };
    let Some(object) = value.as_object() else {
        return;
    };
    if let Ok(payload) = UptoPermit2Payload::decode(object) {
        let canonical = payload.to_object();
        let _ = UptoPermit2Payload::decode(&canonical);
    }
    if let Ok(payload) = UptoEip3009Payload::decode(object) {
        let canonical = payload.to_object();
        let _ = UptoEip3009Payload::decode(&canonical);
    }
});

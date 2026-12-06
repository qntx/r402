//! Fuzz target: exact-EVM payload JSON decoding never panics.

#![no_main]

use libfuzzer_sys::fuzz_target;
use r402_evm::wire::{AssetTransferMethod, ExactEvmPayload};

fuzz_target!(|data: &[u8]| {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(data) else {
        return;
    };
    let Some(object) = value.as_object() else {
        return;
    };
    for method in [AssetTransferMethod::Eip3009, AssetTransferMethod::Permit2] {
        if let Ok(payload) = ExactEvmPayload::decode(object, method) {
            let canonical = payload.to_object();
            let _ = ExactEvmPayload::decode(&canonical, method);
        }
    }
});

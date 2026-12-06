//! Fuzz target: exact-EVM requirements `extra` decoding never panics.

#![no_main]

use libfuzzer_sys::fuzz_target;
use r402_evm::wire::ExactEvmExtra;

fuzz_target!(|data: &[u8]| {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(data) else {
        return;
    };
    if let Ok(extra) = ExactEvmExtra::decode(value.as_object()) {
        let canonical = extra.to_object();
        let _ = ExactEvmExtra::decode(Some(&canonical));
    }
});

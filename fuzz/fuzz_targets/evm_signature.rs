//! Fuzz target: exact-EVM signature classification never panics.

#![no_main]

use alloy_primitives::Bytes;
use libfuzzer_sys::fuzz_target;
use r402_evm::signature::classify;

fuzz_target!(|data: &[u8]| {
    let _ = classify(&Bytes::copy_from_slice(data));
});

//! Fuzz target: `SupportedResponse` JSON decoding never panics and round-trips
//! (decode, serialise, decode) to an equal value.

#![no_main]

mod common;

use libfuzzer_sys::fuzz_target;
use r402_core::wire::SupportedResponse;

fuzz_target!(|data: &[u8]| {
    common::roundtrip::<SupportedResponse>(data);
});

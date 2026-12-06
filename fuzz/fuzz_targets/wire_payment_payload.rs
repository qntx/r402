//! Fuzz target: `PaymentPayload` JSON decoding never panics and round-trips
//! (decode, serialise, decode) to an equal value.

#![no_main]

mod common;

use libfuzzer_sys::fuzz_target;
use r402_core::wire::PaymentPayload;

fuzz_target!(|data: &[u8]| {
    common::roundtrip::<PaymentPayload>(data);
});

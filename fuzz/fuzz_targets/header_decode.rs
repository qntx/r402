//! Fuzz target: base64 header decoding never panics, and a successfully
//! decoded header value re-encodes and re-decodes to an equal value.
//! The first byte selects the header type, the rest is the header text.

#![no_main]

use libfuzzer_sys::fuzz_target;
use r402_core::header::{decode, encode};
use r402_core::wire::{ExtensionResponses, PaymentPayload, PaymentRequired, SettleResponse};

fn check<T>(text: &str)
where
    T: r402_core::header::HeaderValue + PartialEq + core::fmt::Debug,
{
    if let Ok(msg) = decode::<T>(text) {
        let encoded = encode(&msg).expect("encoding a decoded header value must succeed");
        let again = decode::<T>(&encoded).expect("a re-encoded header value must decode");
        assert!(msg == again, "round-trip mismatch: {msg:?} vs {again:?}");
    }
}

fuzz_target!(|data: &[u8]| {
    let (&selector, rest) = match data.split_first() {
        Some(pair) => pair,
        None => return,
    };
    let text = match core::str::from_utf8(rest) {
        Ok(text) => text,
        Err(_) => return,
    };
    match selector % 4 {
        0 => check::<PaymentRequired>(text),
        1 => check::<PaymentPayload>(text),
        2 => check::<SettleResponse>(text),
        _ => check::<ExtensionResponses>(text),
    }
});

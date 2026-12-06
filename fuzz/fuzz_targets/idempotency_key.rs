//! Fuzz target: claimant key header decoding never panics and rejects exactly
//! the documented byte shapes.

#![no_main]

use libfuzzer_sys::fuzz_target;
use r402_core::limits::MAX_CLAIMANT_KEY_BYTES;
use r402_core::settlement::{ClaimantKey, ClaimantKeyError};

fuzz_target!(|data: &[u8]| {
    let valid = !data.is_empty()
        && data.len() <= MAX_CLAIMANT_KEY_BYTES
        && data.iter().all(|byte| (0x21..=0x7e).contains(byte));
    match ClaimantKey::from_header(data) {
        Ok(key) => {
            assert!(valid);
            assert_eq!(key.as_str().as_bytes(), data);
        }
        Err(error) => {
            assert!(!valid);
            let expected = if data.is_empty() {
                ClaimantKeyError::Empty
            } else if data.len() > MAX_CLAIMANT_KEY_BYTES {
                ClaimantKeyError::TooLong
            } else {
                ClaimantKeyError::NotVisibleAscii
            };
            assert_eq!(error, expected);
        }
    }
});

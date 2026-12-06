//! Fuzz target: atomic amount parsing never panics; an accepted amount is
//! a non-empty ASCII digit string of at most 78 chars, displays as its
//! input, and `to_u128` agrees with a plain `u128` parse of the input.

#![no_main]

use std::str::FromStr;

use libfuzzer_sys::fuzz_target;
use r402_core::amount::Amount;

fuzz_target!(|data: &[u8]| {
    let text = match core::str::from_utf8(data) {
        Ok(text) => text,
        Err(_) => return,
    };
    if let Ok(amount) = Amount::from_str(text) {
        assert!(
            text.bytes().all(|b| b.is_ascii_digit()),
            "amount must be ASCII digits: {text:?}"
        );
        assert!(
            (1..=78).contains(&text.len()),
            "amount length out of range: {}",
            text.len()
        );
        assert_eq!(amount.as_str(), text, "amount must keep its input");
        match (amount.to_u128(), text.parse::<u128>()) {
            (Ok(a), Ok(b)) => assert_eq!(a, b, "to_u128 disagrees with u128 parse"),
            (Err(_), Err(_)) => {}
            (mine, plain) => panic!("to_u128 and u128 parse disagree: {mine:?} vs {plain:?}"),
        }
    }
});

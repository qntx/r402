//! Fuzz target: money parsing never panics; a parsed `Money` display
//! round-trips through the parser, and `to_atomic` across 0..=40 decimals
//! is monotonic: one more decimal never turns an Ok into TooPrecise, and
//! when both succeed the values differ exactly by a factor of ten.

#![no_main]

use std::str::FromStr;

use libfuzzer_sys::fuzz_target;
use r402_core::price::{Money, PriceError};

fuzz_target!(|data: &[u8]| {
    let text = match core::str::from_utf8(data) {
        Ok(text) => text,
        Err(_) => return,
    };
    let money = match Money::from_str(text) {
        Ok(money) => money,
        Err(_) => return,
    };
    let display = money.to_string();
    let again = Money::from_str(&display).expect("a displayed money must parse");
    assert!(
        money == again,
        "money round-trip mismatch: {money:?} vs {again:?}"
    );
    for decimals in 0..40u8 {
        let fine = money.to_atomic(decimals);
        let finer = money.to_atomic(decimals + 1);
        if let Ok(a) = fine {
            if let Err(PriceError::TooPrecise { .. }) = finer {
                panic!(
                    "to_atomic({}) Ok but to_atomic({}) TooPrecise",
                    decimals,
                    decimals + 1
                );
            }
            if let Ok(b) = finer {
                if let (Ok(av), Ok(bv)) = (a.as_str().parse::<u128>(), b.as_str().parse::<u128>()) {
                    assert_eq!(
                        av.checked_mul(10),
                        Some(bv),
                        "to_atomic({decimals}) and to_atomic({}) differ by other than x10: {av} vs {bv}",
                        decimals + 1
                    );
                }
            }
        }
    }
});

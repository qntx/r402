//! Arbitrary bytes must never panic lookup-table account parsing.

#![no_main]

use libfuzzer_sys::fuzz_target;
use r402_svm::programs::parse_lookup_table;

fuzz_target!(|data: &[u8]| {
    if let Some(addresses) = parse_lookup_table(data) {
        assert_eq!(addresses.len(), data.len().saturating_sub(56) / 32);
    }
});

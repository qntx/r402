//! Fuzz target: CAIP-2 network parsing never panics; a parsed `Network`
//! displays as exactly its input with matching namespace and reference,
//! and `NetworkPattern` display round-trips through the parser.

#![no_main]

use std::str::FromStr;

use libfuzzer_sys::fuzz_target;
use r402_core::network::{Network, NetworkPattern};

fuzz_target!(|data: &[u8]| {
    let text = match core::str::from_utf8(data) {
        Ok(text) => text,
        Err(_) => return,
    };
    if let Ok(network) = Network::from_str(text) {
        assert_eq!(
            network.to_string(),
            text,
            "network display must be the input"
        );
        assert_eq!(
            format!("{}:{}", network.namespace(), network.reference()),
            text,
            "namespace:reference must reassemble the input"
        );
        if let Ok(pattern) = NetworkPattern::from_str(text) {
            assert!(
                pattern.matches(&network),
                "a pattern parsed from the same input must match the network"
            );
        }
    }
    if let Ok(pattern) = NetworkPattern::from_str(text) {
        let display = pattern.to_string();
        let again = NetworkPattern::from_str(&display).expect("a displayed pattern must parse");
        assert!(pattern == again, "pattern round-trip mismatch");
    }
});

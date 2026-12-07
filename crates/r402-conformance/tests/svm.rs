//! Solana exact-mechanism conformance tables.

#![allow(
    unused_crate_dependencies,
    reason = "each test binary uses a subset of the dependencies"
)]
#![allow(
    clippy::tests_outside_test_module,
    reason = "requirement-linked test file"
)]
#![allow(clippy::unwrap_used, reason = "test assertions")]

use std::collections::BTreeSet;
use std::str::FromStr;

use r402_svm::error::SvmErrorCode;
use r402_svm::networks::{DEFAULT_ASSETS, SOLANA_DEVNET, SOLANA_MAINNET, SOLANA_TESTNET};
use serde_json::Value;
use solana_address::Address;

fn in_scope() -> Value {
    let path = format!("{}/requirements/in-scope.json", env!("CARGO_MANIFEST_DIR"));
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

#[test]
fn svm_error_table_matches_the_specification() {
    let scope = in_scope();
    let entries = scope
        .get("svm_error_codes")
        .and_then(Value::as_array)
        .unwrap();
    let exceptions: BTreeSet<&str> = entries
        .iter()
        .filter_map(|entry| entry["code"].as_str())
        .filter(|code| code.starts_with("smart_wallet_"))
        .collect();
    assert_eq!(
        exceptions,
        BTreeSet::from([
            "smart_wallet_alt_resolution_not_available",
            "smart_wallet_program_not_allowed"
        ]),
        "the Path 2 spelling exceptions changed"
    );
    let spec: BTreeSet<String> = entries
        .iter()
        .filter_map(|entry| entry["code"].as_str())
        .filter(|code| *code != "smart_wallet_program_not_allowed")
        .map(|code| {
            if code == "smart_wallet_alt_resolution_not_available" {
                // The specification writes the TypeScript spelling in §3.1;
                // every SDK prefixes it as an invalid_exact_svm code.
                "invalid_exact_svm_smart_wallet_alt_resolution_not_available".to_owned()
            } else {
                code.to_owned()
            }
        })
        .collect();
    let ours: BTreeSet<String> = SvmErrorCode::ALL
        .iter()
        .filter(|code| code.is_spec())
        .map(|code| code.as_str().to_owned())
        .collect();
    assert_eq!(spec, ours);
    for code in SvmErrorCode::ALL.iter().filter(|code| !code.is_spec()) {
        assert!(
            !spec.contains(code.as_str()),
            "non-spec code {} appears in the specification table",
            code.as_str()
        );
    }
}

#[test]
fn solana_network_constants_match_the_specification() {
    let scope = in_scope();
    let requirements = scope.get("requirements").and_then(Value::as_array).unwrap();
    let quote = |id: &str| {
        requirements
            .iter()
            .find(|entry| entry["id"].as_str() == Some(id))
            .unwrap()["quote"]
            .as_str()
            .unwrap()
    };
    assert!(quote("CORE-138").contains(SOLANA_MAINNET));
    assert!(quote("CORE-139").contains(SOLANA_DEVNET));
    // The specification does not name testnet; this is the TypeScript
    // reference implementation's constant literal.
    assert_eq!(SOLANA_TESTNET, "solana:4uhcVJyU9pJkvQyS88uRDiswHXSCkY3z");
    let networks = BTreeSet::from([SOLANA_MAINNET, SOLANA_DEVNET, SOLANA_TESTNET]);
    for asset in DEFAULT_ASSETS {
        assert!(networks.contains(asset.network));
        Address::from_str(asset.mint).unwrap();
    }
}

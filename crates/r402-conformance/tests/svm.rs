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
        .map(|code| {
            if code.starts_with("smart_wallet_") {
                // The specification writes the TypeScript spellings in §3.1;
                // every SDK prefixes them as invalid_exact_svm codes.
                format!("invalid_exact_svm_{code}")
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
fn no_vector_is_excluded_for_path2_post_settlement() {
    let path = format!("{}/vectors/verdicts.json", env!("CARGO_MANIFEST_DIR"));
    let verdicts: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let entries = verdicts.as_array().unwrap();
    for id in [
        "GO-0028", "GO-0029", "GO-0030", "GO-0031", "GO-0045", "PY-0047",
    ] {
        let entry = entries
            .iter()
            .find(|entry| entry["id"].as_str() == Some(id))
            .unwrap();
        assert_ne!(
            entry["kind"].as_str().unwrap(),
            "excluded",
            "{id} is a Path 2 replay vector, not an exclusion"
        );
    }
    assert!(
        !entries.iter().any(|entry| {
            entry["kind"].as_str() == Some("excluded")
                && entry["reason"]
                    .as_str()
                    .is_some_and(|reason| reason.contains("Path 2 post-settlement"))
        }),
        "a vector is still excluded solely for Path 2 post-settlement verification"
    );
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

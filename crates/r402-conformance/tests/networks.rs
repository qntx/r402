//! Core specification §11.1: CAIP-2 network identifiers.

#![allow(
    unused_crate_dependencies,
    reason = "each test binary uses a subset of the dependencies"
)]
#![allow(
    clippy::tests_outside_test_module,
    reason = "requirement-linked test file"
)]
#![allow(clippy::unwrap_used, reason = "test assertions")]

use r402_core::network::{Network, NetworkError, NetworkPattern};

/// req: CORE-026
/// req: CORE-130
/// req: CORE-131
/// req: CORE-133
/// req: CORE-134
/// req: CORE-135
/// req: CORE-136
/// req: CORE-137
/// req: CORE-138
/// req: CORE-139
#[test]
fn the_specified_networks_parse() {
    let networks = [
        ("eip155:84532", "eip155", "84532"),
        ("eip155:8453", "eip155", "8453"),
        ("eip155:43113", "eip155", "43113"),
        ("eip155:43114", "eip155", "43114"),
        (
            "solana:5eykt4UsFv8P8NJdTREpY1vzqKqZKvdp",
            "solana",
            "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdp",
        ),
        (
            "solana:EtWTRABZaYq6iMfeYKouRu166VU2xqa1",
            "solana",
            "EtWTRABZaYq6iMfeYKouRu166VU2xqa1",
        ),
    ];
    for (id, namespace, reference) in networks {
        let network: Network = id.parse().unwrap();
        assert_eq!(
            (network.namespace(), network.reference(), network.as_str()),
            (namespace, reference, id)
        );
        assert!(
            format!("{namespace}:*")
                .parse::<NetworkPattern>()
                .unwrap()
                .matches(&network)
        );
    }
    assert_eq!(
        "base-sepolia".parse::<Network>(),
        Err(NetworkError::MissingSeparator),
        "v1 names are not CAIP-2"
    );
}

/// req: CORE-132
#[test]
fn non_blockchain_networks_follow_caip2() {
    for id in ["ach:us", "sepa:eu"] {
        assert_eq!(id.parse::<Network>().unwrap().as_str(), id);
    }
    assert!(
        "ach-transfer-us:x".parse::<Network>().is_err(),
        "a namespace longer than 8 characters is not CAIP-2"
    );
}

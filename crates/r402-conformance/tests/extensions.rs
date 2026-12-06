//! Core specification §5.1.2: clients echo extensions, keeping at least
//! the info they received.

#![allow(
    unused_crate_dependencies,
    reason = "each test binary uses a subset of the dependencies"
)]
#![allow(
    clippy::tests_outside_test_module,
    reason = "requirement-linked test file"
)]
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    reason = "test assertions"
)]

use r402_core::extension::{Extension, merge};
use r402_core::wire::Extensions;
use serde_json::{Value, json};

struct BuilderCode;

impl Extension for BuilderCode {
    fn key(&self) -> &'static str {
        "builder-code"
    }

    fn additive_fields(&self) -> &[&str] {
        &["s"]
    }
}

fn extensions(value: Value) -> Extensions {
    serde_json::from_value(value).unwrap()
}

/// req: CORE-041
/// req: CORE-042
/// req: CORE-043
#[test]
fn server_wins_at_every_leaf_and_clients_only_add() {
    let server = extensions(json!({
        "bazaar": {"info": {"input": {"type": "http", "method": "GET"}, "tags": ["a"]}, "schema": {"type": "object"}},
        "builder-code": {"info": {"a": "server", "s": ["one"]}, "schema": {}}
    }));
    let client = extensions(json!({
        "bazaar": {"info": {"input": {"method": "POST", "body": {"q": 1}}, "tags": ["b"]}, "schema": {"type": "string"}},
        "builder-code": {"info": {"a": "client", "s": ["two", "one"]}},
        "payment-identifier": {"info": {"id": "abc"}}
    }));
    let merged = merge(&server, &client, &[&BuilderCode]).0;
    assert_eq!(
        merged["bazaar"]["info"]["input"],
        json!({"type": "http", "method": "GET", "body": {"q": 1}})
    );
    assert_eq!(
        merged["bazaar"]["info"]["tags"],
        json!(["a"]),
        "arrays are not merged unless declared additive"
    );
    assert_eq!(merged["bazaar"]["schema"], json!({"type": "object"}));
    assert_eq!(merged["builder-code"]["info"]["a"], json!("server"));
    assert_eq!(
        merged["builder-code"]["info"]["s"],
        json!(["one", "two"]),
        "additive arrays gain new client entries"
    );
    assert_eq!(
        merged["payment-identifier"],
        json!({"info": {"id": "abc"}}),
        "clients may add extensions"
    );
    let empty = merge(&server, &Extensions::default(), &[]);
    assert_eq!(
        empty, server,
        "with nothing to add the server's declarations are echoed unchanged"
    );
}

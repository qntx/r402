//! Regression tests for the fake client and server mechanisms.

#![allow(
    unused_crate_dependencies,
    reason = "each test binary uses a subset of the dependencies"
)]
#![allow(clippy::tests_outside_test_module, reason = "test file")]
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "test assertions"
)]

use std::sync::Arc;

use r402_core::flow::{PaymentFlow, resolve_flow};
use r402_core::mechanism::{ClientMechanism, PayloadContext, ServerMechanism};
use r402_core::price::Price;
use r402_core::time::UnixTime;
use r402_core::version::X402Version;
use r402_core::wire::SupportedKind;
use r402_testkit::fake::{FakeClient, FakeServer, request};
use r402_testkit::runtime::ManualRuntime;
use r402_testkit::time::ManualClock;
use serde_json::json;

#[test]
fn fake_client_builds_unique_payloads_inside_the_validity_window() {
    let client = FakeClient::new().unwrap();
    let request = request("server", UnixTime::from_secs(100)).unwrap();
    let requirements = request.payment_requirements;
    let now = UnixTime::from_secs(40);
    let ctx = PayloadContext {
        now,
        extensions: None,
    };
    let clock = Arc::new(ManualClock::new(now));
    let runtime = ManualRuntime::new(clock);
    let (first, second) = runtime.block_on(async move {
        (
            client.create_payload(&requirements, &ctx).await.unwrap(),
            client.create_payload(&requirements, &ctx).await.unwrap(),
        )
    });
    assert_ne!(first.payload["nonce"], second.payload["nonce"]);
    let valid_before = first.payload["validBefore"].as_str().unwrap();
    assert_eq!(valid_before, "100");
}

#[test]
fn fake_client_can_inject_payload_failure() {
    let client = FakeClient::failing().unwrap();
    let request = request("server", UnixTime::from_secs(100)).unwrap();
    let ctx = PayloadContext {
        now: UnixTime::from_secs(40),
        extensions: None,
    };
    let clock = Arc::new(ManualClock::new(UnixTime::from_secs(40)));
    let runtime = ManualRuntime::new(clock);
    let result = runtime.block_on(async move {
        client
            .create_payload(&request.payment_requirements, &ctx)
            .await
    });
    assert!(result.is_err());
}

#[test]
fn fake_server_declares_flows_and_converts_prices() {
    let server = FakeServer::new().unwrap();
    let request = request("server", UnixTime::from_secs(100)).unwrap();
    let requirements = request.payment_requirements;
    let flow = resolve_flow(&requirements, server.flows()).unwrap();
    assert_eq!(flow.method, "fake");
    assert_eq!(flow.flow, PaymentFlow::Authorization);
    let money = server
        .parse_price(&"0.01".parse::<Price>().unwrap(), &requirements.network)
        .unwrap();
    assert_eq!(money.asset, "FAKE");
    assert_eq!(money.amount.as_str(), "10");
    let explicit = r402_core::price::AssetAmount {
        asset: "X".to_owned(),
        amount: "7".parse().unwrap(),
    };
    let passthrough = server
        .parse_price(&Price::Asset(explicit.clone()), &requirements.network)
        .unwrap();
    assert_eq!(passthrough, explicit);
}

#[test]
fn fake_server_merges_kind_extra_without_overwriting() {
    let server = FakeServer::new().unwrap();
    let request = request("server", UnixTime::from_secs(100)).unwrap();
    let mut draft = request.payment_requirements;
    draft.extra = Some(serde_json::Map::new());
    draft
        .extra
        .as_mut()
        .unwrap()
        .insert("keep".to_owned(), json!("draft"));
    let kind = SupportedKind {
        x402_version: X402Version,
        scheme: draft.scheme.clone(),
        network: draft.network.clone(),
        extra: Some(serde_json::Map::from_iter([
            ("keep".to_owned(), json!("kind")),
            ("add".to_owned(), json!("kind")),
        ])),
    };
    let finished = server.finish_requirements(draft, &kind).unwrap();
    let extra = finished.extra.unwrap();
    assert_eq!(extra["keep"], json!("draft"));
    assert_eq!(extra["add"], json!("kind"));
}

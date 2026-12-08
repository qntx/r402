//! Upstream facilitator-request decode vectors replayed through the engine.

#![allow(
    unused_crate_dependencies,
    reason = "each test binary uses a subset of the dependencies"
)]
#![allow(clippy::tests_outside_test_module, reason = "vector fixtures")]
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::missing_assert_message,
    clippy::clone_on_ref_ptr,
    reason = "vector fixtures may panic on failure"
)]

use std::collections::BTreeMap;
use std::sync::Arc;

use r402_core::ledger::MemoryLedger;
use r402_core::mechanism::FacilitatorMechanism;
use r402_core::time::{Clock, UnixTime};
use r402_facilitator::{Facilitator, FacilitatorBuilder, Runtime, Status};
use r402_testkit::fake::{FakeMechanism, NETWORK};
use r402_testkit::runtime::ManualRuntime;
use r402_testkit::time::ManualClock;
use serde::Deserialize;
use serde_json::Value;

#[derive(Debug, Deserialize)]
struct Verdict {
    id: String,
    file: String,
    kind: String,
    #[serde(rename = "type")]
    message: Option<String>,
    expect: Option<String>,
    code: Option<String>,
}

fn load(name: &str) -> String {
    let path = format!(
        "{}/../r402-conformance/vectors/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("{path}: {error}"))
}

fn facilitator(executor: Arc<ManualRuntime>) -> Facilitator {
    let clock = Arc::new(ManualClock::new(UnixTime::from_secs(1_000_000)));
    let ledger_clock: Arc<dyn Clock> = clock.clone();
    let runtime = Runtime {
        clock: clock.clone(),
        sleeper: clock,
        spawn: executor,
    };
    let ledger = Arc::new(MemoryLedger::new(16, ledger_clock));
    let mechanism: Arc<dyn FacilitatorMechanism> = Arc::new(FakeMechanism::scripted(&[]).unwrap());
    FacilitatorBuilder::new(runtime, ledger)
        .register([NETWORK.parse().unwrap()], mechanism)
        .build()
        .unwrap()
}

#[test]
fn upstream_verify_and_settle_request_vectors_follow_the_status_table() {
    let verdicts: Vec<Verdict> = serde_json::from_str(&load("verdicts.json")).unwrap();
    let mut vectors: BTreeMap<(String, String), Value> = BTreeMap::new();
    for file in [
        "sdk-tests-go.json",
        "sdk-tests-py.json",
        "sdk-tests-ts.json",
        "spec-examples.json",
    ] {
        let data: Value = serde_json::from_str(&load(file)).unwrap();
        for vector in data["vectors"].as_array().unwrap() {
            vectors.insert(
                (file.to_owned(), vector["id"].as_str().unwrap().to_owned()),
                vector.clone(),
            );
        }
    }

    let clock = Arc::new(ManualClock::new(UnixTime::from_secs(1_000_000)));
    let executor = ManualRuntime::new(clock);
    let facilitator = facilitator(executor.clone());
    let mut count = 0;
    for verdict in verdicts
        .iter()
        .filter(|v| v.kind == "decode" && v.message.as_deref() == Some("PaymentRequest"))
    {
        let vector = vectors
            .get(&(verdict.file.clone(), verdict.id.clone()))
            .unwrap();
        let endpoint = vector["type"].as_str().unwrap();
        assert!(
            matches!(endpoint, "VerifyRequest" | "SettleRequest"),
            "{} has unexpected request type {endpoint}",
            verdict.id
        );
        let body = serde_json::to_vec(&vector["json"]).unwrap();
        let facilitator = facilitator.clone();
        let is_verify = endpoint == "VerifyRequest";
        let (status, code) = executor.block_on(async move {
            if is_verify {
                let reply = facilitator.handle_verify(Ok(&body), |_, _| Ok(())).await;
                (reply.status, reply.body.invalid_reason)
            } else {
                let reply = facilitator
                    .handle_settle(Ok(&body), &[], |_, _| Ok(()))
                    .await;
                (reply.status, reply.body.error_reason)
            }
        });
        match verdict.expect.as_deref().unwrap() {
            "reject" => {
                assert_eq!(status, Status::BadRequest, "{}", verdict.id);
                assert_eq!(code.as_deref(), verdict.code.as_deref(), "{}", verdict.id);
            }
            "accept" => {
                assert!(
                    !matches!(status, Status::BadRequest | Status::PayloadTooLarge),
                    "{} must decode far enough to hit registry validation, got {status:?}",
                    verdict.id
                );
                assert_eq!(
                    code.as_deref(),
                    Some("unsupported_scheme"),
                    "{}",
                    verdict.id
                );
            }
            other => panic!("unexpected expect {other}"),
        }
        count += 1;
    }
    assert_eq!(
        count, 3,
        "the vendored set currently has three request vectors"
    );
}

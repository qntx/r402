//! The axum router over a real loopback listener.

#![allow(
    unused_crate_dependencies,
    reason = "each test binary uses a subset of the dependencies"
)]
#![allow(clippy::tests_outside_test_module, reason = "router integration test")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::missing_assert_message,
    clippy::shadow_unrelated,
    clippy::print_stdout,
    clippy::cognitive_complexity,
    clippy::too_many_lines,
    reason = "test assertions"
)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use r402_core::BoxFuture;
use r402_core::ledger::MemoryLedger;
use r402_core::limits::MAX_JSON_BYTES;
use r402_core::mechanism::FacilitatorMechanism;
use r402_core::settle::{Backoff, Spawn};
use r402_core::time::{Clock, Sleeper, UnixTime};
use r402_facilitator::{Config, FacilitatorBuilder, RouterConfig, Runtime, router};
use r402_testkit::fake::{ChainScript, FakeMechanism, NETWORK, ObserveStep, request};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

struct TokioClock;

impl Clock for TokioClock {
    fn now(&self) -> UnixTime {
        UnixTime::from_duration(
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap(),
        )
    }
}

struct TokioSleeper;

impl Sleeper for TokioSleeper {
    fn sleep(&self, duration: Duration) -> BoxFuture<'_, ()> {
        Box::pin(tokio::time::sleep(duration))
    }
}

struct TokioSpawn;

impl Spawn for TokioSpawn {
    fn spawn(&self, task: BoxFuture<'static, ()>) {
        drop(tokio::spawn(task));
    }
}

fn now() -> UnixTime {
    TokioClock.now()
}

fn response(parts: &[u8]) -> (u16, BTreeMap<String, String>, Vec<u8>) {
    let end = parts
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .unwrap();
    let head = String::from_utf8(parts[..end].to_vec()).unwrap();
    let mut lines = head.lines();
    let status = lines
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let headers = lines
        .filter_map(|line| {
            line.split_once(':')
                .map(|(name, value)| (name.to_ascii_lowercase(), value.trim().to_owned()))
        })
        .collect();
    (status, headers, parts[end + 4..].to_vec())
}

async fn call(
    port: u16,
    method: &str,
    path: &str,
    body: &[u8],
) -> (u16, BTreeMap<String, String>, Vec<u8>) {
    call_with_headers(port, method, path, body, &[]).await
}

async fn call_with_headers(
    port: u16,
    method: &str,
    path: &str,
    body: &[u8],
    headers: &[(&str, &str)],
) -> (u16, BTreeMap<String, String>, Vec<u8>) {
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    let mut extra = String::new();
    for (name, value) in headers {
        extra.push_str(name);
        extra.push_str(": ");
        extra.push_str(value);
        extra.push_str("\r\n");
    }
    let head = format!(
        "{method} {path} HTTP/1.1\r\nhost: 127.0.0.1\r\ncontent-type: application/json\r\ncontent-length: {}\r\n{extra}connection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.write_all(body).await.unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    response(&raw)
}

fn json(body: &[u8]) -> Value {
    serde_json::from_slice(body).unwrap()
}

/// req: FAC-001
/// req: FAC-003
#[test]
fn router_serves_the_http_contract_and_timeout_detaches_settlement() {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
        .block_on(router_contract());
}

async fn router_contract() {
    let mut scripts = BTreeMap::new();
    scripts.insert("fast".to_owned(), ChainScript::confirmed());
    scripts.insert(
        "slow".to_owned(),
        ChainScript::send(&[
            ObserveStep::NotYet,
            ObserveStep::NotYet,
            ObserveStep::NotYet,
            ObserveStep::NotYet,
            ObserveStep::Confirmed,
        ]),
    );
    let mechanism: Arc<dyn FacilitatorMechanism> = Arc::new(FakeMechanism::new(scripts).unwrap());
    let clock: Arc<dyn Clock> = Arc::new(TokioClock);
    let ledger = Arc::new(MemoryLedger::new(16, clock));
    let runtime = Runtime {
        clock: Arc::new(TokioClock),
        sleeper: Arc::new(TokioSleeper),
        spawn: Arc::new(TokioSpawn),
    };
    let config = Config {
        settle_timeout: Duration::from_secs(5),
        backoff: Backoff {
            initial: Duration::from_millis(10),
            max: Duration::from_millis(20),
        },
        ..Config::default()
    };
    let facilitator = FacilitatorBuilder::new(runtime, ledger)
        .config(config)
        .register([NETWORK.parse().unwrap()], mechanism)
        .build()
        .unwrap();
    let app = router(
        facilitator.clone(),
        RouterConfig {
            request_timeout: Duration::from_millis(20),
        },
    );
    let mut listener = None;
    let mut port = 0;
    for candidate in 18550..=18599 {
        if let Ok(found) = tokio::net::TcpListener::bind(("127.0.0.1", candidate)).await {
            listener = Some(found);
            port = candidate;
            break;
        }
    }
    let listener = listener.expect("no test port available in 18550..=18599");
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let (status, headers, body) = call(port, "GET", "/health", b"").await;
    assert_eq!(status, 200);
    assert_eq!(headers.get("content-type").unwrap(), "application/json");
    assert_eq!(json(&body), serde_json::json!({"status":"ok"}));

    let (status, _, body) = call(port, "GET", "/supported", b"").await;
    assert_eq!(status, 200);
    assert_eq!(json(&body)["kinds"][0]["network"], Value::from(NETWORK));

    let fast = request("fast", now().saturating_add(Duration::from_secs(60))).unwrap();
    let fast_body = serde_json::to_vec(&fast).unwrap();
    let (status, _, body) = call(port, "POST", "/verify", &fast_body).await;
    assert_eq!(status, 200);
    assert_eq!(json(&body)["isValid"], Value::from(true));

    let (status, _, body) = call(port, "POST", "/settle", &fast_body).await;
    assert_eq!(status, 200);
    assert_eq!(json(&body)["success"], Value::from(true));

    let oversized = vec![b'{'; MAX_JSON_BYTES + 1];
    let (status, _, body) = call(port, "POST", "/verify", &oversized).await;
    assert_eq!(status, 413);
    assert_eq!(json(&body)["invalidReason"], Value::from("invalid_payload"));

    let slow = request("slow", now().saturating_add(Duration::from_secs(60))).unwrap();
    let slow_body = serde_json::to_vec(&slow).unwrap();
    let (status, _, body) = call_with_headers(
        port,
        "POST",
        "/settle",
        &slow_body,
        &[("idempotency-key", "router-slow")],
    )
    .await;
    assert_eq!(status, 504);
    let timeout_body = json(&body);
    assert_eq!(
        timeout_body["errorReason"],
        Value::from("unexpected_settle_error")
    );
    assert_eq!(
        timeout_body["errorMessage"],
        Value::from(
            "timed out; the settlement continues, retry with the same Idempotency-Key for its outcome"
        )
    );

    let mut replayed = None;
    for _ in 0..30 {
        tokio::time::sleep(Duration::from_millis(30)).await;
        let (status, _, body) = call_with_headers(
            port,
            "POST",
            "/settle",
            &slow_body,
            &[("idempotency-key", "router-slow")],
        )
        .await;
        assert_eq!(status, 200);
        let body = json(&body);
        if body["success"].as_bool() == Some(true) {
            replayed = Some(body);
            break;
        }
    }
    let replayed = replayed.expect("the detached settlement never completed");
    assert_eq!(replayed["transaction"], Value::from("tx-slow-1"));

    let keyed = request("keyed", now().saturating_add(Duration::from_secs(60))).unwrap();
    let keyed_body = serde_json::to_vec(&keyed).unwrap();
    let (status, _, body) = call_with_headers(
        port,
        "POST",
        "/settle",
        &keyed_body,
        &[("idempotency-key", "router-key")],
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(json(&body)["success"], Value::from(true));

    for headers in [
        vec![("idempotency-key", "not visible ascii")],
        vec![("idempotency-key", "one"), ("idempotency-key", "two")],
    ] {
        let (status, _, body) =
            call_with_headers(port, "POST", "/settle", &keyed_body, &headers).await;
        assert_eq!(status, 400);
        assert_eq!(json(&body)["errorReason"], Value::from("invalid_payload"));
    }

    facilitator.shutdown(Duration::ZERO).await;
    let (status, _, body) = call(port, "GET", "/health", b"").await;
    assert_eq!(status, 503);
    assert_eq!(json(&body), serde_json::json!({"status":"shutting_down"}));

    server.abort();
}

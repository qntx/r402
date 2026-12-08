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
    clippy::clone_on_ref_ptr,
    clippy::excessive_nesting,
    clippy::significant_drop_tightening,
    clippy::unwrap_in_result,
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
            authorize: None,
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

// req-free: authorization hook contract, in-memory over `oneshot`.
mod authorization {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use axum::extract::Request;
    use axum::middleware::{self, Next};
    use http::StatusCode;
    use r402_core::ledger::MemoryLedger;
    use r402_core::mechanism::FacilitatorMechanism;
    use r402_core::network::Network;
    use r402_core::scheme::Scheme;
    use r402_core::settlement::{Reservation, SettlementKey, SettlementLedger};
    use r402_facilitator::{
        Authorize, Denial, Facilitator, Observer, Operation, Outcome, RouterConfig, router,
    };
    use serde_json::Value;
    use tower::ServiceExt;

    use super::{
        ChainScript, FakeMechanism, NETWORK, ObserveStep, Runtime, TokioClock, TokioSleeper,
        TokioSpawn, request,
    };
    use crate::FacilitatorBuilder;

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct KeyId(String);

    struct Hook {
        calls: AtomicUsize,
        seen: Mutex<Vec<(Option<String>, Network, Scheme)>>,
        verdict: Result<(), Denial>,
    }

    impl Authorize for Hook {
        fn authorize(
            &self,
            parts: &http::request::Parts,
            network: &Network,
            scheme: &Scheme,
        ) -> Result<(), Denial> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let key = parts.extensions.get::<KeyId>().map(|key| key.0.clone());
            self.seen
                .lock()
                .unwrap()
                .push((key, network.clone(), scheme.clone()));
            self.verdict
        }
    }

    fn engine_with_observer(
        scripts: std::collections::BTreeMap<String, ChainScript>,
        observer: Option<Arc<dyn Observer>>,
    ) -> (Facilitator, Arc<MemoryLedger>) {
        let mechanism: Arc<dyn FacilitatorMechanism> =
            Arc::new(FakeMechanism::new(scripts).unwrap());
        let clock: Arc<dyn r402_core::time::Clock> = Arc::new(TokioClock);
        let ledger = Arc::new(MemoryLedger::new(16, clock));
        let runtime = Runtime {
            clock: Arc::new(TokioClock),
            sleeper: Arc::new(TokioSleeper),
            spawn: Arc::new(TokioSpawn),
        };
        let builder = FacilitatorBuilder::new(runtime, ledger.clone())
            .register([NETWORK.parse().unwrap()], mechanism);
        let facilitator = match observer {
            Some(observer) => builder.observer(observer).build().unwrap(),
            None => builder.build().unwrap(),
        };
        (facilitator, ledger)
    }

    fn hooked_app(
        verdict: Result<(), Denial>,
    ) -> (axum::Router, Arc<Hook>, Facilitator, Arc<MemoryLedger>) {
        let (facilitator, ledger) = engine_with_observer(std::collections::BTreeMap::new(), None);
        let hook = Arc::new(Hook {
            calls: AtomicUsize::new(0),
            seen: Mutex::new(Vec::new()),
            verdict,
        });
        let app = router(
            facilitator.clone(),
            RouterConfig {
                authorize: Some(hook.clone()),
                ..RouterConfig::default()
            },
        )
        .layer(middleware::from_fn(
            |mut request: Request, next: Next| async move {
                request
                    .extensions_mut()
                    .insert(KeyId("caller-key".to_owned()));
                next.run(request).await
            },
        ));
        (app, hook, facilitator, ledger)
    }

    fn post(path: &str, body: Vec<u8>) -> http::Request<axum::body::Body> {
        http::Request::post(path)
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body))
            .unwrap()
    }

    async fn body_json(response: axum::response::Response) -> (StatusCode, String, Value) {
        let status = response.status();
        let content_type = response
            .headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        (
            status,
            content_type,
            serde_json::from_slice(&bytes).unwrap(),
        )
    }

    fn valid_body(nonce: &str) -> Vec<u8> {
        let valid_until = super::now().saturating_add(Duration::from_secs(60));
        serde_json::to_vec(&request(nonce, valid_until).unwrap()).unwrap()
    }

    use std::time::Duration;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_hook_sees_the_extension_and_the_decoded_network_and_scheme() {
        let (app, hook, _, _) = hooked_app(Ok(()));
        let response = app
            .oneshot(post("/verify", valid_body("hook-verify")))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let seen = hook.seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        let (key, network, scheme) = &seen[0];
        assert_eq!(key.as_deref(), Some("caller-key"));
        assert_eq!(*network, NETWORK.parse().unwrap());
        assert_eq!(*scheme, "fake".parse().unwrap());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn denied_replies_are_403_and_429_with_the_x402_bodies() {
        let (app, _, _, _) = hooked_app(Err(Denial::Forbidden("forbidden_network")));
        let response = app
            .oneshot(post("/verify", valid_body("denied-verify")))
            .await
            .unwrap();
        let (status, content_type, body) = body_json(response).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(content_type, "application/json");
        assert_eq!(
            body["invalidReason"],
            Value::from("unexpected_verify_error")
        );
        assert_eq!(body["invalidMessage"], Value::from("forbidden_network"));

        let (app, _, _, _) = hooked_app(Err(Denial::TooManyRequests("allowance_exhausted")));
        let response = app
            .oneshot(post("/settle", valid_body("denied-settle")))
            .await
            .unwrap();
        let (status, content_type, body) = body_json(response).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(content_type, "application/json");
        assert_eq!(body["errorReason"], Value::from("unexpected_settle_error"));
        assert_eq!(body["errorMessage"], Value::from("allowance_exhausted"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_hook_is_not_called_for_malformed_unknown_unserved_or_oversized() {
        let (app, hook, _, _) = hooked_app(Ok(()));
        let mut unknown: Value = serde_json::from_slice(&valid_body("hook-unknown")).unwrap();
        unknown["paymentRequirements"]["scheme"] = Value::from("other");
        unknown["paymentPayload"]["accepted"]["scheme"] = Value::from("other");
        let mut unserved: Value = serde_json::from_slice(&valid_body("hook-unserved")).unwrap();
        unserved["paymentRequirements"]["network"] = Value::from("fake:2");
        unserved["paymentPayload"]["accepted"]["network"] = Value::from("fake:2");
        let oversized = vec![b'{'; r402_core::limits::MAX_JSON_BYTES + 1];
        let oversized_status = {
            let mut statuses = Vec::new();
            for body in [
                b"{".to_vec(),
                serde_json::to_vec(&unknown).unwrap(),
                serde_json::to_vec(&unserved).unwrap(),
            ] {
                let response = app.clone().oneshot(post("/verify", body)).await.unwrap();
                statuses.push(response.status());
            }
            let response = app
                .clone()
                .oneshot(post("/verify", oversized))
                .await
                .unwrap();
            statuses.push(response.status());
            statuses
        };
        assert_eq!(
            oversized_status,
            vec![
                StatusCode::BAD_REQUEST,
                StatusCode::OK,
                StatusCode::OK,
                StatusCode::PAYLOAD_TOO_LARGE
            ],
            "malformed is 400, unknown and unserved are 200 rejections, oversized is 413"
        );
        assert_eq!(
            hook.calls.load(Ordering::SeqCst),
            0,
            "the hook never runs without a served scheme and network"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_denied_settle_never_reaches_the_ledger_and_holds_no_slot() {
        let (app, _, facilitator, ledger) = hooked_app(Err(Denial::Forbidden("no")));
        let response = app
            .oneshot(post("/settle", valid_body("denied-ledger")))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(facilitator.in_flight().settle, 0);
        let reservation = ledger
            .reserve(
                &SettlementKey::new("fake:denied-ledger"),
                None,
                Duration::from_secs(60),
            )
            .await
            .unwrap();
        assert!(
            matches!(reservation, Reservation::Acquired(_)),
            "a denied settle never reaches the ledger"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_timed_out_request_reports_abandoned() {
        use r402_facilitator::Finished;

        #[derive(Default)]
        struct Events {
            finished: Mutex<Vec<(Operation, Outcome)>>,
        }
        impl Observer for Events {
            fn started(&self, _: Operation) {}
            fn finished(&self, event: &Finished<'_>) {
                self.finished
                    .lock()
                    .unwrap()
                    .push((event.operation, event.outcome));
            }
        }
        let events = Arc::new(Events::default());
        let observer: Arc<dyn Observer> = events.clone();
        let mut scripts = std::collections::BTreeMap::new();
        scripts.insert("slow".to_owned(), ChainScript::send(&[ObserveStep::Hang]));
        let (facilitator, _) = engine_with_observer(scripts, Some(observer));
        let app = router(
            facilitator,
            RouterConfig {
                request_timeout: Duration::from_millis(20),
                ..RouterConfig::default()
            },
        );
        let response = app
            .oneshot(post("/settle", valid_body("slow")))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(
            *events.finished.lock().unwrap(),
            vec![(Operation::Settle, Outcome::Abandoned)],
            "the dropped operation reports Abandoned exactly once"
        );
    }
}

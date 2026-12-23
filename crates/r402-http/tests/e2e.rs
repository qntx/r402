//! End-to-end HTTP transport tests.

#![allow(
    unused_crate_dependencies,
    reason = "each test binary uses a subset of the dependencies"
)]
#![allow(clippy::tests_outside_test_module, reason = "integration test file")]
#![allow(
    unused_qualifications,
    unused_mut,
    dead_code,
    clippy::format_push_string,
    clippy::assert_is_empty,
    clippy::unused_async,
    reason = "end-to-end test scaffolding favors explicit types and reuse"
)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::missing_assert_message,
    clippy::clone_on_ref_ptr,
    clippy::shadow_unrelated,
    clippy::excessive_nesting,
    clippy::cognitive_complexity,
    clippy::too_many_lines,
    clippy::redundant_clone,
    clippy::large_types_passed_by_value,
    reason = "test assertions"
)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;

/// Loopback test client: the macOS system proxy otherwise swallows requests
/// to 127.0.0.1 and every end-to-end test fails inscrutably.
fn http() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("loopback test client")
}

fn remote(url: reqwest::Url, config: RemoteConfig) -> RemoteFacilitator {
    RemoteFacilitator::new(
        url,
        Arc::new(ReqwestTransport::with_client(http())),
        Arc::new(TokioRuntime),
        config,
    )
}
use axum::routing::get;
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use r402_client::Client;
use r402_core::BoxFuture;
use r402_core::amount::Amount;
use r402_core::entropy::OsEntropy;
use r402_core::error::{ErrorCode, Fault, FaultKind, Rejection};
use r402_core::header;
use r402_core::ledger::MemoryLedger;
use r402_core::mechanism::{ClientMechanism, FacilitatorMechanism, ServerMechanism};
use r402_core::network::{Network, NetworkPattern};
use r402_core::price::{AssetAmount, Price};
use r402_core::settle::Spawn;
use r402_core::settlement::ClaimantKey;
use r402_core::time::Clock;
use r402_core::wire::{
    Extensions, Object, PaymentRequest, PaymentRequired, ResourceInfo, SettleResponse,
    SupportedResponse, VerifyResponse,
};
use r402_facilitator::{Facilitator, FacilitatorBuilder, RouterConfig, Runtime};
use r402_http::runtime::{SystemClock, TokioRuntime};
use r402_http::{
    InProcess, LayerConfig, PayLayer, PayService, PaymentLayer, RemoteConfig, RemoteFacilitator,
    Routes, SettleAmount, receipt,
};
use r402_server::{FacilitatorPort, Offer, ResourceServer, Route, ServerConfig};
use r402_testkit::fake::{FakeClient, FakeMechanism, FakeServer, NETWORK};
use r402_transport::ReqwestTransport;
use serde_json::Value;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tower::{Layer as _, Service, ServiceExt};

const BODY: &str = "paid-body";

async fn protected() -> &'static str {
    BODY
}

async fn failing() -> axum::http::StatusCode {
    axum::http::StatusCode::INTERNAL_SERVER_ERROR
}

fn object(entries: &[(&str, &str)]) -> Object {
    entries
        .iter()
        .map(|(key, value)| ((*key).to_owned(), Value::from(*value)))
        .collect()
}

fn offer(flow: Option<&str>) -> Offer {
    Offer {
        scheme: "fake".parse().unwrap(),
        network: NETWORK.parse().unwrap(),
        price: Price::Asset(AssetAmount {
            asset: "FAKE".to_owned(),
            amount: Amount::from(1000_u128),
        }),
        pay_to: "merchant".to_owned(),
        max_timeout_seconds: 60,
        extra: flow.map(|flow| object(&[("paymentFlow", flow)])),
    }
}

fn route(flow: Option<&str>, streaming: bool, url: String) -> Route {
    Route {
        resource: ResourceInfo {
            url,
            description: Some("test resource".to_owned()),
            mime_type: Some("text/plain".to_owned()),
            service_name: None,
            tags: None,
            icon_url: None,
        },
        offers: vec![offer(flow)],
        extensions: None,
        streaming,
    }
}

fn runtime() -> Runtime {
    Runtime {
        clock: Arc::new(SystemClock),
        sleeper: Arc::new(TokioRuntime),
        spawn: Arc::new(TokioRuntime),
    }
}

fn arc_port<T: FacilitatorPort + 'static>(port: T) -> Arc<dyn FacilitatorPort> {
    Arc::new(port)
}

fn arc_facilitator_mechanism(mechanism: Arc<FakeMechanism>) -> Arc<dyn FacilitatorMechanism> {
    mechanism
}

fn arc_client_mechanism<T: ClientMechanism + 'static>(mechanism: T) -> Arc<dyn ClientMechanism> {
    Arc::new(mechanism)
}

fn arc_server_mechanism<T: ServerMechanism + 'static>(mechanism: T) -> Arc<dyn ServerMechanism> {
    Arc::new(mechanism)
}

fn facilitator(
    mechanism: Arc<FakeMechanism>,
    ledger: Arc<MemoryLedger>,
    config: r402_facilitator::Config,
) -> Facilitator {
    let network: Network = NETWORK.parse().unwrap();
    FacilitatorBuilder::new(runtime(), ledger)
        .config(config)
        .register(
            [NetworkPattern::Exact(network)],
            arc_facilitator_mechanism(mechanism),
        )
        .build()
        .unwrap()
}

fn buyer() -> Arc<Client> {
    Arc::new(
        Client::builder(Arc::new(SystemClock))
            .mechanism(arc_client_mechanism(FakeClient::new().unwrap()))
            .build()
            .unwrap(),
    )
}

async fn serve(app: Router) -> (JoinHandle<()>, u16) {
    for port in 18550..=18599 {
        if let Ok(listener) = TcpListener::bind(("127.0.0.1", port)).await {
            let port = listener.local_addr().unwrap().port();
            let task = tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap();
            });
            return (task, port);
        }
    }
    panic!("no test port free");
}

struct Harness {
    url: String,
    service: PayService<reqwest::Client>,
    mechanism: Arc<FakeMechanism>,
    ledger: Arc<MemoryLedger>,
    handler_calls: Arc<std::sync::atomic::AtomicUsize>,
    server: Arc<ResourceServer>,
    facilitator_url: Option<String>,
    _seller: JoinHandle<()>,
    _facilitator: Option<JoinHandle<()>>,
}

#[derive(Clone, Copy)]
enum Variant {
    InProcess,
    Remote,
}

async fn harness(variant: Variant, streaming: bool) -> Harness {
    harness_with_scripts(
        variant,
        streaming,
        BTreeMap::new(),
        r402_facilitator::Config::default(),
    )
    .await
}

async fn seller_with_port(
    facilitator_port: Arc<dyn FacilitatorPort>,
    upfront: bool,
    streaming: bool,
    layer_config: LayerConfig,
    cors: bool,
) -> (
    Arc<ResourceServer>,
    JoinHandle<()>,
    u16,
    Arc<std::sync::atomic::AtomicUsize>,
) {
    let flow = (upfront || streaming).then_some("upfront");
    let resource = route(flow, streaming, "http://example.test/paid".to_owned());
    let server = ResourceServer::builder(
        facilitator_port,
        Arc::new(SystemClock),
        Arc::new(TokioRuntime),
        Arc::new(OsEntropy),
    )
    .config(ServerConfig {
        reconcile_delay: Duration::from_millis(30),
        ..ServerConfig::default()
    })
    .mechanism(arc_server_mechanism(
        r402_testkit::fake::FakeServer::new().unwrap(),
    ))
    .route("paid", resource)
    .build()
    .unwrap();
    let server = Arc::new(server);
    let base = if streaming {
        Routes::new().streaming_route(axum::http::Method::GET, "/paid", "paid")
    } else {
        Routes::new().route(axum::http::Method::GET, "/paid", "paid")
    };
    let routes = base.route(axum::http::Method::POST, "/paid", "paid").route(
        axum::http::Method::GET,
        "/failing",
        "paid",
    );
    let layer = PaymentLayer::new(Arc::clone(&server), routes, layer_config);
    let handler_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let make_handler = || {
        let count = Arc::clone(&handler_calls);
        move || {
            let count = Arc::clone(&count);
            async move {
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                BODY
            }
        }
    };
    let app = Router::new()
        .route("/paid", get(make_handler()).post(make_handler()))
        .route("/failing", get(failing))
        .route("/free", get(make_handler()))
        .layer(layer);
    let app = if cors {
        app.layer(
            tower_http::cors::CorsLayer::new()
                .allow_origin(tower_http::cors::AllowOrigin::mirror_request())
                .allow_methods([
                    axum::http::Method::GET,
                    axum::http::Method::POST,
                    axum::http::Method::OPTIONS,
                ])
                .allow_headers(r402_http::ALLOW_HEADERS)
                .expose_headers([
                    axum::http::HeaderName::from_static("x-app"),
                    r402_http::EXPOSE_HEADERS[0].clone(),
                    r402_http::EXPOSE_HEADERS[1].clone(),
                ])
                .max_age(Duration::from_secs(600)),
        )
    } else {
        app
    };
    let (seller, seller_port) = serve(app).await;
    (server, seller, seller_port, handler_calls)
}

async fn harness_with_scripts(
    variant: Variant,
    streaming: bool,
    scripts: BTreeMap<String, r402_testkit::fake::ChainScript>,
    facilitator_config: r402_facilitator::Config,
) -> Harness {
    harness_mode(variant, streaming, streaming, scripts, facilitator_config).await
}

async fn harness_mode(
    variant: Variant,
    upfront: bool,
    streaming: bool,
    scripts: BTreeMap<String, r402_testkit::fake::ChainScript>,
    facilitator_config: r402_facilitator::Config,
) -> Harness {
    let mechanism = Arc::new(FakeMechanism::new(scripts).unwrap());
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let ledger = Arc::new(MemoryLedger::new(1024, Arc::clone(&clock)));
    let engine = facilitator(
        Arc::clone(&mechanism),
        Arc::clone(&ledger),
        facilitator_config,
    );
    let mut facilitator_url = None;
    let (facilitator_port_obj, facilitator_task) = match variant {
        Variant::InProcess => (arc_port(InProcess(engine)), None),
        Variant::Remote => {
            let router = r402_facilitator::router(
                engine,
                RouterConfig {
                    request_timeout: Duration::from_millis(500),
                    authorize: None,
                },
            );
            let (task, facilitator_port) = serve(router).await;
            facilitator_url = Some(format!("http://127.0.0.1:{facilitator_port}/"));
            let url = facilitator_url.clone().unwrap().parse().unwrap();
            let remote = remote(
                url,
                RemoteConfig {
                    verify_timeout: Duration::from_millis(300),
                    settle_timeout: Duration::from_millis(900),
                    supported_timeout: Duration::from_millis(300),
                    retries: 0,
                    retry_delay: Duration::from_millis(10),
                },
            );
            (arc_port(remote), Some(task))
        }
    };
    let (server, seller, seller_port, handler_calls) = seller_with_port(
        facilitator_port_obj,
        upfront,
        streaming,
        LayerConfig::default(),
        false,
    )
    .await;
    let service = PayLayer::new(buyer()).layer(http());
    Harness {
        url: format!("http://127.0.0.1:{seller_port}"),
        service,
        mechanism,
        ledger,
        handler_calls,
        server,
        facilitator_url,
        _seller: seller,
        _facilitator: facilitator_task,
    }
}

async fn get_paid(service: &mut PayService<reqwest::Client>, url: &str) -> reqwest::Response {
    let request = http().get(format!("{url}/paid")).build().unwrap();
    service.ready().await.unwrap().call(request).await.unwrap()
}

fn decode_required(response: &reqwest::Response) -> PaymentRequired {
    let value = response.headers().get("payment-required").unwrap();
    header::decode(value.to_str().unwrap()).unwrap()
}

fn decode_receipt(response: &reqwest::Response) -> SettleResponse {
    let value = response.headers().get("payment-response").unwrap();
    header::decode(value.to_str().unwrap()).unwrap()
}

async fn happy_path(variant: Variant) {
    let mut harness = harness(variant, false).await;
    let response = get_paid(&mut harness.service, &harness.url).await;
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert!(receipt(&response).is_some());
    assert!(receipt(&response).unwrap().success);
    assert!(response.headers().contains_key("payment-response"));
    assert_eq!(response.text().await.unwrap(), BODY);
}

/// req: CORE-001
/// req: CORE-002
/// req: CORE-003
/// req: CORE-004
/// req: CORE-005
/// req: HTTP-001
/// req: HTTP-004
/// req: HTTP-006
/// req: HTTP-037
/// req: HTTP-038
/// req: HTTP-042
/// req: FAC-002
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn happy_path_authorization_in_process() {
    happy_path(Variant::InProcess).await;
}

/// req: FAC-002
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn happy_path_authorization_remote() {
    happy_path(Variant::Remote).await;
}

async fn happy_upfront(variant: Variant) {
    let mut harness = harness_mode(
        variant,
        true,
        false,
        BTreeMap::new(),
        r402_facilitator::Config::default(),
    )
    .await;
    let mut response = get_paid(&mut harness.service, &harness.url).await;
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert!(receipt(&response).unwrap().success);
    assert_eq!(response.text().await.unwrap(), BODY);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn happy_path_upfront_in_process() {
    happy_upfront(Variant::InProcess).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn happy_path_upfront_remote() {
    happy_upfront(Variant::Remote).await;
}

/// req: HTTP-037
/// req: HTTP-039
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_ra_10_malformed_header_is_400_with_payment_required() {
    let harness = harness(Variant::InProcess, false).await;
    let client = http();
    for value in ["!", "===="] {
        let response = client
            .get(format!("{}/paid", harness.url))
            .header("payment-signature", value)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
        assert_eq!(
            decode_required(&response).error.as_deref(),
            Some("invalid_payload")
        );
        assert_eq!(response.text().await.unwrap(), "{}");
    }

    let response = client
        .get(format!("{}/paid", harness.url))
        .header("payment-signature", "!")
        .header("payment-signature", "!")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    assert_eq!(
        decode_required(&response).error.as_deref(),
        Some("invalid_payload")
    );

    let response = client
        .get(format!("{}/paid", harness.url))
        .header(
            "payment-signature",
            reqwest::header::HeaderValue::from_bytes(&[0xff]).unwrap(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);

    let large = "a".repeat(r402_core::limits::MAX_HEADER_BYTES + 1);
    let response = client
        .get(format!("{}/paid", harness.url))
        .header("payment-signature", large)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    assert_eq!(
        decode_required(&response).error.as_deref(),
        Some("invalid_payload")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_srv_1_handler_failure_never_settles_even_concurrently() {
    let mut harness = harness(Variant::InProcess, false).await;
    let mut tasks = Vec::new();
    for _ in 0..20 {
        let mut service = harness.service.clone();
        let url = harness.url.clone();
        tasks.push(tokio::spawn(async move {
            let request = http().get(format!("{url}/failing")).build().unwrap();
            service.ready().await.unwrap().call(request).await.unwrap()
        }));
    }
    for task in tasks {
        let mut response = task.await.unwrap();
        assert_eq!(
            response.status(),
            reqwest::StatusCode::INTERNAL_SERVER_ERROR
        );
        assert!(!response.headers().contains_key("payment-response"));
        assert_eq!(response.text().await.unwrap(), "");
    }
    let prepared: u32 = (0..20)
        .map(|index| harness.mechanism.prepared(&format!("client-{index}")))
        .sum();
    assert_eq!(prepared, 0);
}

struct LoseFirstSettle {
    inner: Arc<dyn FacilitatorPort>,
    lost: std::sync::atomic::AtomicBool,
}

impl LoseFirstSettle {
    fn new(inner: Arc<dyn FacilitatorPort>) -> Self {
        Self {
            inner,
            lost: std::sync::atomic::AtomicBool::new(false),
        }
    }
}

impl FacilitatorPort for LoseFirstSettle {
    fn verify<'a>(
        &'a self,
        request: &'a PaymentRequest,
    ) -> BoxFuture<'a, Result<VerifyResponse, Fault>> {
        self.inner.verify(request)
    }

    fn settle<'a>(
        &'a self,
        request: &'a PaymentRequest,
        claimant: &'a ClaimantKey,
    ) -> BoxFuture<'a, Result<SettleResponse, Fault>> {
        Box::pin(async move {
            let answer = self.inner.settle(request, claimant).await;
            if self.lost.swap(true, std::sync::atomic::Ordering::SeqCst) {
                answer
            } else {
                Err(Fault::bare(FaultKind::Network))
            }
        })
    }

    fn supported(&self) -> BoxFuture<'_, Result<SupportedResponse, Fault>> {
        self.inner.supported()
    }
}

async fn lossy_settle_harness(variant: Variant, upfront: bool) -> Harness {
    let mechanism = Arc::new(FakeMechanism::new(BTreeMap::new()).unwrap());
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let ledger = Arc::new(MemoryLedger::new(1024, Arc::clone(&clock)));
    let engine = facilitator(
        Arc::clone(&mechanism),
        Arc::clone(&ledger),
        r402_facilitator::Config::default(),
    );
    let mut facilitator_url = None;
    let (port, facilitator_task) = match variant {
        Variant::InProcess => {
            let inner = arc_port(InProcess(engine));
            (arc_port(LoseFirstSettle::new(inner)), None)
        }
        Variant::Remote => {
            type Lost = Arc<std::sync::atomic::AtomicBool>;
            async fn lose_first(
                axum::extract::State(lost): axum::extract::State<Lost>,
                request: axum::extract::Request,
                next: axum::middleware::Next,
            ) -> axum::response::Response {
                let settle = request.uri().path() == "/settle";
                let response = next.run(request).await;
                if settle && !lost.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    axum::http::StatusCode::BAD_GATEWAY.into_response()
                } else {
                    response
                }
            }
            use axum::response::IntoResponse;
            let lost = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let router = r402_facilitator::router(engine, RouterConfig::default())
                .layer(axum::middleware::from_fn_with_state(lost, lose_first));
            let (task, facilitator_port) = serve(router).await;
            let base = format!("http://127.0.0.1:{facilitator_port}/");
            facilitator_url = Some(base.clone());
            let remote = remote(
                base.parse().unwrap(),
                RemoteConfig {
                    verify_timeout: Duration::from_millis(300),
                    settle_timeout: Duration::from_millis(900),
                    supported_timeout: Duration::from_millis(300),
                    retries: 0,
                    retry_delay: Duration::from_millis(10),
                },
            );
            (arc_port(remote), Some(task))
        }
    };
    let (server, seller, seller_port, handler_calls) =
        seller_with_port(port, upfront, false, LayerConfig::default(), false).await;
    Harness {
        url: format!("http://127.0.0.1:{seller_port}"),
        service: PayLayer::new(buyer()).layer(http()),
        mechanism,
        ledger,
        handler_calls,
        server,
        facilitator_url,
        _seller: seller,
        _facilitator: facilitator_task,
    }
}

async fn assert_duplicate_replay(
    harness: &Harness,
    signed: String,
    required: &PaymentRequired,
    upfront: bool,
) {
    let mut replay = http()
        .get(format!("{}/paid", harness.url))
        .header("payment-signature", signed)
        .send()
        .await
        .unwrap();
    assert_eq!(replay.status(), reqwest::StatusCode::PAYMENT_REQUIRED);
    if upfront {
        assert_eq!(
            decode_required(&replay).error.as_deref(),
            Some("duplicate_settlement")
        );
    } else {
        assert!(!replay.headers().contains_key("payment-required"));
    }
    let receipt = decode_receipt(&replay);
    assert!(!receipt.success);
    assert_eq!(
        receipt.error_reason.as_deref(),
        Some("duplicate_settlement")
    );
    assert_eq!(receipt.transaction, "tx-raw-0-1");
    assert_eq!(receipt.network, required.accepts[0].network);
    assert_eq!(receipt.payer.as_deref(), Some("payer"));
    assert_eq!(replay.text().await.unwrap(), "{}");
}

/// req: SCHEME-EXACT-025
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn seller_retry_after_a_lost_settle_response_delivers_exactly_once() {
    for upfront in [false, true] {
        for variant in [Variant::InProcess, Variant::Remote] {
            let harness = lossy_settle_harness(variant, upfront).await;
            let client = http();
            let required = first_required(&client, &harness.url).await;
            let signed = signed_header(&required, |_| {});
            let mut first = client
                .get(format!("{}/paid", harness.url))
                .header("payment-signature", signed.clone())
                .send()
                .await
                .unwrap();
            assert_eq!(first.status(), reqwest::StatusCode::OK);
            assert_eq!(first.text().await.unwrap(), BODY);
            assert_eq!(harness.mechanism.prepared("raw-0"), 1);
            assert_eq!(harness.mechanism.landed("raw-0"), 1);
            assert_duplicate_replay(&harness, signed, &required, upfront).await;
            assert_eq!(harness.mechanism.prepared("raw-0"), 1);
            assert_eq!(harness.mechanism.landed("raw-0"), 1);
        }
    }
}

struct HandleSpawn(tokio::runtime::Handle);

impl Spawn for HandleSpawn {
    fn spawn(&self, task: BoxFuture<'static, ()>) {
        self.0.spawn(task);
    }
}

fn engine_on_runtime(
    mechanism: Arc<FakeMechanism>,
    ledger: Arc<MemoryLedger>,
    handle: tokio::runtime::Handle,
    config: r402_facilitator::Config,
) -> Facilitator {
    let network: Network = NETWORK.parse().unwrap();
    FacilitatorBuilder::new(
        Runtime {
            clock: Arc::new(SystemClock),
            sleeper: Arc::new(TokioRuntime),
            spawn: Arc::new(HandleSpawn(handle)),
        },
        ledger,
    )
    .config(config)
    .register(
        [NetworkPattern::Exact(network)],
        arc_facilitator_mechanism(mechanism),
    )
    .build()
    .unwrap()
}

struct SwapPort {
    current: std::sync::Mutex<Arc<dyn FacilitatorPort>>,
}

impl SwapPort {
    fn new(current: Arc<dyn FacilitatorPort>) -> Self {
        Self {
            current: std::sync::Mutex::new(current),
        }
    }

    fn swap(&self, next: Arc<dyn FacilitatorPort>) {
        *self.current.lock().unwrap() = next;
    }

    fn current(&self) -> Arc<dyn FacilitatorPort> {
        Arc::clone(&self.current.lock().unwrap())
    }
}

impl FacilitatorPort for SwapPort {
    fn verify<'a>(
        &'a self,
        request: &'a PaymentRequest,
    ) -> BoxFuture<'a, Result<VerifyResponse, Fault>> {
        let inner = self.current();
        Box::pin(async move { inner.verify(request).await })
    }

    fn settle<'a>(
        &'a self,
        request: &'a PaymentRequest,
        claimant: &'a ClaimantKey,
    ) -> BoxFuture<'a, Result<SettleResponse, Fault>> {
        let inner = self.current();
        Box::pin(async move { inner.settle(request, claimant).await })
    }

    fn supported(&self) -> BoxFuture<'_, Result<SupportedResponse, Fault>> {
        let inner = self.current();
        Box::pin(async move { inner.supported().await })
    }
}

type CurrentEngine = Arc<std::sync::Mutex<Facilitator>>;

fn restart_reply(status: r402_facilitator::Status, body: Vec<u8>) -> axum::response::Response {
    use axum::response::IntoResponse;
    (
        axum::http::StatusCode::from_u16(status.code()).unwrap(),
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        body,
    )
        .into_response()
}

async fn restart_verify(
    axum::extract::State(current): axum::extract::State<CurrentEngine>,
    request: axum::extract::Request,
) -> axum::response::Response {
    let bytes = axum::body::to_bytes(request.into_body(), r402_core::limits::MAX_JSON_BYTES).await;
    let body = bytes
        .as_ref()
        .map(AsRef::as_ref)
        .map_err(|_| r402_facilitator::TooLarge);
    let engine = current.lock().unwrap().clone();
    {
        let reply = engine.handle_verify(body, |_, _| Ok(())).await;
        restart_reply(reply.status, serde_json::to_vec(&reply.body).unwrap())
    }
}

async fn restart_settle(
    axum::extract::State(current): axum::extract::State<CurrentEngine>,
    request: axum::extract::Request,
) -> axum::response::Response {
    let idempotency_keys: Vec<Vec<u8>> = request
        .headers()
        .get_all(ClaimantKey::HEADER)
        .iter()
        .map(|value| value.as_bytes().to_vec())
        .collect();
    let bytes = axum::body::to_bytes(request.into_body(), r402_core::limits::MAX_JSON_BYTES).await;
    let body = bytes
        .as_ref()
        .map(AsRef::as_ref)
        .map_err(|_| r402_facilitator::TooLarge);
    let key_refs: Vec<&[u8]> = idempotency_keys.iter().map(Vec::as_slice).collect();
    let engine = current.lock().unwrap().clone();
    {
        let reply = engine.handle_settle(body, &key_refs, |_, _| Ok(())).await;
        restart_reply(reply.status, serde_json::to_vec(&reply.body).unwrap())
    }
}

async fn restart_supported(
    axum::extract::State(current): axum::extract::State<CurrentEngine>,
) -> axum::response::Response {
    let engine = current.lock().unwrap().clone();
    {
        let reply = engine.handle_supported();
        restart_reply(reply.status, serde_json::to_vec(&reply.body).unwrap())
    }
}

enum RestartControl {
    InProcess(Arc<SwapPort>),
    Remote(CurrentEngine),
}

async fn restart_harness(
    variant: Variant,
    upfront: bool,
) -> (Harness, RestartControl, tokio::runtime::Runtime) {
    let mut scripts = BTreeMap::new();
    scripts.insert(
        "raw-0".to_owned(),
        r402_testkit::fake::ChainScript::send(&[
            r402_testkit::fake::ObserveStep::NotYet,
            r402_testkit::fake::ObserveStep::NotYet,
            r402_testkit::fake::ObserveStep::Confirmed,
        ]),
    );
    let mechanism = Arc::new(FakeMechanism::new(scripts).unwrap());
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let ledger = Arc::new(MemoryLedger::new(1024, Arc::clone(&clock)));
    let runtime1 = tokio::runtime::Runtime::new().unwrap();
    let engine1 = engine_on_runtime(
        Arc::clone(&mechanism),
        Arc::clone(&ledger),
        runtime1.handle().clone(),
        r402_facilitator::Config::default(),
    );
    let mut facilitator_url = None;
    let (port, control, facilitator_task) = match variant {
        Variant::InProcess => {
            let swap = Arc::new(SwapPort::new(arc_port(InProcess(engine1.clone()))));
            (
                {
                    let port: Arc<dyn FacilitatorPort> = swap.clone();
                    port
                },
                RestartControl::InProcess(swap),
                None,
            )
        }
        Variant::Remote => {
            let current: CurrentEngine = Arc::new(std::sync::Mutex::new(engine1.clone()));
            let router = Router::new()
                .route("/verify", axum::routing::post(restart_verify))
                .route("/settle", axum::routing::post(restart_settle))
                .route("/supported", get(restart_supported))
                .with_state(Arc::clone(&current));
            let (task, facilitator_port) = serve(router).await;
            let base = format!("http://127.0.0.1:{facilitator_port}/");
            facilitator_url = Some(base.clone());
            let remote = remote(
                base.parse().unwrap(),
                RemoteConfig {
                    verify_timeout: Duration::from_millis(300),
                    settle_timeout: Duration::from_millis(900),
                    supported_timeout: Duration::from_millis(300),
                    retries: 0,
                    retry_delay: Duration::from_millis(10),
                },
            );
            (
                arc_port(remote),
                RestartControl::Remote(current),
                Some(task),
            )
        }
    };
    let (server, seller, seller_port, handler_calls) =
        seller_with_port(port, upfront, false, LayerConfig::default(), false).await;
    let harness = Harness {
        url: format!("http://127.0.0.1:{seller_port}"),
        service: PayLayer::new(buyer()).layer(http()),
        mechanism,
        ledger,
        handler_calls,
        server,
        facilitator_url,
        _seller: seller,
        _facilitator: facilitator_task,
    };
    (harness, control, runtime1)
}

/// req: SCHEME-EXACT-025
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn facilitator_restart_between_record_and_confirmation_delivers_exactly_once() {
    for upfront in [false, true] {
        for variant in [Variant::InProcess, Variant::Remote] {
            let (harness, control, runtime1) = restart_harness(variant, upfront).await;
            let client = http();
            let required = first_required(&client, &harness.url).await;
            let signed = signed_header(&required, |_| {});
            let first_client = client.clone();
            let first_url = harness.url.clone();
            let first_signed = signed.clone();
            let first = tokio::spawn(async move {
                first_client
                    .get(format!("{first_url}/paid"))
                    .header("payment-signature", first_signed)
                    .send()
                    .await
                    .unwrap()
            });
            for _ in 0..500 {
                if harness.mechanism.landed("raw-0") == 1 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            assert_eq!(harness.mechanism.landed("raw-0"), 1);
            runtime1.shutdown_background();

            let engine2 = facilitator(
                Arc::clone(&harness.mechanism),
                Arc::clone(&harness.ledger),
                r402_facilitator::Config {
                    backoff: r402_core::settle::Backoff {
                        initial: Duration::from_millis(5),
                        max: Duration::from_millis(5),
                    },
                    ..r402_facilitator::Config::default()
                },
            );
            match control {
                RestartControl::InProcess(swap) => {
                    swap.swap(arc_port(InProcess(engine2)));
                }
                RestartControl::Remote(current) => {
                    *current.lock().unwrap() = engine2;
                }
            }

            let mut first = first.await.unwrap();
            assert_eq!(first.status(), reqwest::StatusCode::OK);
            assert_eq!(first.text().await.unwrap(), BODY);
            assert_eq!(harness.mechanism.prepared("raw-0"), 1);
            assert_eq!(harness.mechanism.landed("raw-0"), 1);
            assert_duplicate_replay(&harness, signed, &required, upfront).await;
            assert_eq!(harness.mechanism.prepared("raw-0"), 1);
            assert_eq!(harness.mechanism.landed("raw-0"), 1);
        }
    }
}

/// req: SCHEME-EXACT-023
/// req: SCHEME-EXACT-024
/// req: SCHEME-EXACT-025
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replayed_payment_signature_gets_no_second_delivery() {
    for upfront in [false, true] {
        for variant in [Variant::InProcess, Variant::Remote] {
            let harness = harness_mode(
                variant,
                upfront,
                false,
                BTreeMap::new(),
                r402_facilitator::Config::default(),
            )
            .await;
            let client = http();
            let required = first_required(&client, &harness.url).await;
            let signed = signed_header(&required, |_| {});

            let mut first = client
                .get(format!("{}/paid", harness.url))
                .header("payment-signature", signed.clone())
                .send()
                .await
                .unwrap();
            assert_eq!(first.status(), reqwest::StatusCode::OK);
            assert_eq!(first.text().await.unwrap(), BODY);
            assert_eq!(
                harness
                    .handler_calls
                    .load(std::sync::atomic::Ordering::SeqCst),
                1
            );

            let mut replay = client
                .get(format!("{}/paid", harness.url))
                .header("payment-signature", signed)
                .send()
                .await
                .unwrap();
            assert_eq!(replay.status(), reqwest::StatusCode::PAYMENT_REQUIRED);
            if upfront {
                let repeated_required = decode_required(&replay);
                assert_eq!(
                    repeated_required.error.as_deref(),
                    Some("duplicate_settlement")
                );
                assert_eq!(
                    harness
                        .handler_calls
                        .load(std::sync::atomic::Ordering::SeqCst),
                    1
                );
            } else {
                assert!(!replay.headers().contains_key("payment-required"));
                assert_eq!(
                    harness
                        .handler_calls
                        .load(std::sync::atomic::Ordering::SeqCst),
                    2
                );
            }
            let receipt = decode_receipt(&replay);
            assert!(!receipt.success);
            assert_eq!(
                receipt.error_reason.as_deref(),
                Some("duplicate_settlement")
            );
            assert_eq!(receipt.transaction, "tx-raw-0-1");
            assert_eq!(receipt.network, required.accepts[0].network);
            assert_eq!(receipt.payer.as_deref(), Some("payer"));
            assert_eq!(replay.text().await.unwrap(), "{}");
            assert_eq!(harness.mechanism.landed("raw-0"), 1);
        }
    }
}

/// req: HTTP-037
/// req: HTTP-040
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settlement_rejection_withholds_body_and_diagnostics() {
    let mut scripts = BTreeMap::new();
    scripts.insert(
        "client-0".to_owned(),
        r402_testkit::fake::ChainScript {
            prepare: r402_testkit::fake::PrepareStep::Sign,
            submit: vec![r402_testkit::fake::SubmitStep::Reject],
            observe: vec![],
        },
    );
    let mut harness = harness_with_scripts(
        Variant::InProcess,
        false,
        scripts,
        r402_facilitator::Config::default(),
    )
    .await;
    let mut response = get_paid(&mut harness.service, &harness.url).await;
    assert_eq!(response.status(), reqwest::StatusCode::PAYMENT_REQUIRED);
    let receipt = receipt(&response).unwrap();
    assert!(!receipt.success);
    assert!(receipt.error_message.is_none());
    assert_eq!(response.text().await.unwrap(), "{}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_is_reconciled_once_by_the_seller() {
    let mut scripts = BTreeMap::new();
    scripts.insert(
        "client-0".to_owned(),
        r402_testkit::fake::ChainScript::send(&[
            r402_testkit::fake::ObserveStep::NotYet,
            r402_testkit::fake::ObserveStep::Confirmed,
        ]),
    );
    let config = r402_facilitator::Config {
        settle_timeout: Duration::from_millis(5),
        backoff: r402_core::settle::Backoff {
            initial: Duration::from_millis(5),
            max: Duration::from_millis(5),
        },
        ..r402_facilitator::Config::default()
    };
    let mut harness = harness_with_scripts(Variant::InProcess, false, scripts, config).await;
    let mut response = get_paid(&mut harness.service, &harness.url).await;
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert!(receipt(&response).unwrap().success);
    assert_eq!(response.text().await.unwrap(), BODY);
    assert_eq!(harness.mechanism.prepared("client-0"), 1);
    assert_eq!(harness.mechanism.landed("client-0"), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn head_options_and_unpriced_routes_never_settle() {
    let harness = harness(Variant::InProcess, false).await;
    let client = http();

    let response = client
        .head(format!("{}/paid", harness.url))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::PAYMENT_REQUIRED);
    assert!(response.headers().contains_key("payment-required"));

    let response = client
        .request(reqwest::Method::OPTIONS, format!("{}/paid", harness.url))
        .send()
        .await
        .unwrap();
    assert_ne!(response.status(), reqwest::StatusCode::PAYMENT_REQUIRED);

    let mut response = client
        .get(format!("{}/free", harness.url))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert!(!response.headers().contains_key("payment-response"));
    assert_eq!(response.text().await.unwrap(), BODY);
    assert_eq!(harness.mechanism.prepared("client-0"), 0);
}

fn signed_header(
    required: &PaymentRequired,
    mutate: impl FnOnce(&mut r402_core::wire::PaymentRequirements),
) -> String {
    let mut accepted = required.accepts[0].clone();
    mutate(&mut accepted);
    let now = SystemClock.now().as_secs();
    let payload = r402_core::wire::PaymentPayload {
        x402_version: r402_core::version::X402Version,
        resource: Some(required.resource.clone()),
        accepted,
        payload: object(&[
            ("nonce", "raw-0"),
            (
                "validBefore",
                Box::leak((now + 60).to_string().into_boxed_str()),
            ),
        ]),
        extensions: None,
    };
    header::encode(&payload).unwrap()
}

async fn first_required(client: &reqwest::Client, url: &str) -> PaymentRequired {
    let response = client.get(format!("{url}/paid")).send().await.unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::PAYMENT_REQUIRED);
    decode_required(&response)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_scheme_and_wrong_network_are_402_mismatches() {
    let harness = harness(Variant::InProcess, false).await;
    let client = http();
    let required = first_required(&client, &harness.url).await;

    let bad_scheme = signed_header(&required, |accepted| {
        accepted.scheme = "other".parse().unwrap();
    });
    let response = client
        .get(format!("{}/paid", harness.url))
        .header("payment-signature", bad_scheme)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::PAYMENT_REQUIRED);
    assert_eq!(
        decode_required(&response).error.as_deref(),
        Some("unsupported_scheme")
    );

    let bad_network = signed_header(&required, |accepted| {
        accepted.network = "fake:2".parse().unwrap();
    });
    let response = client
        .get(format!("{}/paid", harness.url))
        .header("payment-signature", bad_network)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::PAYMENT_REQUIRED);
    assert_eq!(
        decode_required(&response).error.as_deref(),
        Some("invalid_payment_requirements")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn version_one_payment_signature_is_400_invalid_x402_version() {
    use base64::Engine as _;

    let harness = harness(Variant::InProcess, false).await;
    let client = http();
    let required = first_required(&client, &harness.url).await;
    let valid = signed_header(&required, |_| {});
    let engine = base64::engine::general_purpose::STANDARD;
    let mut json: Value = serde_json::from_slice(&engine.decode(valid).unwrap()).unwrap();
    json["x402Version"] = Value::from(1);
    let invalid = engine.encode(serde_json::to_vec(&json).unwrap());
    let response = client
        .get(format!("{}/paid", harness.url))
        .header("payment-signature", invalid)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    assert_eq!(
        decode_required(&response).error.as_deref(),
        Some("invalid_x402_version")
    );
}

fn error_text(error: &dyn std::error::Error) -> String {
    let mut text = format!("{error}\n{error:?}");
    let mut source = error.source();
    while let Some(error) = source {
        text.push_str(&format!("\n{error}\n{error:?}"));
        source = error.source();
    }
    text
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_err_1_remote_facilitator_errors_never_carry_the_url() {
    let mut closed = None;
    for candidate in 18550..=18599 {
        if let Ok(listener) = std::net::TcpListener::bind(("127.0.0.1", candidate)) {
            closed = Some(candidate);
            drop(listener);
            break;
        }
    }
    let closed = closed.unwrap();
    let url: reqwest::Url = format!("http://127.0.0.1:{closed}/SECRET/?key=SECRET")
        .parse()
        .unwrap();
    let remote = remote(
        url,
        RemoteConfig {
            verify_timeout: Duration::from_millis(50),
            settle_timeout: Duration::from_millis(50),
            supported_timeout: Duration::from_millis(50),
            retries: 0,
            retry_delay: Duration::ZERO,
        },
    );
    assert!(!format!("{remote:?}").contains("SECRET"));
    let error = remote.supported().await.unwrap_err();
    let text = error_text(&error);
    assert!(!text.contains("SECRET"), "{text}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_arch_8_remote_settle_timeout_exceeds_the_facilitator_deadline() {
    assert!(
        RemoteConfig::default().settle_timeout > r402_facilitator::Config::default().settle_timeout
    );
    assert!(RemoteConfig::default().settle_timeout > RouterConfig::default().request_timeout);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_arch_13_observer_and_debug_never_see_payloads() {
    let harness = harness(Variant::InProcess, false).await;
    let client = http();
    let required = first_required(&client, &harness.url).await;
    let buyer = buyer();
    let payment = buyer.pay("example.test", &required).await.unwrap();
    let nonce = payment.payload.payload["nonce"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(!format!("{payment:?}").contains(&nonce));

    let payload_header = header::encode(&payment.payload).unwrap();
    let response = client
        .get(format!("{}/paid", harness.url))
        .header("payment-signature", payload_header)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let receipt = decode_receipt(&response);
    let receipt_debug = format!("{receipt:?}");
    assert!(!receipt_debug.contains("validBefore"));
    assert!(!receipt_debug.contains("payload"));

    let url: reqwest::Url = "http://SECRET.invalid/".parse().unwrap();
    let remote = remote(url, RemoteConfig::default());
    assert!(!format!("{remote:?}").contains("SECRET"));
}

struct RecordingPort {
    inner: InProcess,
    settle_requests: std::sync::Mutex<Vec<PaymentRequest>>,
}

impl std::fmt::Debug for RecordingPort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecordingPort").finish_non_exhaustive()
    }
}

impl FacilitatorPort for RecordingPort {
    fn verify<'a>(
        &'a self,
        request: &'a PaymentRequest,
    ) -> BoxFuture<'a, Result<VerifyResponse, Fault>> {
        self.inner.verify(request)
    }

    fn settle<'a>(
        &'a self,
        request: &'a PaymentRequest,
        claimant: &'a ClaimantKey,
    ) -> BoxFuture<'a, Result<SettleResponse, Fault>> {
        self.settle_requests.lock().unwrap().push(request.clone());
        self.inner.settle(request, claimant)
    }

    fn supported(&self) -> BoxFuture<'_, Result<SupportedResponse, Fault>> {
        self.inner.supported()
    }
}

async fn recording_port() -> Arc<RecordingPort> {
    let (inner, _) = inprocess_port().await;
    Arc::new(RecordingPort {
        inner,
        settle_requests: std::sync::Mutex::new(Vec::new()),
    })
}

fn server_with_mechanism(
    port: Arc<dyn FacilitatorPort>,
    mechanism: Arc<dyn ServerMechanism>,
    upfront: bool,
) -> Arc<ResourceServer> {
    let flow = upfront.then_some("upfront");
    Arc::new(
        ResourceServer::builder(
            port,
            Arc::new(SystemClock),
            Arc::new(TokioRuntime),
            Arc::new(OsEntropy),
        )
        .mechanism(mechanism)
        .route(
            "paid",
            route(flow, false, "http://example.test/paid".to_owned()),
        )
        .build()
        .unwrap(),
    )
}

fn amount_response(amount: u64) -> axum::http::Response<Full<Bytes>> {
    let mut response = axum::http::Response::new(Full::new(Bytes::from_static(BODY.as_bytes())));
    response
        .extensions_mut()
        .insert(SettleAmount(Amount::from(amount)));
    response
}

fn layer_request(payment: Option<&str>) -> axum::http::Request<Full<Bytes>> {
    let mut builder = axum::http::Request::builder()
        .method(axum::http::Method::GET)
        .uri("/paid");
    if let Some(payment) = payment {
        builder = builder.header("payment-signature", payment);
    }
    builder.body(Full::new(Bytes::new())).unwrap()
}

fn decode_layer_required(
    response: &axum::http::Response<r402_http::ResponseBody>,
) -> PaymentRequired {
    let value = response.headers().get("payment-required").unwrap();
    header::decode(value.to_str().unwrap()).unwrap()
}

async fn body_bytes(response: axum::http::Response<r402_http::ResponseBody>) -> Bytes {
    response.into_body().collect().await.unwrap().to_bytes()
}

fn layer_service(
    server: Arc<ResourceServer>,
    amount: u64,
) -> impl tower::Service<
    axum::http::Request<Full<Bytes>>,
    Response = axum::http::Response<r402_http::ResponseBody>,
    Error = std::convert::Infallible,
> {
    let layer = PaymentLayer::new(
        server,
        Routes::new().route(axum::http::Method::GET, "/paid", "paid"),
        LayerConfig::default(),
    );
    layer.layer(tower::service_fn(move |_| async move {
        Ok::<_, std::convert::Infallible>(amount_response(amount))
    }))
}

async fn paid_layer_response<S>(service: &mut S) -> axum::http::Response<r402_http::ResponseBody>
where
    S: tower::Service<
            axum::http::Request<Full<Bytes>>,
            Response = axum::http::Response<r402_http::ResponseBody>,
            Error = std::convert::Infallible,
        >,
{
    let first = service
        .ready()
        .await
        .unwrap()
        .call(layer_request(None))
        .await
        .unwrap();
    assert_eq!(first.status(), axum::http::StatusCode::PAYMENT_REQUIRED);
    let required = decode_layer_required(&first);
    let signed = signed_header(&required, |_| {});
    service
        .ready()
        .await
        .unwrap()
        .call(layer_request(Some(&signed)))
        .await
        .unwrap()
}

/// req: SCHEME-UPTO-016, SCHEME-UPTO-019, SCHEME-UPTO-EVM-091, SCHEME-UPTO-EVM-106, SCHEME-UPTO-EVM-115
#[tokio::test]
async fn settle_amount_reaches_settlement_and_never_reaches_the_buyer() {
    let port = recording_port().await;
    let port_dyn: Arc<dyn FacilitatorPort> = port.clone();
    let server = server_with_mechanism(
        port_dyn,
        arc_server_mechanism(FakeServer::upto().unwrap()),
        false,
    );
    let mut service = layer_service(server, 250);
    let response = paid_layer_response(&mut service).await;
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    assert!(response.headers().contains_key("payment-response"));
    assert!(
        response.extensions().get::<SettleAmount>().is_none(),
        "the layer removed the handler extension"
    );
    assert_eq!(body_bytes(response).await.as_ref(), BODY.as_bytes());
    let requests = port.settle_requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].payment_requirements.amount.as_str(), "250");
    assert_eq!(requests[0].payment_payload.accepted.amount.as_str(), "1000");
}

#[tokio::test]
async fn invalid_settle_amount_is_500_empty_without_receipt_or_facilitator_call() {
    let port = recording_port().await;
    let port_dyn: Arc<dyn FacilitatorPort> = port.clone();
    let server = server_with_mechanism(
        port_dyn,
        arc_server_mechanism(FakeServer::new().unwrap()),
        false,
    );
    let mut service = layer_service(server, 250);
    let response = paid_layer_response(&mut service).await;
    assert_eq!(
        response.status(),
        axum::http::StatusCode::INTERNAL_SERVER_ERROR
    );
    assert!(!response.headers().contains_key("payment-response"));
    assert!(response.extensions().get::<SettleAmount>().is_none());
    assert_eq!(body_bytes(response).await.len(), 0);
    assert!(
        port.settle_requests.lock().unwrap().is_empty(),
        "the amount error happened before the facilitator settle call"
    );
}

#[tokio::test]
async fn upfront_ignores_and_removes_settle_amount() {
    let port = recording_port().await;
    let port_dyn: Arc<dyn FacilitatorPort> = port.clone();
    let server = server_with_mechanism(
        port_dyn,
        arc_server_mechanism(FakeServer::new().unwrap()),
        true,
    );
    let mut service = layer_service(server, 250);
    let response = paid_layer_response(&mut service).await;
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    assert!(response.headers().contains_key("payment-response"));
    assert!(response.extensions().get::<SettleAmount>().is_none());
    assert_eq!(body_bytes(response).await.as_ref(), BODY.as_bytes());
    let requests = port.settle_requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].payment_requirements.amount.as_str(), "1000");
}

struct PermitsOrBlocks {
    inner: InProcess,
    permit2: bool,
    gate: Option<Arc<tokio::sync::Notify>>,
}

impl std::fmt::Debug for PermitsOrBlocks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PermitsOrBlocks").finish_non_exhaustive()
    }
}

impl FacilitatorPort for PermitsOrBlocks {
    fn verify<'a>(
        &'a self,
        request: &'a r402_core::wire::PaymentRequest,
    ) -> r402_core::BoxFuture<'a, Result<r402_core::wire::VerifyResponse, r402_core::error::Fault>>
    {
        self.inner.verify(request)
    }

    fn settle<'a>(
        &'a self,
        request: &'a r402_core::wire::PaymentRequest,
        claimant: &'a r402_core::settlement::ClaimantKey,
    ) -> r402_core::BoxFuture<'a, Result<SettleResponse, r402_core::error::Fault>> {
        Box::pin(async move {
            if let Some(gate) = &self.gate {
                gate.notified().await;
            }
            if self.permit2 {
                let rejection = r402_core::error::Rejection::new(
                    &r402_core::error::ErrorCode::Permit2AllowanceRequired,
                );
                return Ok(SettleResponse::failure(
                    request.payment_requirements.network.clone(),
                    &rejection,
                    None,
                ));
            }
            self.inner.settle(request, claimant).await
        })
    }

    fn supported(
        &self,
    ) -> r402_core::BoxFuture<'_, Result<r402_core::wire::SupportedResponse, r402_core::error::Fault>>
    {
        self.inner.supported()
    }
}

async fn scripted_seller(
    port: Arc<dyn FacilitatorPort>,
    upfront: bool,
    streaming: bool,
    layer_config: LayerConfig,
    cors: bool,
) -> (String, Arc<ResourceServer>, JoinHandle<()>) {
    let (server, task, seller_port, _) =
        seller_with_port(port, upfront, streaming, layer_config, cors).await;
    (format!("http://127.0.0.1:{seller_port}"), server, task)
}

async fn inprocess_port() -> (InProcess, Arc<FakeMechanism>) {
    let mechanism = Arc::new(FakeMechanism::new(BTreeMap::new()).unwrap());
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let ledger = Arc::new(MemoryLedger::new(1024, clock));
    let engine = facilitator(
        Arc::clone(&mechanism),
        ledger,
        r402_facilitator::Config::default(),
    );
    (InProcess(engine), mechanism)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn streaming_upfront_route_returns_receipt_and_body() {
    let mut harness = harness(Variant::InProcess, true).await;
    let mut response = get_paid(&mut harness.service, &harness.url).await;
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert!(receipt(&response).unwrap().success);
    assert_eq!(response.text().await.unwrap(), BODY);
}

/// req: HTTP-037
/// req: HTTP-041
/// req: CORE-013
/// req: SCHEME-UPTO-EVM-079, SCHEME-UPTO-EVM-080
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn permit2_allowance_required_maps_to_412() {
    let (inner, _) = inprocess_port().await;
    let port = Arc::new(PermitsOrBlocks {
        inner,
        permit2: true,
        gate: None,
    });
    let (url, _, _task) = scripted_seller(port, true, false, LayerConfig::default(), false).await;
    let client = http();
    let required = first_required(&client, &url).await;
    let signed = signed_header(&required, |_| {});
    let response = client
        .get(format!("{url}/paid"))
        .header("payment-signature", signed)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::PRECONDITION_FAILED);
    assert!(response.headers().contains_key("payment-required"));
    assert!(response.headers().contains_key("payment-response"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn body_over_max_buffered_body_is_500_and_never_settles() {
    let (inner, mechanism) = inprocess_port().await;
    let port = Arc::new(PermitsOrBlocks {
        inner,
        permit2: false,
        gate: None,
    });
    let config = LayerConfig {
        max_buffered_body: 1,
    };
    let (url, _, _task) = scripted_seller(port, false, false, config, false).await;
    let client = http();
    let required = first_required(&client, &url).await;
    let signed = signed_header(&required, |_| {});
    let response = client
        .get(format!("{url}/paid"))
        .header("payment-signature", signed)
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        reqwest::StatusCode::INTERNAL_SERVER_ERROR
    );
    assert_eq!(mechanism.prepared("raw-0"), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_background_mode_body_is_never_released_before_settlement() {
    let (inner, _) = inprocess_port().await;
    let gate = Arc::new(tokio::sync::Notify::new());
    let port = Arc::new(PermitsOrBlocks {
        inner,
        permit2: false,
        gate: Some(Arc::clone(&gate)),
    });
    let (url, _, _task) = scripted_seller(port, false, false, LayerConfig::default(), false).await;
    let client = http();
    let required = first_required(&client, &url).await;
    let signed = signed_header(&required, |_| {});
    let request = client
        .get(format!("{url}/paid"))
        .header("payment-signature", signed)
        .send();
    let task = tokio::spawn(request);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!task.is_finished());
    gate.notify_one();
    let mut response = task.await.unwrap().unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert_eq!(response.text().await.unwrap(), BODY);
}

/// req: HTTP-011
/// req: HTTP-012
/// req: HTTP-013
/// req: HTTP-014
/// req: HTTP-015
/// req: HTTP-016
/// req: HTTP-017
/// req: HTTP-018
/// req: HTTP-019
/// req: HTTP-020
/// req: HTTP-023
/// req: HTTP-024
/// req: HTTP-025
/// req: HTTP-026
/// req: HTTP-027
/// req: HTTP-035
/// req: HTTP-036
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cors_preflight_and_402_carry_explicit_cors_headers() {
    let (inner, _) = inprocess_port().await;
    let port = Arc::new(PermitsOrBlocks {
        inner,
        permit2: false,
        gate: None,
    });
    let (url, _, _task) = scripted_seller(port, false, false, LayerConfig::default(), true).await;
    let client = http();
    let response = client
        .get(format!("{url}/paid"))
        .header("origin", "https://buyer.example")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::PAYMENT_REQUIRED);
    assert_eq!(
        response.headers()["access-control-allow-origin"],
        "https://buyer.example"
    );
    assert_eq!(response.headers()["cache-control"], "no-store");
    let vary = response.headers()["vary"].to_str().unwrap().to_owned();
    assert!(
        vary.split(',')
            .any(|item| item.trim().eq_ignore_ascii_case("origin")),
        "{vary}"
    );
    let expose = response.headers()["access-control-expose-headers"]
        .to_str()
        .unwrap()
        .to_owned();
    assert!(expose.contains("payment-required"), "{expose}");
    assert!(expose.contains("payment-response"), "{expose}");
    assert!(expose.contains("x-app"), "{expose}");
    assert_ne!(expose.trim(), "*");
    assert_eq!(response.text().await.unwrap(), "{}");

    let response = client
        .request(reqwest::Method::OPTIONS, format!("{url}/paid"))
        .header("origin", "https://buyer.example")
        .header("access-control-request-method", "POST")
        .header(
            "access-control-request-headers",
            "content-type, payment-signature",
        )
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());
    assert!(response.headers().contains_key("access-control-max-age"));
    let allowed = response.headers()["access-control-allow-headers"]
        .to_str()
        .unwrap()
        .to_owned();
    assert!(allowed.contains("content-type"), "{allowed}");
    assert!(allowed.contains("payment-signature"), "{allowed}");
    assert_ne!(allowed.trim(), "*");
}

async fn tiny_402_server(
    payment_required: String,
) -> (String, Arc<std::sync::atomic::AtomicUsize>, JoinHandle<()>) {
    use axum::extract::State;
    use axum::response::IntoResponse;

    #[derive(Clone)]
    struct State42 {
        required: String,
        count: Arc<std::sync::atomic::AtomicUsize>,
    }

    async fn always(State(state): State<State42>) -> axum::response::Response {
        state
            .count
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        (
            axum::http::StatusCode::PAYMENT_REQUIRED,
            [("payment-required", state.required)],
            "{}",
        )
            .into_response()
    }

    let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let app = Router::new()
        .route("/paid", get(always).post(always))
        .with_state(State42 {
            required: payment_required,
            count: Arc::clone(&count),
        });
    let (task, port) = serve(app).await;
    (format!("http://127.0.0.1:{port}"), count, task)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn buyer_retries_an_always_402_exactly_once() {
    let harness = harness(Variant::InProcess, false).await;
    let raw = http();
    let first = raw
        .get(format!("{}/paid", harness.url))
        .send()
        .await
        .unwrap();
    let required_header = first.headers()["payment-required"]
        .to_str()
        .unwrap()
        .to_owned();
    drop(harness);
    let (url, count, _task) = tiny_402_server(required_header).await;
    let mut service = PayLayer::new(buyer()).layer(http());
    let request = http().get(format!("{url}/paid")).build().unwrap();
    let response = service.ready().await.unwrap().call(request).await.unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::PAYMENT_REQUIRED);
    assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 2);
}

async fn tiny_402_failure_server(
    payment_required: String,
    receipt: String,
) -> (String, Arc<std::sync::atomic::AtomicUsize>, JoinHandle<()>) {
    use axum::extract::State;
    use axum::response::IntoResponse;

    #[derive(Clone)]
    struct State42 {
        required: String,
        receipt: String,
        count: Arc<std::sync::atomic::AtomicUsize>,
    }

    async fn always(
        State(state): State<State42>,
        headers: axum::http::HeaderMap,
    ) -> axum::response::Response {
        state
            .count
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let response = (
            axum::http::StatusCode::PAYMENT_REQUIRED,
            [("payment-required", state.required.clone())],
            "{}",
        )
            .into_response();
        if !headers.contains_key("payment-signature") {
            return response;
        }
        let mut response = response;
        response.headers_mut().insert(
            "payment-response",
            axum::http::HeaderValue::from_str(&state.receipt).unwrap(),
        );
        response
    }

    let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let app = Router::new()
        .route("/paid", get(always).post(always))
        .with_state(State42 {
            required: payment_required,
            receipt,
            count: Arc::clone(&count),
        });
    let (task, port) = serve(app).await;
    (format!("http://127.0.0.1:{port}"), count, task)
}

/// req: CORE-147
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn buyer_never_re_signs_when_the_facilitator_cannot_cover_gas() {
    let harness = harness(Variant::InProcess, false).await;
    let raw = http();
    let first = raw
        .get(format!("{}/paid", harness.url))
        .send()
        .await
        .unwrap();
    let required_header = first.headers()["payment-required"]
        .to_str()
        .unwrap()
        .to_owned();
    drop(harness);
    let rejection = Rejection::new(&ErrorCode::InvalidExactEvmFacilitatorInsufficientBalance);
    let failure = SettleResponse::failure(NETWORK.parse().unwrap(), &rejection, None);
    let receipt = header::encode(&failure).unwrap();
    let (url, count, _task) = tiny_402_failure_server(required_header, receipt).await;
    let mut service = PayLayer::new(buyer()).layer(http());
    let request = http().get(format!("{url}/paid")).build().unwrap();
    let response = service.ready().await.unwrap().call(request).await.unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::PAYMENT_REQUIRED);
    assert_eq!(
        count.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "one unsigned request and exactly one signed retry: the payment is never re-signed"
    );
    let receipt = decode_receipt(&response);
    assert!(!receipt.success);
    assert_eq!(
        receipt.error_reason.as_deref(),
        Some("invalid_exact_evm_facilitator_insufficient_balance")
    );
    assert!(
        receipt.transaction.is_empty(),
        "nothing was broadcast for a facilitator-side gas shortage"
    );

    let prepaid = http()
        .get(format!("{url}/paid"))
        .header("payment-signature", "already-paid")
        .build()
        .unwrap();
    let response = service.ready().await.unwrap().call(prepaid).await.unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::PAYMENT_REQUIRED);
    assert_eq!(
        count.load(std::sync::atomic::Ordering::SeqCst),
        3,
        "a request that already carried PAYMENT-SIGNATURE is returned unpaid"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn buyer_passes_402_without_payment_required_through() {
    async fn bare() -> axum::http::StatusCode {
        axum::http::StatusCode::PAYMENT_REQUIRED
    }
    let app = Router::new().route("/paid", get(bare));
    let (task, port) = serve(app).await;
    let mut service = PayLayer::new(buyer()).layer(http());
    let request = http()
        .get(format!("http://127.0.0.1:{port}/paid"))
        .build()
        .unwrap();
    let response = service.ready().await.unwrap().call(request).await.unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::PAYMENT_REQUIRED);
    assert!(!response.headers().contains_key("payment-required"));
    drop(task);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn non_replayable_body_is_never_resent() {
    let harness = harness(Variant::InProcess, false).await;
    let stream = futures_util::stream::once(async {
        Ok::<bytes::Bytes, std::io::Error>(bytes::Bytes::from_static(b"stream"))
    });
    let body = reqwest::Body::wrap_stream(stream);
    let request = http()
        .post(format!("{}/paid", harness.url))
        .body(body)
        .build()
        .unwrap();
    assert!(request.try_clone().is_none());
    let mut service = PayLayer::new(buyer()).layer(http());
    let error = service
        .ready()
        .await
        .unwrap()
        .call(request)
        .await
        .unwrap_err();
    assert!(matches!(error, r402_http::PayError::NotReplayable { .. }));
    assert_eq!(harness.mechanism.prepared("client-0"), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_duplicate_requests_settle_exactly_once() {
    let harness = harness(Variant::Remote, false).await;
    let client = http();
    let required = first_required(&client, &harness.url).await;
    let signed = signed_header(&required, |_| {});
    let mut tasks = Vec::new();
    for _ in 0..10 {
        let client = client.clone();
        let url = harness.url.clone();
        let signed = signed.clone();
        tasks.push(tokio::spawn(async move {
            client
                .get(format!("{url}/paid"))
                .header("payment-signature", signed)
                .send()
                .await
                .unwrap()
                .status()
        }));
    }
    let mut delivered = 0;
    for task in tasks {
        let status = task.await.unwrap();
        assert!(
            status == reqwest::StatusCode::OK || status == reqwest::StatusCode::PAYMENT_REQUIRED,
            "unexpected status {status}"
        );
        delivered += usize::from(status == reqwest::StatusCode::OK);
    }
    assert_eq!(
        delivered, 1,
        "exactly one request may receive the paid body"
    );
    assert_eq!(harness.mechanism.prepared("raw-0"), 1);
    assert_eq!(harness.mechanism.landed("raw-0"), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_arch_14_settle_concurrency_is_bounded() {
    let mut scripts = BTreeMap::new();
    scripts.insert(
        "client-0".to_owned(),
        r402_testkit::fake::ChainScript::send(&[r402_testkit::fake::ObserveStep::Hang]),
    );
    let config = r402_facilitator::Config {
        max_in_flight: 1,
        ..r402_facilitator::Config::default()
    };
    let harness = harness_with_scripts(Variant::Remote, false, scripts, config).await;
    let mut first_service = harness.service.clone();
    let first_url = harness.url.clone();
    let first = tokio::spawn(async move {
        let request = http().get(format!("{first_url}/paid")).build().unwrap();
        first_service.ready().await.unwrap().call(request).await
    });
    tokio::time::sleep(Duration::from_millis(80)).await;
    let mut second_service = harness.service.clone();
    let second_request = http().get(format!("{}/paid", harness.url)).build().unwrap();
    let second = second_service
        .ready()
        .await
        .unwrap()
        .call(second_request)
        .await
        .unwrap();
    assert_eq!(second.status(), reqwest::StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(harness.mechanism.prepared("client-1"), 0);
    first.abort();
}

fn payment_request(nonce: &str) -> r402_core::wire::PaymentRequest {
    let valid_until = SystemClock.now().saturating_add(Duration::from_secs(60));
    r402_testkit::fake::request(nonce, valid_until).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_fac_6_shutdown_reports_settlements_left_pending() {
    let mut scripts = BTreeMap::new();
    scripts.insert(
        "hanging".to_owned(),
        r402_testkit::fake::ChainScript::send(&[r402_testkit::fake::ObserveStep::Hang]),
    );
    let mechanism = Arc::new(FakeMechanism::new(scripts).unwrap());
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let ledger = Arc::new(MemoryLedger::new(16, clock));
    let engine = facilitator(mechanism, ledger, r402_facilitator::Config::default());
    let settle_engine = engine.clone();
    let settle =
        tokio::spawn(async move { settle_engine.settle(payment_request("hanging"), None).await });
    tokio::time::sleep(Duration::from_millis(30)).await;
    let report = engine.shutdown(Duration::from_millis(10)).await;
    assert_eq!(report.pending.len(), 1);
    assert!(!engine.is_accepting());
    settle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn graceful_shutdown_waits_and_health_turns_503() {
    let mechanism = Arc::new(FakeMechanism::new(BTreeMap::new()).unwrap());
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let ledger = Arc::new(MemoryLedger::new(16, clock));
    let config = r402_facilitator::Config {
        backoff: r402_core::settle::Backoff {
            initial: Duration::from_millis(5),
            max: Duration::from_millis(5),
        },
        ..r402_facilitator::Config::default()
    };
    let engine = facilitator(mechanism, ledger, config);
    let app = r402_facilitator::router(engine.clone(), RouterConfig::default());
    let (_task, port) = serve(app).await;
    let settle_engine = engine.clone();
    let settle = tokio::spawn(async move {
        settle_engine
            .settle(payment_request("graceful"), None)
            .await
    });
    tokio::time::sleep(Duration::from_millis(1)).await;
    let report = engine.shutdown(Duration::from_millis(300)).await;
    assert!(report.pending.is_empty());
    assert!(!engine.is_accepting());
    let _ = settle.await.unwrap();
    let health = http()
        .get(format!("http://127.0.0.1:{port}/health"))
        .send()
        .await
        .unwrap();
    assert_eq!(health.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
}

async fn timeout_seller(
    observe: Vec<r402_testkit::fake::ObserveStep>,
    router_timeout: Duration,
) -> (String, Arc<FakeMechanism>, JoinHandle<()>, JoinHandle<()>) {
    let mut scripts = BTreeMap::new();
    scripts.insert(
        "raw-0".to_owned(),
        r402_testkit::fake::ChainScript::send(&observe),
    );
    let mechanism = Arc::new(FakeMechanism::new(scripts).unwrap());
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let ledger = Arc::new(MemoryLedger::new(64, clock));
    let config = r402_facilitator::Config {
        backoff: r402_core::settle::Backoff {
            initial: Duration::from_millis(10),
            max: Duration::from_millis(10),
        },
        ..r402_facilitator::Config::default()
    };
    let engine = facilitator(Arc::clone(&mechanism), ledger, config);
    let router = r402_facilitator::router(
        engine,
        RouterConfig {
            request_timeout: router_timeout,
            authorize: None,
        },
    );
    let (facilitator_task, facilitator_port) = serve(router).await;
    let url = format!("http://127.0.0.1:{facilitator_port}/")
        .parse()
        .unwrap();
    let remote = remote(
        url,
        RemoteConfig {
            verify_timeout: Duration::from_millis(300),
            settle_timeout: Duration::from_millis(900),
            supported_timeout: Duration::from_millis(300),
            retries: 0,
            retry_delay: Duration::from_millis(10),
        },
    );
    let (server, seller_task, seller_port, _) = seller_with_port(
        arc_port(remote),
        false,
        false,
        LayerConfig::default(),
        false,
    )
    .await;
    drop(server);
    (
        format!("http://127.0.0.1:{seller_port}"),
        mechanism,
        seller_task,
        facilitator_task,
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_fac_1_http_timeout_never_cancels_a_settlement() {
    let (url, mechanism, _seller, _facilitator) = timeout_seller(
        vec![
            r402_testkit::fake::ObserveStep::NotYet,
            r402_testkit::fake::ObserveStep::NotYet,
            r402_testkit::fake::ObserveStep::NotYet,
            r402_testkit::fake::ObserveStep::Confirmed,
        ],
        Duration::from_millis(5),
    )
    .await;
    let client = http();
    let required = first_required(&client, &url).await;
    let signed = signed_header(&required, |_| {});
    let mut response = client
        .get(format!("{url}/paid"))
        .header("payment-signature", signed)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert_eq!(response.text().await.unwrap(), BODY);
    assert_eq!(mechanism.prepared("raw-0"), 1);
    assert_eq!(mechanism.landed("raw-0"), 1);
}

fn budgeted_buyer() -> Arc<Client> {
    let network: Network = NETWORK.parse().unwrap();
    let key = r402_client::AssetKey {
        network,
        asset: "FAKE".to_owned(),
    };
    let mut limits = BTreeMap::new();
    limits.insert(key, Amount::from(1000_u128));
    let policy = r402_client::Policy {
        budget: Some(r402_client::Budget {
            window: Duration::from_secs(60),
            limits,
            max_hosts: 8,
        }),
        ..r402_client::Policy::default()
    };
    Arc::new(
        Client::builder(Arc::new(SystemClock))
            .mechanism(arc_client_mechanism(FakeClient::new().unwrap()))
            .policy(policy)
            .build()
            .unwrap(),
    )
}

async fn budget_server(
    payment_required: String,
    succeed: bool,
) -> (String, Arc<std::sync::atomic::AtomicUsize>, JoinHandle<()>) {
    use axum::extract::State;
    use axum::response::IntoResponse;

    #[derive(Clone)]
    struct BudgetState {
        required: String,
        receipt: String,
        succeed: bool,
        count: Arc<std::sync::atomic::AtomicUsize>,
    }

    async fn answer(
        State(state): State<BudgetState>,
        headers: axum::http::HeaderMap,
    ) -> axum::response::Response {
        state
            .count
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let paid = headers.contains_key("payment-signature");
        let status = if paid && state.succeed {
            axum::http::StatusCode::OK
        } else {
            axum::http::StatusCode::PAYMENT_REQUIRED
        };
        let mut response = (status, "{}").into_response();
        if !paid {
            response
                .headers_mut()
                .insert("payment-required", state.required.parse().unwrap());
        }
        if paid && !state.receipt.is_empty() {
            response
                .headers_mut()
                .insert("payment-response", state.receipt.parse().unwrap());
        }
        response
    }

    let network: Network = NETWORK.parse().unwrap();
    let receipt = if succeed {
        SettleResponse {
            success: true,
            error_reason: None,
            error_message: None,
            payer: Some("payer".to_owned()),
            transaction: "tx-success".to_owned(),
            network,
            amount: None,
            extensions: None,
            extra: None,
        }
    } else {
        SettleResponse::failure(
            network,
            &r402_core::error::Rejection::new(&r402_core::error::ErrorCode::UnexpectedSettleError),
            None,
        )
    };
    let receipt = header::encode(&receipt).unwrap();
    let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let app = Router::new()
        .route("/paid", get(answer).post(answer))
        .with_state(BudgetState {
            required: payment_required,
            receipt,
            succeed,
            count: Arc::clone(&count),
        });
    let (task, port) = serve(app).await;
    (format!("http://127.0.0.1:{port}"), count, task)
}

async fn budget_request(
    service: &mut PayService<reqwest::Client>,
    url: &str,
) -> Result<reqwest::Response, r402_http::PayError> {
    let request = http().get(format!("{url}/paid")).build().unwrap();
    service.ready().await.unwrap().call(request).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn buyer_releases_budget_after_failed_settlement_and_keeps_success() {
    let harness = harness(Variant::InProcess, false).await;
    let raw = http();
    let first = raw
        .get(format!("{}/paid", harness.url))
        .send()
        .await
        .unwrap();
    let required_header = first.headers()["payment-required"]
        .to_str()
        .unwrap()
        .to_owned();
    drop(harness);

    let (url, count, _task) = budget_server(required_header.clone(), false).await;
    let client = budgeted_buyer();
    let mut service = PayLayer::new(client).layer(http());
    let first = budget_request(&mut service, &url).await.unwrap();
    assert_eq!(first.status(), reqwest::StatusCode::PAYMENT_REQUIRED);
    let second = budget_request(&mut service, &url).await.unwrap();
    assert_eq!(second.status(), reqwest::StatusCode::PAYMENT_REQUIRED);
    assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 4);

    let (url, count, _task) = budget_server(required_header, true).await;
    let client = budgeted_buyer();
    let mut service = PayLayer::new(client).layer(http());
    let first = budget_request(&mut service, &url).await.unwrap();
    assert_eq!(first.status(), reqwest::StatusCode::OK);
    let second = budget_request(&mut service, &url).await;
    assert!(matches!(second, Err(r402_http::PayError::Payment(_))));
    assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn client_disconnect_does_not_cancel_and_a_replay_gets_duplicate_with_the_transaction() {
    let (url, mechanism, _seller, _facilitator) = timeout_seller(
        vec![
            r402_testkit::fake::ObserveStep::NotYet,
            r402_testkit::fake::ObserveStep::NotYet,
            r402_testkit::fake::ObserveStep::NotYet,
            r402_testkit::fake::ObserveStep::Confirmed,
        ],
        Duration::from_millis(900),
    )
    .await;
    let client = http();
    let required = first_required(&client, &url).await;
    let signed = signed_header(&required, |_| {});
    let first_client = client.clone();
    let first_url = url.clone();
    let first_signed = signed.clone();
    let first = tokio::spawn(async move {
        first_client
            .get(format!("{first_url}/paid"))
            .header("payment-signature", first_signed)
            .send()
            .await
    });
    for _ in 0..40 {
        if mechanism.prepared("raw-0") == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    assert_eq!(mechanism.prepared("raw-0"), 1);
    first.abort();
    tokio::time::sleep(Duration::from_millis(150)).await;
    let mut replay = client
        .get(format!("{url}/paid"))
        .header("payment-signature", signed)
        .send()
        .await
        .unwrap();
    assert_eq!(replay.status(), reqwest::StatusCode::PAYMENT_REQUIRED);
    assert!(!replay.headers().contains_key("payment-required"));
    let receipt = decode_receipt(&replay);
    assert!(!receipt.success);
    assert_eq!(
        receipt.error_reason.as_deref(),
        Some("duplicate_settlement")
    );
    assert_eq!(receipt.transaction, "tx-raw-0-1");
    assert_eq!(replay.text().await.unwrap(), "{}");
    assert_eq!(mechanism.prepared("raw-0"), 1);
    assert_eq!(mechanism.landed("raw-0"), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn facilitator_restart_reconciles_the_recorded_broadcast_once() {
    let nonce = "restart";
    let mut scripts = BTreeMap::new();
    scripts.insert(
        nonce.to_owned(),
        r402_testkit::fake::ChainScript::send(&[
            r402_testkit::fake::ObserveStep::NotYet,
            r402_testkit::fake::ObserveStep::Confirmed,
        ]),
    );
    let mechanism = Arc::new(FakeMechanism::new(scripts).unwrap());
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let ledger = Arc::new(MemoryLedger::new(16, Arc::clone(&clock)));
    let request = payment_request(nonce);

    let thread_mechanism = Arc::clone(&mechanism);
    let thread_ledger = Arc::clone(&ledger);
    let thread_request = request.clone();
    let thread = std::thread::spawn(move || {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async move {
            let config = r402_facilitator::Config {
                backoff: r402_core::settle::Backoff {
                    initial: Duration::from_millis(100),
                    max: Duration::from_millis(100),
                },
                ..r402_facilitator::Config::default()
            };
            let engine = facilitator(thread_mechanism.clone(), thread_ledger, config);
            let settle_engine = engine.clone();
            tokio::spawn(async move {
                let _ = settle_engine.settle(thread_request, None).await;
            });
            for _ in 0..100 {
                if thread_mechanism.landed(nonce) == 1 {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        });
    });
    thread.join().unwrap();
    assert_eq!(mechanism.landed(nonce), 1);

    let engine = facilitator(
        Arc::clone(&mechanism),
        ledger,
        r402_facilitator::Config {
            backoff: r402_core::settle::Backoff {
                initial: Duration::from_millis(5),
                max: Duration::from_millis(5),
            },
            ..r402_facilitator::Config::default()
        },
    );
    let router = r402_facilitator::router(engine, RouterConfig::default());
    let (facilitator_task, facilitator_port) = serve(router).await;
    let remote = remote(
        format!("http://127.0.0.1:{facilitator_port}/")
            .parse()
            .unwrap(),
        RemoteConfig {
            verify_timeout: Duration::from_millis(300),
            settle_timeout: Duration::from_millis(900),
            supported_timeout: Duration::from_millis(300),
            retries: 0,
            retry_delay: Duration::from_millis(10),
        },
    );
    let (server, seller_task, seller_port, _) = seller_with_port(
        arc_port(remote),
        false,
        false,
        LayerConfig::default(),
        false,
    )
    .await;
    drop(server);
    let signed = header::encode(&request.payment_payload).unwrap();
    let mut response = http()
        .get(format!("http://127.0.0.1:{seller_port}/paid"))
        .header("payment-signature", signed)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert_eq!(response.text().await.unwrap(), BODY);
    assert_eq!(mechanism.prepared(nonce), 1);
    assert_eq!(mechanism.landed(nonce), 1);
    drop(seller_task);
    drop(facilitator_task);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_facilitator_verify_reports_invalid_network_and_scheme() {
    let harness = harness(Variant::Remote, false).await;
    let base = harness.facilitator_url.clone().unwrap();
    let request = payment_request("direct");
    let mut json: Value = serde_json::from_slice(&serde_json::to_vec(&request).unwrap()).unwrap();
    json["paymentPayload"]["accepted"]["network"] = Value::from("fake:2");
    json["paymentRequirements"]["network"] = Value::from("fake:2");
    let response = http()
        .post(format!("{base}verify"))
        .json(&json)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["invalidReason"], Value::from("invalid_network"));

    let mut json: Value = serde_json::from_slice(&serde_json::to_vec(&request).unwrap()).unwrap();
    json["paymentPayload"]["accepted"]["scheme"] = Value::from("other");
    json["paymentRequirements"]["scheme"] = Value::from("other");
    let response = http()
        .post(format!("{base}verify"))
        .json(&json)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["invalidReason"], Value::from("unsupported_scheme"));
}

/// req: HTTP-029
/// req: HTTP-030
/// req: HTTP-031
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn buyer_paid_retry_adds_exactly_payment_signature() {
    use std::collections::BTreeSet;

    use axum::extract::State;

    type Records = Arc<std::sync::Mutex<Vec<BTreeSet<String>>>>;
    async fn record(
        State(records): State<Records>,
        request: axum::extract::Request,
        next: axum::middleware::Next,
    ) -> axum::response::Response {
        let names = request
            .headers()
            .keys()
            .map(|name| name.as_str().to_owned())
            .collect::<BTreeSet<_>>();
        records.lock().unwrap().push(names);
        next.run(request).await
    }

    let mechanism = Arc::new(FakeMechanism::new(BTreeMap::new()).unwrap());
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let ledger = Arc::new(MemoryLedger::new(16, Arc::clone(&clock)));
    let engine = facilitator(mechanism, ledger, r402_facilitator::Config::default());
    let server = ResourceServer::builder(
        arc_port(InProcess(engine)),
        Arc::new(SystemClock),
        Arc::new(TokioRuntime),
        Arc::new(OsEntropy),
    )
    .mechanism(arc_server_mechanism(
        r402_testkit::fake::FakeServer::new().unwrap(),
    ))
    .route(
        "paid",
        route(None, false, "http://example.test/paid".to_owned()),
    )
    .build()
    .unwrap();
    let records: Records = Arc::new(std::sync::Mutex::new(Vec::new()));
    let layer = PaymentLayer::new(
        Arc::new(server),
        Routes::new().route(axum::http::Method::GET, "/paid", "paid"),
        LayerConfig::default(),
    );
    let app = Router::new()
        .route("/paid", get(protected))
        .layer(layer)
        .layer(axum::middleware::from_fn_with_state(
            Arc::clone(&records),
            record,
        ))
        .layer(
            tower_http::cors::CorsLayer::new()
                .allow_origin(tower_http::cors::AllowOrigin::mirror_request())
                .allow_methods([axum::http::Method::GET, axum::http::Method::OPTIONS])
                .allow_headers(r402_http::ALLOW_HEADERS)
                .max_age(Duration::from_secs(600)),
        );
    let (task, port) = serve(app).await;
    drop(task);
    let url = format!("http://127.0.0.1:{port}");
    let mut service = PayLayer::new(buyer()).layer(http());
    let response = service
        .ready()
        .await
        .unwrap()
        .call(http().get(format!("{url}/paid")).build().unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let (count, first_signed, second_signed, added, removed) = {
        let records = records.lock().unwrap();
        (
            records.len(),
            records[0].contains("payment-signature"),
            records[1].contains("payment-signature"),
            records[1]
                .difference(&records[0])
                .cloned()
                .collect::<Vec<_>>(),
            records[0]
                .difference(&records[1])
                .cloned()
                .collect::<Vec<_>>(),
        )
    };
    assert_eq!(count, 2);
    assert!(!first_signed);
    assert!(second_signed);
    assert_eq!(added, vec!["payment-signature".to_owned()]);
    assert!(removed.is_empty(), "{removed:?}");
}

/// req: HTTP-043
/// req: HTTP-048
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn seller_402_filters_unsupported_offers_and_preserves_bazaar_within_budget() {
    let (port, _) = inprocess_port().await;
    let mut resource = route(None, false, "http://example.test/paid".to_owned());
    let mut extensions = Extensions::default();
    extensions.0.insert(
        "bazaar".to_owned(),
        serde_json::json!({
            "info": {
                "input": {"type": "http", "method": "GET"},
                "output": {"type": "text", "example": BODY}
            },
            "schema": {
                "$schema": "https://json-schema.org/draft/2020-12/schema",
                "type": "object",
                "required": ["input"],
                "properties": {
                    "input": {
                        "type": "object",
                        "required": ["type", "method"],
                        "properties": {
                            "type": {"const": "http"},
                            "method": {"enum": ["GET", "HEAD", "DELETE"]}
                        }
                    }
                }
            }
        }),
    );
    resource.extensions = Some(extensions.clone());
    let mut unsupported = offer(None);
    unsupported.network = "fake:2".parse().unwrap();
    resource.offers.push(unsupported);
    let server = ResourceServer::builder(
        arc_port(port),
        Arc::new(SystemClock),
        Arc::new(TokioRuntime),
        Arc::new(OsEntropy),
    )
    .mechanism(arc_server_mechanism(
        r402_testkit::fake::FakeServer::new().unwrap(),
    ))
    .route("paid", resource)
    .build()
    .unwrap();
    let layer = PaymentLayer::new(
        Arc::new(server),
        Routes::new().route(axum::http::Method::GET, "/paid", "paid"),
        LayerConfig::default(),
    );
    let app = Router::new().route("/paid", get(protected)).layer(layer);
    let (task, port) = serve(app).await;
    drop(task);
    let client = http();
    let response = client
        .get(format!("http://127.0.0.1:{port}/paid"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::PAYMENT_REQUIRED);
    let encoded_len = response.headers()["payment-required"].as_bytes().len();
    assert!(
        encoded_len <= 8_190,
        "PAYMENT-REQUIRED used {encoded_len} bytes"
    );
    let total: usize = response
        .headers()
        .iter()
        .map(|(name, value)| name.as_str().len() + value.as_bytes().len())
        .sum();
    assert!(total < 16_384, "response headers used {total} bytes");
    let mut required = decode_required(&response);
    assert_eq!(required.accepts.len(), 1);
    assert_eq!(required.accepts[0].network.as_str(), NETWORK);
    assert_eq!(required.extensions.take(), Some(extensions));
    assert!(header::encode(&required).unwrap().len() < encoded_len);
}

/// req: FAC-002
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn in_process_and_remote_variants_return_the_same_receipt() {
    async fn outcome(variant: Variant) -> (reqwest::StatusCode, SettleResponse) {
        let mut harness = harness(variant, false).await;
        let response = get_paid(&mut harness.service, &harness.url).await;
        (response.status(), receipt(&response).unwrap().clone())
    }

    let in_process = outcome(Variant::InProcess).await;
    let remote = outcome(Variant::Remote).await;
    assert_eq!(in_process, remote);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn upfront_oversized_buffered_body_is_500_with_payment_receipt() {
    let (inner, mechanism) = inprocess_port().await;
    let port = Arc::new(PermitsOrBlocks {
        inner,
        permit2: false,
        gate: None,
    });
    let config = LayerConfig {
        max_buffered_body: 1,
    };
    let (url, _, _task) = scripted_seller(port, true, false, config, false).await;
    let client = http();
    let required = first_required(&client, &url).await;
    let signed = signed_header(&required, |_| {});
    let response = client
        .get(format!("{url}/paid"))
        .header("payment-signature", signed)
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        reqwest::StatusCode::INTERNAL_SERVER_ERROR
    );
    let receipt = decode_receipt(&response);
    assert!(receipt.success);
    assert_eq!(mechanism.prepared("raw-0"), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn buyer_polls_inner_service_ready_before_the_paid_retry() {
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Poll};

    #[derive(Clone)]
    struct MockInner {
        ready_calls: Arc<AtomicUsize>,
        calls: Arc<AtomicUsize>,
        responses: Arc<std::sync::Mutex<VecDeque<reqwest::Response>>>,
    }

    impl Service<reqwest::Request> for MockInner {
        type Response = reqwest::Response;
        type Error = reqwest::Error;
        type Future = std::future::Ready<Result<Self::Response, Self::Error>>;

        fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            self.ready_calls.fetch_add(1, Ordering::SeqCst);
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, _request: reqwest::Request) -> Self::Future {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let response = self.responses.lock().unwrap().pop_front().unwrap();
            std::future::ready(Ok(response))
        }
    }

    let harness = harness(Variant::InProcess, false).await;
    let raw = http();
    let first = raw
        .get(format!("{}/paid", harness.url))
        .send()
        .await
        .unwrap();
    let required = first.headers()["payment-required"]
        .to_str()
        .unwrap()
        .to_owned();
    drop(harness);

    let first = http::Response::builder()
        .status(402)
        .header("payment-required", required)
        .body(reqwest::Body::from("{}"))
        .unwrap();
    let second = http::Response::builder()
        .status(200)
        .body(reqwest::Body::from(BODY))
        .unwrap();
    let inner = MockInner {
        ready_calls: Arc::new(AtomicUsize::new(0)),
        calls: Arc::new(AtomicUsize::new(0)),
        responses: Arc::new(std::sync::Mutex::new(VecDeque::from([
            reqwest::Response::from(first),
            reqwest::Response::from(second),
        ]))),
    };
    let ready_calls = Arc::clone(&inner.ready_calls);
    let calls = Arc::clone(&inner.calls);
    let mut service = PayLayer::new(buyer()).layer(inner);
    let response = service
        .ready()
        .await
        .unwrap()
        .call(http().get("http://buyer.example/paid").build().unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(ready_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_facilitator_base_path_is_preserved_with_or_without_slash() {
    let mechanism = Arc::new(FakeMechanism::new(BTreeMap::new()).unwrap());
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let ledger = Arc::new(MemoryLedger::new(16, clock));
    let engine = facilitator(mechanism, ledger, r402_facilitator::Config::default());
    let router = r402_facilitator::router(engine, RouterConfig::default());
    let app = Router::new().nest("/facilitator", router);
    let (task, port) = serve(app).await;
    drop(task);

    for base in [
        format!("http://127.0.0.1:{port}/facilitator"),
        format!("http://127.0.0.1:{port}/facilitator/"),
    ] {
        let remote = remote(base.parse().unwrap(), RemoteConfig::default());
        let supported = remote.supported().await;
        assert!(supported.is_ok(), "{base}: {supported:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_facilitator_repeats_the_claimant_key_on_every_settle_attempt() {
    type Keys = Arc<std::sync::Mutex<Vec<Option<String>>>>;

    async fn record(
        axum::extract::State(keys): axum::extract::State<Keys>,
        request: axum::extract::Request,
        next: axum::middleware::Next,
    ) -> axum::response::Response {
        let key = request
            .headers()
            .get("idempotency-key")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        keys.lock().unwrap().push(key);
        next.run(request).await
    }

    async fn unavailable() -> axum::http::StatusCode {
        axum::http::StatusCode::SERVICE_UNAVAILABLE
    }

    let keys: Keys = Arc::new(std::sync::Mutex::new(Vec::new()));
    let app = Router::new()
        .route("/settle", axum::routing::post(unavailable))
        .layer(axum::middleware::from_fn_with_state(
            Arc::clone(&keys),
            record,
        ));
    let (task, port) = serve(app).await;
    drop(task);
    let remote = remote(
        format!("http://127.0.0.1:{port}/").parse().unwrap(),
        RemoteConfig {
            retries: 1,
            retry_delay: Duration::ZERO,
            ..RemoteConfig::default()
        },
    );
    let claimant = r402_core::settlement::ClaimantKey::new("claimant").unwrap();
    let result = remote
        .settle(&payment_request("keyed-remote"), &claimant)
        .await;
    assert!(result.is_err());
    assert_eq!(
        keys.lock().unwrap().as_slice(),
        &[Some("claimant".to_owned()), Some("claimant".to_owned())]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undecodable_facilitator_body_never_leaks_upstream_text() {
    use axum::response::IntoResponse;

    async fn invalid_verify() -> axum::response::Response {
        (
            axum::http::StatusCode::OK,
            [(axum::http::header::CONTENT_TYPE, "application/json")],
            r#"{"isValid":"SECRET-BODY"}"#,
        )
            .into_response()
    }

    let app = Router::new().route("/verify", axum::routing::post(invalid_verify));
    let (task, port) = serve(app).await;
    drop(task);
    let remote = remote(
        format!("http://127.0.0.1:{port}/").parse().unwrap(),
        RemoteConfig::default(),
    );
    let request = payment_request("decode-leak");
    let error = remote.verify(&request).await.unwrap_err();
    let text = format!("{error}\n{error:?}");
    assert!(!text.contains("SECRET-BODY"), "{text}");
    assert!(
        text.contains("facilitator response did not decode"),
        "{text}"
    );
}

struct CountingTransport {
    inner: ReqwestTransport,
    attempts: Arc<std::sync::atomic::AtomicUsize>,
}

impl r402_transport::HttpTransport for CountingTransport {
    fn send<'a>(
        &'a self,
        request: r402_transport::Request<'a>,
    ) -> BoxFuture<'a, Result<r402_transport::Response, r402_transport::TransportError>> {
        self.attempts
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.send(request)
    }
}

fn counted_remote(
    port: u16,
    retries: usize,
    timeout: Duration,
) -> (RemoteFacilitator, Arc<std::sync::atomic::AtomicUsize>) {
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let transport = CountingTransport {
        inner: ReqwestTransport::with_client(http()),
        attempts: Arc::clone(&attempts),
    };
    let remote = RemoteFacilitator::new(
        format!("http://127.0.0.1:{port}/").parse().unwrap(),
        Arc::new(transport),
        Arc::new(TokioRuntime),
        RemoteConfig {
            verify_timeout: timeout,
            settle_timeout: timeout,
            supported_timeout: timeout,
            retries,
            retry_delay: Duration::ZERO,
        },
    );
    (remote, attempts)
}

struct RawTcpServer {
    port: u16,
    attempts: Arc<std::sync::atomic::AtomicUsize>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for RawTcpServer {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            thread.join().unwrap();
        }
    }
}

fn raw_request_complete(request: &[u8]) -> bool {
    let Some(header_end) = request.windows(4).position(|window| window == b"\r\n\r\n") else {
        return false;
    };
    let headers = std::str::from_utf8(&request[..header_end]).unwrap_or("");
    let content_length = headers
        .lines()
        .skip(1)
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.trim().eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.trim().parse::<usize>().ok())
        .unwrap_or(0);
    request.len() >= header_end + 4 + content_length
}

fn read_raw_request(stream: &mut std::net::TcpStream) {
    use std::io::Read as _;

    let mut request = Vec::new();
    let mut buffer = [0; 16 * 1024];
    let deadline = std::time::Instant::now() + Duration::from_secs(1);
    loop {
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => {
                request.extend_from_slice(&buffer[..read]);
                if raw_request_complete(&request) {
                    break;
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) && std::time::Instant::now() < deadline => {}
            Err(_) => break,
        }
    }
}

fn raw_tcp_server(responses: Vec<String>) -> RawTcpServer {
    use std::io::Write as _;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let attempts = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let thread = {
        let attempts = Arc::clone(&attempts);
        let stop = Arc::clone(&stop);
        std::thread::spawn(move || {
            let mut served = 0;
            while served < responses.len() && !stop.load(Ordering::SeqCst) {
                let Ok((mut stream, _)) = listener.accept() else {
                    std::thread::yield_now();
                    continue;
                };
                attempts.fetch_add(1, Ordering::SeqCst);
                stream
                    .set_read_timeout(Some(Duration::from_millis(20)))
                    .unwrap();
                read_raw_request(&mut stream);
                stream.write_all(responses[served].as_bytes()).unwrap();
                stream.flush().unwrap();
                served += 1;
            }
        })
    };
    RawTcpServer {
        port,
        attempts,
        stop,
        thread: Some(thread),
    }
}

fn raw_response(status: u16, body: &str) -> String {
    format!(
        "HTTP/1.1 {status} status\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn raw_truncated_response(status: u16, body: &str) -> String {
    format!(
        "HTTP/1.1 {status} status\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len() + 8
    )
}

fn raw_oversized_response(status: u16) -> String {
    format!(
        "HTTP/1.1 {status} status\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        r402_core::limits::MAX_JSON_BYTES + 1
    )
}

fn raw_remote(port: u16, retries: usize, timeout: Duration) -> RemoteFacilitator {
    remote(
        format!("http://127.0.0.1:{port}/").parse().unwrap(),
        RemoteConfig {
            verify_timeout: timeout,
            settle_timeout: timeout,
            supported_timeout: timeout,
            retries,
            retry_delay: Duration::ZERO,
        },
    )
}

fn raw_attempts(server: &RawTcpServer) -> usize {
    server.attempts.load(std::sync::atomic::Ordering::SeqCst)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_ok_status_retry_rules_match_the_endpoint_table() {
    let verify_server = raw_tcp_server(vec![raw_response(503, "{}"), raw_response(503, "{}")]);
    let verify = raw_remote(verify_server.port, 1, Duration::from_secs(1));
    let error = verify
        .verify(&payment_request("status-verify"))
        .await
        .unwrap_err();
    assert_eq!(error.kind(), FaultKind::Network);
    assert_eq!(raw_attempts(&verify_server), 2);

    let supported_server = raw_tcp_server(vec![raw_response(500, "{}"), raw_response(500, "{}")]);
    let supported = raw_remote(supported_server.port, 1, Duration::from_secs(1));
    let error = supported.supported().await.unwrap_err();
    assert_eq!(error.kind(), FaultKind::Network);
    assert_eq!(raw_attempts(&supported_server), 2);

    let settle_server = raw_tcp_server(vec![raw_response(503, "{}"), raw_response(503, "{}")]);
    let settle = raw_remote(settle_server.port, 1, Duration::from_secs(1));
    let claimant = ClaimantKey::new("status-settle").unwrap();
    let error = settle
        .settle(&payment_request("status-settle"), &claimant)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), FaultKind::Network);
    assert_eq!(raw_attempts(&settle_server), 2);

    let settle_500_server = raw_tcp_server(vec![raw_response(500, "{}")]);
    let settle_500 = raw_remote(settle_500_server.port, 1, Duration::from_secs(1));
    let claimant = ClaimantKey::new("status-settle-500").unwrap();
    let error = settle_500
        .settle(&payment_request("status-settle-500"), &claimant)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), FaultKind::Network);
    assert_eq!(raw_attempts(&settle_500_server), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_transport_error_status_rule_overrides_the_error_kind() {
    let server = raw_tcp_server(vec![
        raw_oversized_response(503),
        raw_oversized_response(503),
    ]);
    let remote = raw_remote(server.port, 1, Duration::from_secs(1));
    let error = remote
        .verify(&payment_request("large-status"))
        .await
        .unwrap_err();
    assert_eq!(error.kind(), FaultKind::Network);
    assert!(error_text(&error).contains("unexpected facilitator status"));
    assert_eq!(raw_attempts(&server), 2);

    let supported_server = raw_tcp_server(vec![
        raw_oversized_response(500),
        raw_oversized_response(500),
    ]);
    let supported = raw_remote(supported_server.port, 1, Duration::from_secs(1));
    let error = supported.supported().await.unwrap_err();
    assert_eq!(error.kind(), FaultKind::Network);
    assert!(error_text(&error).contains("unexpected facilitator status"));
    assert_eq!(raw_attempts(&supported_server), 2);

    let settle_server = raw_tcp_server(vec![
        raw_oversized_response(503),
        raw_oversized_response(503),
    ]);
    let settle = raw_remote(settle_server.port, 1, Duration::from_secs(1));
    let claimant = ClaimantKey::new("large-status-settle").unwrap();
    let error = settle
        .settle(&payment_request("large-status-settle"), &claimant)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), FaultKind::Network);
    assert!(error_text(&error).contains("unexpected facilitator status"));
    assert_eq!(raw_attempts(&settle_server), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_oversized_body_on_a_decodable_status_is_not_retried() {
    let server = raw_tcp_server(vec![raw_oversized_response(200)]);
    let remote = raw_remote(server.port, 2, Duration::from_secs(1));
    let error = remote
        .verify(&payment_request("large-body"))
        .await
        .unwrap_err();
    assert_eq!(error.kind(), FaultKind::Network);
    assert!(error_text(&error).contains("facilitator body too large"));
    assert_eq!(raw_attempts(&server), 1);

    let supported_server = raw_tcp_server(vec![raw_oversized_response(400)]);
    let supported = raw_remote(supported_server.port, 2, Duration::from_secs(1));
    let error = supported.supported().await.unwrap_err();
    assert_eq!(error.kind(), FaultKind::Network);
    assert!(error_text(&error).contains("facilitator body too large"));
    assert_eq!(raw_attempts(&supported_server), 1);

    let settle_server = raw_tcp_server(vec![raw_oversized_response(200)]);
    let settle = raw_remote(settle_server.port, 2, Duration::from_secs(1));
    let claimant = ClaimantKey::new("large-body-settle").unwrap();
    let error = settle
        .settle(&payment_request("large-body-settle"), &claimant)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), FaultKind::Network);
    assert!(error_text(&error).contains("facilitator body too large"));
    assert_eq!(raw_attempts(&settle_server), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_body_failure_on_a_decodable_status_is_not_retried() {
    let server = raw_tcp_server(vec![raw_truncated_response(200, "{\"isValid\":true")]);
    let remote = raw_remote(server.port, 2, Duration::from_secs(1));
    let error = remote
        .verify(&payment_request("broken-body"))
        .await
        .unwrap_err();
    assert_eq!(error.kind(), FaultKind::Network);
    assert!(!error_text(&error).contains("facilitator body too large"));
    assert_eq!(raw_attempts(&server), 1);

    let supported_server = raw_tcp_server(vec![raw_truncated_response(400, "{\"kinds\":")]);
    let supported = raw_remote(supported_server.port, 2, Duration::from_secs(1));
    let error = supported.supported().await.unwrap_err();
    assert_eq!(error.kind(), FaultKind::Network);
    assert!(!error_text(&error).contains("facilitator body too large"));
    assert_eq!(raw_attempts(&supported_server), 1);

    let settle_server = raw_tcp_server(vec![raw_truncated_response(200, "{\"success\":")]);
    let settle = raw_remote(settle_server.port, 2, Duration::from_secs(1));
    let claimant = ClaimantKey::new("broken-body-settle").unwrap();
    let error = settle
        .settle(&payment_request("broken-body-settle"), &claimant)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), FaultKind::Network);
    assert!(!error_text(&error).contains("facilitator body too large"));
    assert_eq!(raw_attempts(&settle_server), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_statusless_connect_is_retried_for_every_endpoint() {
    let closed = raw_tcp_server(vec![]);
    let connect_port = closed.port;
    drop(closed);

    let (verify, verify_attempts) = counted_remote(connect_port, 1, Duration::from_millis(100));
    let error = verify
        .verify(&payment_request("connect-verify"))
        .await
        .unwrap_err();
    assert_eq!(error.kind(), FaultKind::Network);
    assert_eq!(verify_attempts.load(std::sync::atomic::Ordering::SeqCst), 2);

    let (supported, supported_attempts) =
        counted_remote(connect_port, 1, Duration::from_millis(100));
    let error = supported.supported().await.unwrap_err();
    assert_eq!(error.kind(), FaultKind::Network);
    assert_eq!(
        supported_attempts.load(std::sync::atomic::Ordering::SeqCst),
        2
    );

    let (settle, settle_attempts) = counted_remote(connect_port, 1, Duration::from_millis(100));
    let claimant = ClaimantKey::new("connect-settle").unwrap();
    let error = settle
        .settle(&payment_request("connect-settle"), &claimant)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), FaultKind::Network);
    assert_eq!(settle_attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_statusless_timeout_is_not_retried_for_settle_but_is_for_verify() {
    use std::io::Read as _;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    fn hanging_server() -> RawTcpServer {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let attempts = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let attempts = Arc::clone(&attempts);
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                let mut streams = Vec::new();
                while !stop.load(Ordering::SeqCst) {
                    if let Ok((stream, _)) = listener.accept() {
                        attempts.fetch_add(1, Ordering::SeqCst);
                        stream
                            .set_read_timeout(Some(Duration::from_millis(5)))
                            .unwrap();
                        streams.push(stream);
                    }
                    for stream in &mut streams {
                        let mut input = [0; 1024];
                        drop(stream.read(&mut input));
                    }
                    std::thread::yield_now();
                }
            })
        };
        RawTcpServer {
            port,
            attempts,
            stop,
            thread: Some(thread),
        }
    }

    let verify_server = hanging_server();
    let verify = raw_remote(verify_server.port, 1, Duration::from_millis(30));
    let error = verify
        .verify(&payment_request("timeout-verify"))
        .await
        .unwrap_err();
    assert_eq!(error.kind(), FaultKind::Timeout);
    assert_eq!(raw_attempts(&verify_server), 2);

    let supported_server = hanging_server();
    let supported = raw_remote(supported_server.port, 1, Duration::from_millis(30));
    let error = supported.supported().await.unwrap_err();
    assert_eq!(error.kind(), FaultKind::Timeout);
    assert_eq!(raw_attempts(&supported_server), 2);

    let settle_server = hanging_server();
    let settle = raw_remote(settle_server.port, 1, Duration::from_millis(30));
    let claimant = ClaimantKey::new("timeout-settle").unwrap();
    let error = settle
        .settle(&payment_request("timeout-settle"), &claimant)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), FaultKind::Timeout);
    assert_eq!(raw_attempts(&settle_server), 1);
}

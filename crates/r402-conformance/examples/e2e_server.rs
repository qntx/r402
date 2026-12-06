//! Upstream-e2e resource-server process backed by the fake test mechanism.

#![allow(
    clippy::print_stdout,
    clippy::print_stderr,
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "process harness example"
)]

use std::process::ExitCode;
use std::sync::Arc;

use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use r402_core::amount::Amount;
use r402_core::price::{AssetAmount, Price};
use r402_core::wire::ResourceInfo;
use r402_http::runtime::{SystemClock, SystemRandom, TokioRuntime};
use r402_http::{LayerConfig, PaymentLayer, RemoteConfig, RemoteFacilitator, Routes};
use r402_server::{FacilitatorPort, Offer, ResourceServer, Route, ServerConfig};
use r402_testkit::fake::FakeServer;
use tokio::net::TcpListener;
use tokio::sync::Notify;

async fn protected() -> &'static str {
    "Protected endpoint accessed successfully"
}

fn json(body: &'static str) -> Response {
    (
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        body,
    )
        .into_response()
}

fn mechanism_available() -> bool {
    std::env::var("R402_E2E_MECHANISM")
        .as_deref()
        .unwrap_or("fake")
        == "fake"
}

fn endpoint() -> String {
    std::env::var("ENDPOINT_PATH").unwrap_or_else(|_| "/protected".to_owned())
}

#[tokio::main]
async fn main() -> ExitCode {
    if !mechanism_available() {
        eprintln!("mechanism family not available in this build (stage 1b/1c)");
        return ExitCode::FAILURE;
    }
    let port: u16 = std::env::var("PORT")
        .expect("PORT is required")
        .parse()
        .expect("PORT must be decimal");
    let facilitator_url = std::env::var("FACILITATOR_URL").expect("FACILITATOR_URL is required");
    let facilitator = RemoteFacilitator::new(
        reqwest::Url::parse(&facilitator_url).expect("FACILITATOR_URL must be a URL"),
        RemoteConfig::default(),
    )
    .expect("remote facilitator URL");
    let port_adapter: Arc<dyn FacilitatorPort> = Arc::new(facilitator);
    let path = endpoint();
    let route = Route {
        resource: ResourceInfo {
            url: format!("http://127.0.0.1:{port}{path}"),
            description: Some("fake mechanism smoke endpoint".to_owned()),
            mime_type: Some("text/plain".to_owned()),
            service_name: None,
            tags: None,
            icon_url: None,
        },
        offers: vec![Offer {
            scheme: "fake".parse().expect("fake scheme"),
            network: "fake:1".parse().expect("fake network"),
            price: Price::Asset(AssetAmount {
                asset: "FAKE".to_owned(),
                amount: Amount::from(1000_u128),
            }),
            pay_to: "merchant".to_owned(),
            max_timeout_seconds: 60,
            extra: None,
        }],
        extensions: None,
        streaming: false,
    };
    let server = ResourceServer::builder(
        port_adapter,
        Arc::new(SystemClock),
        Arc::new(TokioRuntime),
        Arc::new(SystemRandom),
    )
    .config(ServerConfig::default())
    .mechanism(Arc::new(FakeServer::new().expect("fake server mechanism")))
    .route("protected", route)
    .build()
    .expect("resource server");
    let layer = PaymentLayer::new(
        Arc::new(server),
        Routes::new().route(axum::http::Method::GET, path.clone(), "protected"),
        LayerConfig::default(),
    );
    let close = Arc::new(Notify::new());
    let close_state = Arc::clone(&close);
    let app = axum::Router::new()
        .route(&path, get(protected))
        .route("/health", get(|| async { json("{\"status\":\"ok\"}") }))
        .route(
            "/close",
            post(move || {
                let close_signal = Arc::clone(&close_state);
                async move {
                    close_signal.notify_one();
                    json("{\"status\":\"closing\"}")
                }
            }),
        )
        .layer(layer);
    let listener = TcpListener::bind(("127.0.0.1", port))
        .await
        .expect("bind server");
    println!("Server listening on 127.0.0.1:{port}");
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            close.notified().await;
        })
        .await
        .expect("serve resource server");
    ExitCode::SUCCESS
}

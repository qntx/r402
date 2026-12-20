//! Upstream-e2e resource-server process backed by a test, EVM or Solana mechanism.

#![allow(
    clippy::print_stdout,
    clippy::print_stderr,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::unwrap_in_result,
    clippy::panic,
    clippy::panic_in_result_fn,
    reason = "process harness example"
)]

use std::collections::BTreeMap;
use std::process::ExitCode;
use std::sync::Arc;

use axum::extract::State;
use axum::http::Uri;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use r402_core::amount::Amount;
use r402_core::entropy::OsEntropy;
use r402_core::wire::ResourceInfo;
use r402_http::runtime::{SystemClock, TokioRuntime};
use r402_http::{LayerConfig, PaymentLayer, RemoteConfig, RemoteFacilitator, Routes, SettleAmount};
use r402_server::{FacilitatorPort, ResourceServer, Route, ServerConfig};
use r402_transport::ReqwestTransport;
use tokio::net::TcpListener;
use tokio::sync::Notify;

mod e2e;

use e2e::Mechanism;

const BODY: &str = "Protected endpoint accessed successfully";

async fn protected(
    State(settle_amounts): State<Arc<BTreeMap<String, Amount>>>,
    uri: Uri,
) -> Response {
    let mut response = BODY.into_response();
    if let Some(amount) = settle_amounts.get(uri.path()) {
        response
            .extensions_mut()
            .insert(SettleAmount(amount.clone()));
    }
    response
}

fn json(body: &'static str) -> Response {
    (
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        body,
    )
        .into_response()
}

#[tokio::main]
async fn main() -> ExitCode {
    let mechanism_kind = match Mechanism::from_env() {
        Ok(kind) => kind,
        Err(code) => return code,
    };
    let harness = match mechanism_kind.server() {
        Ok(parts) => parts,
        Err(code) => return code,
    };
    let port: u16 = std::env::var("PORT")
        .expect("PORT is required")
        .parse()
        .expect("PORT must be decimal");
    let facilitator_url = std::env::var("FACILITATOR_URL").expect("FACILITATOR_URL is required");
    let facilitator = RemoteFacilitator::new(
        reqwest::Url::parse(&facilitator_url).expect("FACILITATOR_URL must be a URL"),
        Arc::new(ReqwestTransport::with_client(reqwest::Client::new())),
        Arc::new(TokioRuntime),
        RemoteConfig::default(),
    );
    let port_adapter: Arc<dyn FacilitatorPort> = Arc::new(facilitator);
    let mut builder = ResourceServer::builder(
        port_adapter,
        Arc::new(SystemClock),
        Arc::new(TokioRuntime),
        Arc::new(OsEntropy),
    )
    .config(ServerConfig::default());
    for mechanism in harness.mechanisms {
        builder = builder.mechanism(mechanism);
    }
    let mut bindings = Routes::new();
    let mut paid_router = axum::Router::new();
    let mut settle_amounts = BTreeMap::new();
    for paid in harness.routes {
        if let Some(amount) = paid.settle_amount {
            settle_amounts.insert(paid.path.to_owned(), amount);
        }
        builder = builder.route(
            paid.path,
            Route {
                resource: ResourceInfo {
                    url: format!("http://127.0.0.1:{port}{}", paid.path),
                    description: Some("smoke endpoint".to_owned()),
                    mime_type: Some("text/plain".to_owned()),
                    service_name: None,
                    tags: None,
                    icon_url: None,
                },
                offers: vec![paid.offer],
                extensions: None,
                streaming: false,
            },
        );
        bindings = bindings.route(axum::http::Method::GET, paid.path, paid.path);
        paid_router = paid_router.route(paid.path, get(protected));
    }
    let server = builder.build().expect("resource server");
    let layer = PaymentLayer::new(Arc::new(server), bindings, LayerConfig::default());
    let close = Arc::new(Notify::new());
    let close_state = Arc::clone(&close);
    let app = paid_router
        .with_state(Arc::new(settle_amounts))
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

//! Upstream-e2e resource-server process backed by a test or Solana mechanism.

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

use std::process::ExitCode;
use std::sync::Arc;

use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use r402_core::amount::Amount;
use r402_core::mechanism::ServerMechanism;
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

enum Mechanism {
    Fake,
    Svm,
}

fn mechanism() -> Result<Mechanism, ExitCode> {
    match std::env::var("R402_E2E_MECHANISM")
        .as_deref()
        .unwrap_or("fake")
    {
        "fake" => Ok(Mechanism::Fake),
        "svm" => Ok(Mechanism::Svm),
        _ => {
            eprintln!("mechanism family not available in this build");
            Err(ExitCode::FAILURE)
        }
    }
}

fn required(variable: &str) -> Result<String, ExitCode> {
    std::env::var(variable).map_err(|_| {
        eprintln!("required environment variable {variable} is not set");
        ExitCode::FAILURE
    })
}

fn fake_parts() -> (Arc<dyn ServerMechanism>, Offer) {
    (
        Arc::new(FakeServer::new().expect("fake server mechanism")),
        Offer {
            scheme: "fake".parse().expect("fake scheme"),
            network: "fake:1".parse().expect("fake network"),
            price: Price::Asset(AssetAmount {
                asset: "FAKE".to_owned(),
                amount: Amount::from(1000_u128),
            }),
            pay_to: "merchant".to_owned(),
            max_timeout_seconds: 60,
            extra: None,
        },
    )
}

fn svm_parts() -> Result<(Arc<dyn ServerMechanism>, Offer), ExitCode> {
    use r402_svm::networks::default_asset;
    use r402_svm::server::ExactSvmServer;

    let network: r402_core::network::Network = required("SVM_NETWORK")?
        .parse()
        .expect("SVM_NETWORK must be a CAIP-2 network");
    let pay_to = required("SERVER_SVM_ADDRESS")?;
    let asset = std::env::var("SVM_ASSET").unwrap_or_else(|_| {
        default_asset(&network)
            .unwrap_or_else(|| panic!("SVM_ASSET is not set and {network} has no default asset"))
            .mint
            .to_owned()
    });
    let amount: u128 = std::env::var("SVM_AMOUNT")
        .as_deref()
        .unwrap_or("1000")
        .parse()
        .expect("SVM_AMOUNT must be decimal atomic units");
    let mechanism = ExactSvmServer::new().expect("svm server mechanism");
    let offer = Offer {
        scheme: "exact".parse().expect("exact scheme"),
        network,
        price: Price::Asset(AssetAmount {
            asset,
            amount: Amount::from(amount),
        }),
        pay_to,
        max_timeout_seconds: 60,
        extra: None,
    };
    Ok((Arc::new(mechanism), offer))
}

fn endpoint() -> String {
    std::env::var("ENDPOINT_PATH").unwrap_or_else(|_| "/protected".to_owned())
}

#[tokio::main]
async fn main() -> ExitCode {
    let mechanism_kind = match mechanism() {
        Ok(kind) => kind,
        Err(code) => return code,
    };
    let (mechanism, offer) = match mechanism_kind {
        Mechanism::Fake => fake_parts(),
        Mechanism::Svm => match svm_parts() {
            Ok(parts) => parts,
            Err(code) => return code,
        },
    };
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
            description: Some("smoke endpoint".to_owned()),
            mime_type: Some("text/plain".to_owned()),
            service_name: None,
            tags: None,
            icon_url: None,
        },
        offers: vec![offer],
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
    .mechanism(mechanism)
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

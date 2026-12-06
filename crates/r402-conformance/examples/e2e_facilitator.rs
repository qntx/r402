//! Upstream-e2e facilitator process backed by the fake test mechanism.

#![allow(
    clippy::print_stdout,
    clippy::print_stderr,
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "process harness example"
)]

use std::collections::BTreeMap;
use std::process::ExitCode;
use std::sync::Arc;

use axum::response::{IntoResponse, Response};
use axum::routing::post;
use r402_core::ledger::MemoryLedger;
use r402_core::network::{Network, NetworkPattern};
use r402_core::time::Clock;
use r402_facilitator::{FacilitatorBuilder, RouterConfig, Runtime};
use r402_http::runtime::{SystemClock, TokioRuntime};
use r402_testkit::fake::FakeMechanism;
use tokio::net::TcpListener;
use tokio::sync::Notify;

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
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let ledger = Arc::new(MemoryLedger::new(1024, Arc::clone(&clock)));
    let runtime = Runtime {
        clock,
        sleeper: Arc::new(TokioRuntime),
        spawn: Arc::new(TokioRuntime),
    };
    let mechanism = Arc::new(FakeMechanism::new(BTreeMap::default()).expect("fake mechanism"));
    let network: Network = "fake:1".parse().expect("fake network");
    let facilitator = FacilitatorBuilder::new(runtime, ledger)
        .register([NetworkPattern::Exact(network)], mechanism)
        .build()
        .expect("facilitator");
    let close = Arc::new(Notify::new());
    let close_state = Arc::clone(&close);
    let app = r402_facilitator::router(facilitator, RouterConfig::default()).route(
        "/close",
        post(move || {
            let close_signal = Arc::clone(&close_state);
            async move {
                close_signal.notify_one();
                json("{\"status\":\"closing\"}")
            }
        }),
    );
    let listener = TcpListener::bind(("127.0.0.1", port))
        .await
        .expect("bind facilitator");
    println!("Facilitator listening on 127.0.0.1:{port}");
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            close.notified().await;
        })
        .await
        .expect("serve facilitator");
    ExitCode::SUCCESS
}

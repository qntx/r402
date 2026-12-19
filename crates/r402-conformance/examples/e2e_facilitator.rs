//! Upstream-e2e facilitator process backed by a test, EVM or Solana mechanism.

#![allow(
    clippy::print_stdout,
    clippy::print_stderr,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::unwrap_in_result,
    reason = "process harness example"
)]

use std::process::ExitCode;
use std::sync::Arc;

use axum::response::{IntoResponse, Response};
use axum::routing::post;
use r402_core::ledger::MemoryLedger;
use r402_core::network::NetworkPattern;
use r402_core::time::Clock;
use r402_facilitator::{FacilitatorBuilder, RouterConfig, Runtime};
use r402_http::runtime::{SystemClock, TokioRuntime};
use tokio::net::TcpListener;
use tokio::sync::Notify;

mod e2e;

use e2e::Mechanism;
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
    let port: u16 = std::env::var("PORT")
        .expect("PORT is required")
        .parse()
        .expect("PORT must be decimal");
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let ledger = Arc::new(MemoryLedger::new(1024, Arc::clone(&clock)));
    let runtime = Runtime {
        clock: Arc::clone(&clock),
        sleeper: Arc::new(TokioRuntime),
        spawn: Arc::new(TokioRuntime),
    };
    let registrations = match mechanism_kind.facilitator(Arc::clone(&clock)) {
        Ok(registrations) => registrations,
        Err(code) => return code,
    };
    let mut builder = FacilitatorBuilder::new(runtime, ledger);
    for (network, mechanism) in registrations {
        builder = builder.register([NetworkPattern::Exact(network)], mechanism);
    }
    let facilitator = builder.build().expect("facilitator");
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

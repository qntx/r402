//! Upstream-e2e facilitator process backed by a test or Solana mechanism.

#![allow(
    clippy::print_stdout,
    clippy::print_stderr,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::unwrap_in_result,
    reason = "process harness example"
)]

use std::collections::BTreeMap;
use std::process::ExitCode;
use std::sync::Arc;

use axum::response::{IntoResponse, Response};
use axum::routing::post;
use r402_core::ledger::MemoryLedger;
use r402_core::mechanism::FacilitatorMechanism;
use r402_core::network::{Network, NetworkPattern};
use r402_core::time::Clock;
use r402_facilitator::{FacilitatorBuilder, RouterConfig, Runtime};
use r402_http::runtime::{SystemClock, TokioRuntime};
use r402_testkit::fake::FakeMechanism;
use tokio::net::TcpListener;
use tokio::sync::Notify;
use zeroize::Zeroizing;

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

fn svm_mechanism(
    clock: Arc<dyn Clock>,
) -> Result<(Arc<dyn FacilitatorMechanism>, Network), ExitCode> {
    use r402_svm::facilitator::{ExactSvmFacilitator, FacilitatorConfig};
    use r402_svm::rpc::{RpcClient, RpcConfig, RpcSubmitter};
    use r402_svm::signer::LocalSigner;

    let network: Network = required("SVM_NETWORK")?
        .parse()
        .expect("SVM_NETWORK must be a CAIP-2 network");
    let url = required("SVM_RPC_URL")?;
    let key = Zeroizing::new(required("FACILITATOR_SVM_PRIVATE_KEY")?);
    let signer: Arc<dyn r402_svm::signer::Signer> = Arc::new(
        LocalSigner::from_base58(&key)
            .expect("FACILITATOR_SVM_PRIVATE_KEY must be a base58 keypair"),
    );
    let rpc = Arc::new(RpcClient::new(&url, RpcConfig::default()).expect("svm rpc client"));
    let submitter = Arc::new(RpcSubmitter::new(Arc::clone(&rpc), vec![signer]));
    let mechanism = ExactSvmFacilitator::new(
        network.clone(),
        rpc,
        submitter,
        clock,
        FacilitatorConfig::default(),
    )
    .expect("svm facilitator mechanism");
    Ok((Arc::new(mechanism), network))
}

#[tokio::main]
async fn main() -> ExitCode {
    let mechanism_kind = match mechanism() {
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
    let (mechanism, network): (Arc<dyn FacilitatorMechanism>, Network) = match mechanism_kind {
        Mechanism::Fake => (
            Arc::new(FakeMechanism::new(BTreeMap::default()).expect("fake mechanism")),
            "fake:1".parse().expect("fake network"),
        ),
        Mechanism::Svm => match svm_mechanism(clock) {
            Ok(pair) => pair,
            Err(code) => return code,
        },
    };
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

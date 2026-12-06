//! Upstream-e2e one-shot buyer process backed by a test or Solana mechanism.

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

use r402_client::Client;
use r402_core::mechanism::ClientMechanism;
use r402_http::PayLayer;
use r402_http::runtime::SystemClock;
use r402_testkit::fake::FakeClient;
use tower::{Layer as _, ServiceExt};
use zeroize::Zeroizing;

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

fn svm_mechanism() -> Result<Arc<dyn ClientMechanism>, ExitCode> {
    use r402_svm::client::{ClientConfig, ExactSvmClient};
    use r402_svm::rpc::{RpcClient, RpcConfig};
    use r402_svm::signer::LocalSigner;

    let url = required("SVM_RPC_URL")?;
    let key = Zeroizing::new(required("CLIENT_SVM_PRIVATE_KEY")?);
    let signer: Arc<dyn r402_svm::signer::Signer> = Arc::new(
        LocalSigner::from_base58(&key).expect("CLIENT_SVM_PRIVATE_KEY must be a base58 keypair"),
    );
    let provider = Arc::new(RpcClient::new(&url, RpcConfig::default()).expect("svm rpc client"));
    let mechanism = ExactSvmClient::new(signer, provider, ClientConfig::default())
        .expect("svm client mechanism");
    Ok(Arc::new(mechanism))
}

#[tokio::main]
async fn main() -> ExitCode {
    let mechanism: Arc<dyn ClientMechanism> = match mechanism() {
        Ok(Mechanism::Fake) => Arc::new(FakeClient::new().expect("fake client mechanism")),
        Ok(Mechanism::Svm) => match svm_mechanism() {
            Ok(mechanism) => mechanism,
            Err(code) => return code,
        },
        Err(code) => return code,
    };
    let base = std::env::var("RESOURCE_SERVER_URL").expect("RESOURCE_SERVER_URL is required");
    let path = std::env::var("ENDPOINT_PATH").expect("ENDPOINT_PATH is required");
    let url = format!("{}{}", base.trim_end_matches('/'), path);
    let client = Arc::new(
        Client::builder(Arc::new(SystemClock))
            .mechanism(mechanism)
            .build()
            .expect("buyer"),
    );
    let service = PayLayer::new(client).layer(reqwest::Client::new());
    let url = reqwest::Url::parse(&url).expect("resource URL");
    let request = reqwest::Request::new(reqwest::Method::GET, url);
    let result = service.oneshot(request).await;
    match result {
        Ok(response) => {
            let status = response.status().as_u16();
            let payment_response = r402_http::receipt(&response).cloned();
            let offer_error = response
                .headers()
                .get("payment-required")
                .and_then(|value| value.to_str().ok())
                .and_then(|text| {
                    r402_core::header::decode::<r402_core::wire::PaymentRequired>(text).ok()
                })
                .and_then(|required| required.error);
            let body = response.text().await.unwrap_or_default();
            let success = (200..300).contains(&status)
                && payment_response
                    .as_ref()
                    .is_some_and(|receipt| receipt.success);
            let error = if success { None } else { offer_error };
            let line = serde_json::json!({
                "success": success,
                "data": body,
                "status_code": status,
                "payment_response": payment_response,
                "error": error,
            });
            println!("{line}");
            if success {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(error) => {
            println!(
                "{}",
                serde_json::json!({
                    "success": false,
                    "error": error.to_string(),
                    "data": null,
                    "status_code": 0,
                    "payment_response": null,
                })
            );
            ExitCode::FAILURE
        }
    }
}

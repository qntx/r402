//! Upstream-e2e one-shot buyer process backed by the fake test mechanism.

#![allow(
    clippy::print_stdout,
    clippy::print_stderr,
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "process harness example"
)]

use std::process::ExitCode;
use std::sync::Arc;

use r402_client::Client;
use r402_http::PayLayer;
use r402_http::runtime::SystemClock;
use r402_testkit::fake::FakeClient;
use tower::{Layer as _, ServiceExt};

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
    let base = std::env::var("RESOURCE_SERVER_URL").expect("RESOURCE_SERVER_URL is required");
    let path = std::env::var("ENDPOINT_PATH").expect("ENDPOINT_PATH is required");
    let url = format!("{}{}", base.trim_end_matches('/'), path);
    let client = Arc::new(
        Client::builder(Arc::new(SystemClock))
            .mechanism(Arc::new(FakeClient::new().expect("fake client mechanism")))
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
            let body = response.text().await.unwrap_or_default();
            let success = (200..300).contains(&status)
                && payment_response
                    .as_ref()
                    .is_some_and(|receipt| receipt.success);
            let line = serde_json::json!({
                "success": success,
                "data": body,
                "status_code": status,
                "payment_response": payment_response,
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

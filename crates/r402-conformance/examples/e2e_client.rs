//! Upstream-e2e one-shot buyer process backed by a test, EVM or Solana mechanism.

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
use r402_http::PayLayer;
use r402_http::runtime::SystemClock;
use tower::{Layer as _, ServiceExt};

mod e2e;

use e2e::Mechanism;

#[tokio::main]
async fn main() -> ExitCode {
    let kind = match Mechanism::from_env() {
        Ok(kind) => kind,
        Err(code) => return code,
    };
    let mechanisms = match kind.client().await {
        Ok(mechanisms) => mechanisms,
        Err(code) => return code,
    };
    let base = std::env::var("RESOURCE_SERVER_URL").expect("RESOURCE_SERVER_URL is required");
    let path = std::env::var("ENDPOINT_PATH").expect("ENDPOINT_PATH is required");
    let url = format!("{}{}", base.trim_end_matches('/'), path);
    let mut builder = Client::builder(Arc::new(SystemClock));
    for mechanism in mechanisms {
        builder = builder.mechanism(mechanism);
    }
    let client = Arc::new(builder.build().expect("buyer"));
    let service = PayLayer::new(client).layer(reqwest::Client::new());
    let url = reqwest::Url::parse(&url).expect("resource URL");
    let request = reqwest::Request::new(reqwest::Method::GET, url);
    let result = service.oneshot(request).await;
    match result {
        Ok(response) => {
            let status = response.status().as_u16();
            let payment_response = r402_http::receipt(&response);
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

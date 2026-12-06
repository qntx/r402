//! Fuzz target: arbitrary PAYMENT-REQUIRED and PAYMENT-RESPONSE bytes through
//! the buyer layer never panic.

#![no_main]

use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use libfuzzer_sys::fuzz_target;
use r402_client::Client;
use r402_core::time::UnixTime;
use r402_http::PayLayer;
use r402_testkit::fake::FakeClient;
use r402_testkit::runtime::ManualRuntime;
use r402_testkit::time::ManualClock;
use tower::{Layer as _, Service, ServiceExt};

#[derive(Clone, Debug)]
struct MockInner {
    calls: Arc<Mutex<usize>>,
    required: Arc<Vec<u8>>,
    receipt: Arc<Vec<u8>>,
}

impl Service<reqwest::Request> for MockInner {
    type Response = reqwest::Response;
    type Error = reqwest::Error;
    type Future = r402_core::BoxFuture<'static, Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, _: reqwest::Request) -> Self::Future {
        let call = {
            let mut calls = self.calls.lock().expect("mock mutex");
            *calls += 1;
            *calls
        };
        let required = Arc::clone(&self.required);
        let receipt = Arc::clone(&self.receipt);
        Box::pin(async move {
            let mut response = http::Response::new(Vec::new());
            if call == 1 {
                *response.status_mut() = http::StatusCode::PAYMENT_REQUIRED;
                if let Ok(value) = http::HeaderValue::from_bytes(&required) {
                    response.headers_mut().insert("payment-required", value);
                }
            } else if let Ok(value) = http::HeaderValue::from_bytes(&receipt) {
                response.headers_mut().insert("payment-response", value);
            }
            Ok(reqwest::Response::from(response))
        })
    }
}

fuzz_target!(|data: &[u8]| {
    let split = data
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(data.len() / 2);
    let required = Arc::new(data[..split].to_vec());
    let receipt_start = (split + 1).min(data.len());
    let receipt = Arc::new(data[receipt_start..].to_vec());
    let clock = Arc::new(ManualClock::new(UnixTime::from_secs(1_800_000_000)));
    let runtime = ManualRuntime::new(Arc::clone(&clock));
    let client = Arc::new(
        Client::builder(clock)
            .mechanism(Arc::new(FakeClient::new().expect("fake client mechanism")))
            .build()
            .expect("client"),
    );
    let inner = MockInner {
        calls: Arc::new(Mutex::new(0)),
        required,
        receipt,
    };
    let mut service = PayLayer::new(client).layer(inner);
    let url = reqwest::Url::parse("http://example.test/paid").expect("valid URL");
    let request = reqwest::Request::new(reqwest::Method::GET, url);
    runtime.block_on(async move {
        let service = service.ready().await.expect("mock service is always ready");
        let _ = service.call(request).await;
    });
});

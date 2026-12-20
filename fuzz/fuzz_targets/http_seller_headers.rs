//! Fuzz target: arbitrary request header sets through the seller layer never
//! panic and only yield the transport contract's status codes.

#![no_main]

use std::convert::Infallible;
use std::sync::Arc;

use bytes::Bytes;
use http::header::HeaderName;
use http::{HeaderValue, Method, Request, Response, StatusCode};
use http_body_util::Full;
use libfuzzer_sys::fuzz_target;
use r402_core::BoxFuture;
use r402_core::entropy::Entropy;
use r402_core::error::Fault;
use r402_core::settlement::ClaimantKey;
use r402_core::time::{Clock, Sleeper, UnixTime};
use r402_core::version::X402Version;
use r402_core::wire::{
    PaymentRequest, SettleResponse, SupportedKind, SupportedResponse, VerifyResponse,
};
use r402_http::{LayerConfig, PaymentLayer, Routes};
use r402_server::{FacilitatorPort, ResourceServer, Route};
use r402_testkit::runtime::ManualRuntime;
use r402_testkit::time::ManualClock;
use tower::{Layer as _, Service, ServiceExt, service_fn};

#[derive(Debug)]
struct ImmediatePort;

struct FuzzEntropy;

impl Entropy for FuzzEntropy {
    fn fill(&self, out: &mut [u8]) -> Result<(), Fault> {
        out.fill(7);
        Ok(())
    }
}

impl FacilitatorPort for ImmediatePort {
    fn verify<'a>(&'a self, _: &'a PaymentRequest) -> BoxFuture<'a, Result<VerifyResponse, Fault>> {
        Box::pin(async {
            Ok(VerifyResponse {
                is_valid: true,
                invalid_reason: None,
                invalid_message: None,
                payer: Some("payer".to_owned()),
                extensions: None,
                extra: None,
            })
        })
    }

    fn settle<'a>(
        &'a self,
        request: &'a PaymentRequest,
        _claimant: &'a ClaimantKey,
    ) -> BoxFuture<'a, Result<SettleResponse, Fault>> {
        Box::pin(async move {
            Ok(SettleResponse {
                success: true,
                error_reason: None,
                error_message: None,
                payer: Some("payer".to_owned()),
                transaction: "fuzz-tx".to_owned(),
                network: request.payment_requirements.network.clone(),
                amount: None,
                extensions: None,
                extra: None,
            })
        })
    }

    fn supported(&self) -> BoxFuture<'_, Result<SupportedResponse, Fault>> {
        Box::pin(async {
            Ok(SupportedResponse {
                kinds: vec![SupportedKind {
                    x402_version: X402Version,
                    scheme: "fake".parse().expect("valid scheme"),
                    network: "fake:1".parse().expect("valid network"),
                    extra: None,
                }],
                extensions: Vec::new(),
                signers: Default::default(),
            })
        })
    }
}

fn fuzz_route() -> Route {
    Route {
        resource: r402_core::wire::ResourceInfo {
            url: "http://example.test/paid".to_owned(),
            description: None,
            mime_type: None,
            service_name: None,
            tags: None,
            icon_url: None,
        },
        offers: vec![r402_server::Offer {
            scheme: "fake".parse().expect("valid scheme"),
            network: "fake:1".parse().expect("valid network"),
            price: r402_core::price::Price::Asset(r402_core::price::AssetAmount {
                asset: "FAKE".to_owned(),
                amount: 1000_u128.into(),
            }),
            pay_to: "merchant".to_owned(),
            max_timeout_seconds: 60,
            extra: None,
        }],
        extensions: None,
        streaming: false,
    }
}

fuzz_target!(|data: &[u8]| {
    let clock = Arc::new(ManualClock::new(UnixTime::from_secs(1_800_000_000)));
    let runtime = ManualRuntime::new(Arc::clone(&clock));
    let port: Arc<dyn FacilitatorPort> = Arc::new(ImmediatePort);
    let clock_trait: Arc<dyn Clock> = clock.clone();
    let sleeper_trait: Arc<dyn Sleeper> = clock.clone();
    let server = ResourceServer::builder(port, clock_trait, sleeper_trait, Arc::new(FuzzEntropy))
        .mechanism(Arc::new(
            r402_testkit::fake::FakeServer::new().expect("fake server mechanism"),
        ))
        .route("paid", fuzz_route())
        .build()
        .expect("resource server");
    let layer = PaymentLayer::new(
        Arc::new(server),
        Routes::new().route(Method::GET, "/paid", "paid"),
        LayerConfig::default(),
    );
    let inner = service_fn(|_: Request<Full<Bytes>>| async {
        Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(b"ok"))))
    });
    let mut service = layer.layer(inner);

    let mut builder = Request::builder().method(Method::GET).uri("/paid");
    let mut parts: Vec<&[u8]> = data.split(|byte| *byte == 0).collect();
    if parts.len() % 2 == 1 {
        parts.push(b"");
    }
    let mut has_signature = false;
    for pair in parts.chunks(2) {
        let Ok(name) = HeaderName::from_bytes(pair[0]) else {
            continue;
        };
        let Ok(value) = HeaderValue::from_bytes(pair[1]) else {
            continue;
        };
        has_signature |= name.as_str().eq_ignore_ascii_case("payment-signature");
        builder = builder.header(name, value);
    }
    if !has_signature {
        let end = data.len().min(512);
        if let Ok(value) = HeaderValue::from_bytes(&data[..end]) {
            builder = builder.header("payment-signature", value);
        }
    }
    let request = builder
        .body(Full::new(Bytes::new()))
        .expect("valid request");

    runtime.block_on(async move {
        let service = service
            .ready()
            .await
            .expect("inner service is always ready");
        let response = service
            .call(request)
            .await
            .expect("inner service cannot fail");
        assert!(
            matches!(
                response.status(),
                StatusCode::OK
                    | StatusCode::BAD_REQUEST
                    | StatusCode::PAYMENT_REQUIRED
                    | StatusCode::PRECONDITION_FAILED
                    | StatusCode::INTERNAL_SERVER_ERROR
            ),
            "unexpected seller status {}",
            response.status()
        );
    });
});

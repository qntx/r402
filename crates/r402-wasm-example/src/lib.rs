//! `r402-wasm-example` — proof that the r402 RPC stacks run on `wasm32-unknown-unknown`.
//!
//! The crate contains the JavaScript edge that library crates
//! deliberately do not own: a fetch-based `FetchTransport`, a `setTimeout`
//! sleeper and entropy through `getrandom`'s JavaScript backend. This
//! publish=false crate is the outermost JavaScript edge used by the
//! Node-hosted wasm test binary, so JavaScript backend features are
//! enabled here rather than in any publishable library crate.
#![forbid(unsafe_code)]
#![cfg(target_arch = "wasm32")]

use std::time::Duration;

use futures_channel::oneshot;
use getrandom02 as _;
use getrandom03 as _;
use js_sys::{Reflect, Uint8Array};
use r402_core::BoxFuture;
use r402_core::time::Sleeper;
#[cfg(feature = "svm")]
use r402_svm as _;
use r402_transport::{HttpTransport, Request, Response, TransportError, TransportErrorKind};
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::{JsFuture, spawn_local};
use web_sys::{AbortSignal, Headers, ReadableStreamDefaultReader, RequestInit};

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_name = fetch)]
    fn fetch_global(input: &web_sys::Request) -> js_sys::Promise;

    #[wasm_bindgen(js_name = setTimeout)]
    fn set_timeout(handler: &js_sys::Function, timeout: f64);
}

fn js_string(value: &JsValue) -> Option<String> {
    value.as_string()
}

fn js_property(value: &JsValue, name: &str) -> JsValue {
    Reflect::get(value, &JsValue::from_str(name)).unwrap_or(JsValue::UNDEFINED)
}

fn classify_js_error(error: &JsValue) -> TransportErrorKind {
    let name = js_string(&js_property(error, "name")).unwrap_or_default();
    if name == "TimeoutError" {
        return TransportErrorKind::Timeout;
    }
    if name == "TypeError" {
        let cause = js_property(error, "cause");
        let code = js_string(&js_property(&cause, "code")).unwrap_or_default();
        if matches!(
            code.as_str(),
            "ECONNREFUSED" | "ENOTFOUND" | "EAI_AGAIN" | "EHOSTUNREACH" | "ENETUNREACH"
        ) {
            return TransportErrorKind::Connect;
        }
    }
    TransportErrorKind::Other
}

fn transport_js_error(error: &JsValue) -> TransportError {
    TransportError::new(classify_js_error(error))
}

fn u64_limit(max_response_bytes: usize) -> u64 {
    u64::try_from(max_response_bytes).unwrap_or(u64::MAX)
}

#[expect(
    clippy::future_not_send,
    reason = "the JavaScript fetch future is intentionally confined to spawn_local; callers receive only the Send oneshot receiver"
)]
async fn fetch_exchange(
    url: r402_transport::Url,
    json_body: Option<Vec<u8>>,
    headers: Vec<(&'static str, String)>,
    timeout: Duration,
    max_response_bytes: usize,
) -> Result<Response, TransportError> {
    let request_headers =
        Headers::new().map_err(|_| TransportError::new(TransportErrorKind::Other))?;
    if json_body.is_some() {
        request_headers
            .append("content-type", "application/json")
            .map_err(|_| TransportError::new(TransportErrorKind::Other))?;
    }
    for (name, value) in &headers {
        request_headers
            .append(name, value)
            .map_err(|_| TransportError::new(TransportErrorKind::Other))?;
    }
    let init = RequestInit::new();
    init.set_method(if json_body.is_some() { "POST" } else { "GET" });
    init.set_headers_headers(&request_headers);
    init.set_signal(Some(&AbortSignal::timeout_with_f64(
        timeout.as_secs_f64() * 1000.0,
    )));
    let body_array = json_body.as_deref().map(Uint8Array::from);
    if let Some(body_array) = &body_array {
        init.set_body_opt_u8_array(Some(body_array));
    }
    let request = web_sys::Request::new_with_str_and_init(url.as_str(), &init)
        .map_err(|error| transport_js_error(&error))?;
    let response = JsFuture::from(fetch_global(&request))
        .await
        .map_err(|error| transport_js_error(&error))?;
    let response: web_sys::Response = response
        .dyn_into()
        .map_err(|_| TransportError::new(TransportErrorKind::Other))?;
    let status = response.status();
    if let Ok(Some(length)) = response.headers().get("content-length")
        && length
            .parse::<u64>()
            .is_ok_and(|length| length > u64_limit(max_response_bytes))
    {
        if let Some(stream) = response.body() {
            drop(stream.cancel());
        }
        return Err(TransportError::new(TransportErrorKind::TooLarge).with_status(status));
    }
    let mut body = Vec::new();
    if let Some(stream) = response.body() {
        let reader = ReadableStreamDefaultReader::new(&stream)
            .map_err(|error| transport_js_error(&error).with_status(status))?;
        loop {
            let piece = JsFuture::from(reader.read())
                .await
                .map_err(|error| transport_js_error(&error).with_status(status))?;
            let done = js_property(&piece, "done").is_truthy();
            if done {
                break;
            }
            let value = js_property(&piece, "value");
            if value.is_undefined() || value.is_null() {
                continue;
            }
            let array: Uint8Array = value
                .dyn_into()
                .map_err(|_| TransportError::new(TransportErrorKind::Other).with_status(status))?;
            let bytes = array.to_vec();
            if body.len().saturating_add(bytes.len()) > max_response_bytes {
                drop(reader.cancel());
                reader.release_lock();
                return Err(TransportError::new(TransportErrorKind::TooLarge).with_status(status));
            }
            body.extend_from_slice(&bytes);
        }
        reader.release_lock();
    }
    Ok(Response { status, body })
}

/// A fetch-based [`HttpTransport`] for JavaScript hosts.
///
/// Each send copies the borrowed request into owned JavaScript input, runs the
/// non-`Send` fetch future with `spawn_local`, and returns only the `Send`
/// oneshot receiver to the caller. Request deadlines use `AbortSignal.timeout`.
#[derive(Clone, Copy, Debug, Default)]
pub struct FetchTransport;

impl HttpTransport for FetchTransport {
    fn send<'a>(&'a self, request: Request<'a>) -> BoxFuture<'a, Result<Response, TransportError>> {
        let url = request.url.clone();
        let json_body = request.json_body.map(<[u8]>::to_vec);
        let headers = request
            .headers
            .iter()
            .map(|(name, value)| (*name, (*value).to_owned()))
            .collect::<Vec<_>>();
        let timeout = request.timeout;
        let max_response_bytes = request.max_response_bytes;
        let (sender, receiver) = oneshot::channel();
        spawn_local(async move {
            let result = fetch_exchange(url, json_body, headers, timeout, max_response_bytes).await;
            drop(sender.send(result));
        });
        Box::pin(async move {
            receiver
                .await
                .unwrap_or_else(|_| Err(TransportError::new(TransportErrorKind::Other)))
        })
    }
}

/// A sleeper over JavaScript `setTimeout`.
#[derive(Clone, Copy, Debug, Default)]
pub struct TimeoutSleeper;

impl Sleeper for TimeoutSleeper {
    fn sleep(&self, duration: Duration) -> BoxFuture<'_, ()> {
        let (sender, receiver) = oneshot::channel();
        let callback = Closure::once_into_js(move || {
            sender.send(()).unwrap_or(());
        });
        set_timeout(callback.unchecked_ref(), duration.as_secs_f64() * 1000.0);
        Box::pin(async move {
            receiver.await.unwrap_or(());
        })
    }
}

/// Operating-system entropy through `getrandom`'s JavaScript backend.
#[derive(Clone, Copy, Debug, Default)]
pub struct WasmEntropy;

#[cfg(feature = "evm")]
impl r402_evm::entropy::Entropy for WasmEntropy {
    fn fill(&self, out: &mut [u8]) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        getrandom::fill(out)
            .map_err(|error| -> Box<dyn std::error::Error + Send + Sync> { Box::new(error) })
    }
}

/// A detached-task runtime over JavaScript's local task queue.
#[derive(Clone, Copy, Debug, Default)]
pub struct LocalSpawn;

impl r402_core::settle::Spawn for LocalSpawn {
    fn spawn(&self, task: BoxFuture<'static, ()>) {
        spawn_local(task);
    }
}

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_namespace = Date, js_name = now)]
    fn date_now() -> f64;
}

/// A clock over JavaScript `Date.now`.
#[derive(Clone, Copy, Debug, Default)]
pub struct JsClock;

impl r402_core::time::Clock for JsClock {
    fn now(&self) -> r402_core::time::UnixTime {
        let text = format!("{:.0}", date_now() / 1000.0);
        let seconds = text.parse::<u64>().unwrap_or(0);
        r402_core::time::UnixTime::from_secs(seconds)
    }
}

fn js_error(message: impl std::fmt::Display) -> JsError {
    JsError::new(&message.to_string())
}

#[cfg(any(feature = "evm", feature = "svm"))]
fn runtime() -> r402_facilitator::Runtime {
    r402_facilitator::Runtime {
        clock: std::sync::Arc::new(JsClock),
        sleeper: std::sync::Arc::new(TimeoutSleeper),
        spawn: std::sync::Arc::new(LocalSpawn),
    }
}

#[cfg(any(feature = "evm", feature = "svm"))]
fn facilitator_with(
    network: r402_core::network::Network,
    mechanism: std::sync::Arc<dyn r402_core::mechanism::FacilitatorMechanism>,
) -> Result<r402_facilitator::Facilitator, JsError> {
    let clock: std::sync::Arc<dyn r402_core::time::Clock> = std::sync::Arc::new(JsClock);
    let ledger = std::sync::Arc::new(r402_core::ledger::MemoryLedger::new(64, clock));
    r402_facilitator::FacilitatorBuilder::new(runtime(), ledger)
        .register(
            [r402_core::network::NetworkPattern::Exact(network)],
            mechanism,
        )
        .build()
        .map_err(js_error)
}

#[cfg(feature = "evm")]
fn evm_facilitator(
    rpc_url: &str,
    network_text: &str,
    private_key: &str,
) -> Result<(r402_core::network::Network, r402_facilitator::Facilitator), JsError> {
    use r402_evm::rpc::{RpcConfig, RpcProvider};
    use r402_evm::submitter::{AccountSubmitter, FacilitatorAccount, FeePolicy};
    use r402_evm::verify::{ChainConfig, ExactEvmFacilitator};

    let network: r402_core::network::Network = network_text.parse().map_err(js_error)?;
    let endpoint = r402_transport::Endpoint::parse(rpc_url).map_err(js_error)?;
    let rpc = std::sync::Arc::new(
        RpcProvider::new(
            &network,
            vec![endpoint],
            std::sync::Arc::new(FetchTransport),
            RpcConfig {
                timeout: Duration::from_secs(10),
                retries: 2,
                backoff_initial: Duration::from_millis(100),
                backoff_max: Duration::from_secs(1),
                max_response_bytes: 1024 * 1024,
                sleeper: std::sync::Arc::new(TimeoutSleeper),
                entropy: std::sync::Arc::new(WasmEntropy),
            },
        )
        .map_err(js_error)?,
    );
    let provider: std::sync::Arc<dyn r402_evm::provider::Provider> = rpc;
    let account = FacilitatorAccount::from_hex(private_key).map_err(js_error)?;
    let policy = FeePolicy {
        max_fee_per_gas: 100_000_000_000,
        max_priority_fee_per_gas: 2_000_000_000,
        legacy: false,
    };
    let submitter = std::sync::Arc::new(
        AccountSubmitter::new(
            vec![account],
            std::sync::Arc::clone(&provider),
            policy,
            &network,
        )
        .ok_or_else(|| js_error("evm account submitter"))?,
    );
    let mechanism = ExactEvmFacilitator::new(
        network.clone(),
        ChainConfig {
            provider,
            confirmations: 1,
            legacy: false,
            max_fee_per_gas: policy.max_fee_per_gas,
            max_priority_fee_per_gas: policy.max_priority_fee_per_gas,
            gas_cap: 2_000_000,
        },
        submitter,
    )
    .map_err(js_error)?;
    let facilitator = facilitator_with(network.clone(), std::sync::Arc::new(mechanism))?;
    Ok((network, facilitator))
}

#[cfg(feature = "svm")]
fn svm_facilitator(
    rpc_url: &str,
    network_text: &str,
    private_key: &str,
) -> Result<(r402_core::network::Network, r402_facilitator::Facilitator), JsError> {
    use r402_svm::facilitator::{ExactSvmFacilitator, FacilitatorConfig};
    use r402_svm::rpc::{RpcClient, RpcConfig, RpcSubmitter};
    use r402_svm::signer::LocalSigner;

    let network: r402_core::network::Network = network_text.parse().map_err(js_error)?;
    let endpoint = r402_transport::Endpoint::parse(rpc_url).map_err(js_error)?;
    let signer: std::sync::Arc<dyn r402_svm::signer::Signer> =
        std::sync::Arc::new(LocalSigner::from_base58(private_key).map_err(js_error)?);
    let rpc = std::sync::Arc::new(
        RpcClient::new(
            &network,
            vec![endpoint],
            std::sync::Arc::new(FetchTransport),
            RpcConfig {
                timeout: Duration::from_secs(10),
                read_retries: 2,
                max_response_bytes: 1024 * 1024,
                sleeper: std::sync::Arc::new(TimeoutSleeper),
            },
        )
        .map_err(js_error)?,
    );
    let submitter =
        std::sync::Arc::new(RpcSubmitter::new(std::sync::Arc::clone(&rpc), vec![signer]));
    let clock: std::sync::Arc<dyn r402_core::time::Clock> = std::sync::Arc::new(JsClock);
    let mechanism = ExactSvmFacilitator::new(
        network.clone(),
        rpc,
        submitter,
        clock,
        FacilitatorConfig::default(),
    )
    .map_err(js_error)?;
    let facilitator = facilitator_with(network.clone(), std::sync::Arc::new(mechanism))?;
    Ok((network, facilitator))
}

#[cfg(any(feature = "evm", feature = "svm"))]
fn reply_json<T: serde::Serialize>(reply: &r402_facilitator::Reply<T>) -> Result<String, JsError> {
    serde_json::to_string(&reply.body).map_err(js_error)
}

#[cfg(any(feature = "evm", feature = "svm"))]
macro_rules! facilitator_exports {
    ($family:ident, $supported:ident, $verify:ident, $settle:ident, $router_supported:ident) => {
        /// Builds the facilitator and serves its serialized supported snapshot.
        ///
        /// # Errors
        /// Returns a JavaScript error when construction, input decoding, or the engine call fails.
        #[wasm_bindgen]
        pub fn $supported(
            rpc_url: &str,
            network: &str,
            private_key: &str,
        ) -> Result<String, JsError> {
            let (_, facilitator) = $family(rpc_url, network, private_key)?;
            reply_json(&facilitator.handle_supported())
        }

        /// Builds the facilitator and handles one serialized verify request.
        ///
        /// # Errors
        /// Returns a JavaScript error when construction, input decoding, or the engine call fails.
        #[wasm_bindgen]
        pub async fn $verify(
            rpc_url: &str,
            network: &str,
            private_key: &str,
            body: &str,
        ) -> Result<String, JsError> {
            let (_, facilitator) = $family(rpc_url, network, private_key)?;
            let reply = facilitator
                .handle_verify(Ok(body.as_bytes()), |_, _| Ok(()))
                .await;
            reply_json(&reply)
        }

        /// Builds the facilitator and handles one serialized settle request.
        ///
        /// # Errors
        /// Returns a JavaScript error when construction, input decoding, or the engine call fails.
        #[wasm_bindgen]
        pub async fn $settle(
            rpc_url: &str,
            network: &str,
            private_key: &str,
            body: &str,
        ) -> Result<String, JsError> {
            let (_, facilitator) = $family(rpc_url, network, private_key)?;
            let reply = facilitator
                .handle_settle(Ok(body.as_bytes()), &[], |_, _| Ok(()))
                .await;
            reply_json(&reply)
        }

        /// Serves `/supported` once through the axum router service.
        ///
        /// # Errors
        /// Returns a JavaScript error when construction, input decoding, or the engine call fails.
        #[wasm_bindgen]
        pub async fn $router_supported(
            rpc_url: &str,
            network: &str,
            private_key: &str,
        ) -> Result<u16, JsError> {
            use tower::ServiceExt as _;

            let (_, facilitator) = $family(rpc_url, network, private_key)?;
            let router =
                r402_facilitator::router(facilitator, r402_facilitator::RouterConfig::default());
            let request = http::Request::builder()
                .uri("/supported")
                .body(axum::body::Body::empty())
                .map_err(js_error)?;
            let response = router.oneshot(request).await.map_err(js_error)?;
            Ok(response.status().as_u16())
        }
    };
}

#[cfg(feature = "evm")]
facilitator_exports!(
    evm_facilitator,
    evm_facilitator_supported,
    evm_facilitator_verify,
    evm_facilitator_settle,
    evm_router_supported
);

#[cfg(feature = "svm")]
facilitator_exports!(
    svm_facilitator,
    svm_facilitator_supported,
    svm_facilitator_verify,
    svm_facilitator_settle,
    svm_router_supported
);

/// Calls a remote facilitator's supported method through `RemoteFacilitator` and fetch.
///
/// # Errors
/// Returns a JavaScript error when construction, input decoding, or the engine call fails.
#[wasm_bindgen]
pub async fn remote_supported(base_url: &str) -> Result<String, JsError> {
    use r402_server::FacilitatorPort as _;

    let url = r402_transport::Url::parse(base_url).map_err(js_error)?;
    let remote = r402_http::RemoteFacilitator::new(
        url,
        std::sync::Arc::new(FetchTransport),
        std::sync::Arc::new(TimeoutSleeper),
        r402_http::RemoteConfig::default(),
    );
    let response = remote.supported().await.map_err(js_error)?;
    serde_json::to_string(&response).map_err(js_error)
}

#[cfg(any(feature = "evm", feature = "svm"))]
fn resource_server(
    facilitator: r402_facilitator::Facilitator,
    mechanism: std::sync::Arc<dyn r402_core::mechanism::ServerMechanism>,
    network: r402_core::network::Network,
    asset: &str,
    pay_to: &str,
    amount: &str,
    resource_url: &str,
) -> Result<std::sync::Arc<r402_server::ResourceServer>, JsError> {
    let amount: u128 = amount.parse().map_err(js_error)?;
    let offer = r402_server::Offer {
        scheme: "exact".parse().map_err(js_error)?,
        network,
        price: r402_core::price::Price::Asset(r402_core::price::AssetAmount {
            asset: asset.to_owned(),
            amount: r402_core::amount::Amount::from(amount),
        }),
        pay_to: pay_to.to_owned(),
        max_timeout_seconds: 60,
        extra: None,
    };
    let route = r402_server::Route {
        resource: r402_core::wire::ResourceInfo {
            url: resource_url.to_owned(),
            description: None,
            mime_type: None,
            service_name: None,
            tags: None,
            icon_url: None,
        },
        offers: vec![offer],
        extensions: None,
        streaming: false,
    };
    let clock: std::sync::Arc<dyn r402_core::time::Clock> = std::sync::Arc::new(JsClock);
    let randomness: std::sync::Arc<dyn r402_server::Randomness> =
        std::sync::Arc::new(r402_http::runtime::SystemRandom);
    let server = r402_server::ResourceServer::builder(
        std::sync::Arc::new(r402_http::InProcess(facilitator)),
        clock,
        std::sync::Arc::new(TimeoutSleeper),
        randomness,
    )
    .mechanism(mechanism)
    .route("resource", route)
    .build()
    .map_err(js_error)?;
    Ok(std::sync::Arc::new(server))
}

#[cfg(any(feature = "evm", feature = "svm"))]
async fn seller_layer_status(
    server: std::sync::Arc<r402_server::ResourceServer>,
) -> Result<u16, JsError> {
    use tower::{Layer as _, ServiceExt as _, service_fn};

    let layer = r402_http::PaymentLayer::new(
        server,
        r402_http::Routes::new().route(http::Method::GET, "/", "resource"),
        r402_http::LayerConfig::default(),
    );
    let inner = service_fn(
        |_request: http::Request<http_body_util::Full<bytes::Bytes>>| async {
            Ok::<_, std::convert::Infallible>(http::Response::new(http_body_util::Full::new(
                bytes::Bytes::new(),
            )))
        },
    );
    let service = layer.layer(inner);
    let request = http::Request::builder()
        .uri("/")
        .body(http_body_util::Full::new(bytes::Bytes::new()))
        .map_err(js_error)?;
    let response = service.oneshot(request).await.map_err(js_error)?;
    Ok(response.status().as_u16())
}

#[cfg(any(feature = "evm", feature = "svm"))]
macro_rules! server_exports {
    ($family:ident, $mechanism:expr, $required:ident, $seller:ident) => {
        /// Builds a resource server over `InProcess` and returns one payment-required document.
        ///
        /// # Errors
        /// Returns a JavaScript error when construction, input decoding, or the engine call fails.
        #[wasm_bindgen]
        pub async fn $required(
            rpc_url: &str,
            network: &str,
            private_key: &str,
            asset: &str,
            pay_to: &str,
            amount: &str,
            resource_url: &str,
        ) -> Result<String, JsError> {
            let (network, facilitator) = $family(rpc_url, network, private_key)?;
            let server = resource_server(
                facilitator,
                std::sync::Arc::new($mechanism),
                network,
                asset,
                pay_to,
                amount,
                resource_url,
            )?;
            let required = server
                .payment_required("resource")
                .await
                .map_err(js_error)?;
            serde_json::to_string(&required).map_err(js_error)
        }

        /// Calls the seller `PaymentLayer` around a trivial service once.
        ///
        /// # Errors
        /// Returns a JavaScript error when construction, input decoding, or the engine call fails.
        #[wasm_bindgen]
        pub async fn $seller(
            rpc_url: &str,
            network: &str,
            private_key: &str,
            asset: &str,
            pay_to: &str,
            amount: &str,
            resource_url: &str,
        ) -> Result<u16, JsError> {
            let (network, facilitator) = $family(rpc_url, network, private_key)?;
            let server = resource_server(
                facilitator,
                std::sync::Arc::new($mechanism),
                network,
                asset,
                pay_to,
                amount,
                resource_url,
            )?;
            seller_layer_status(server).await
        }
    };
}

#[cfg(feature = "evm")]
server_exports!(
    evm_facilitator,
    r402_evm::server::ExactEvmServer::new(),
    evm_payment_required,
    evm_seller_layer_status
);

#[cfg(feature = "svm")]
server_exports!(
    svm_facilitator,
    r402_svm::server::ExactSvmServer::new().map_err(js_error)?,
    svm_payment_required,
    svm_seller_layer_status
);

/// Builds an EVM client payload for a serialized payment-required document.
///
/// # Errors
/// Returns a JavaScript error when construction, input decoding, or the engine call fails.
#[cfg(feature = "evm")]
#[wasm_bindgen]
pub async fn evm_client_payload(private_key: &str, required_json: &str) -> Result<String, JsError> {
    use r402_evm::client::{ExactEvmClient, LocalSigner};

    let signer = LocalSigner::from_hex(private_key).map_err(js_error)?;
    let mechanism = ExactEvmClient::new(signer, WasmEntropy);
    let clock: std::sync::Arc<dyn r402_core::time::Clock> = std::sync::Arc::new(JsClock);
    let client = r402_client::Client::builder(clock)
        .mechanism(std::sync::Arc::new(mechanism))
        .build()
        .map_err(js_error)?;
    let required: r402_core::wire::PaymentRequired =
        serde_json::from_str(required_json).map_err(js_error)?;
    let payment = client
        .pay("wasm.example", &required)
        .await
        .map_err(js_error)?;
    serde_json::to_string(&payment.payload).map_err(js_error)
}

/// Builds an SVM client payload for a serialized payment-required document.
///
/// # Errors
/// Returns a JavaScript error when construction, input decoding, or the engine call fails.
#[cfg(feature = "svm")]
#[wasm_bindgen]
pub async fn svm_client_payload(
    rpc_url: &str,
    network_text: &str,
    private_key: &str,
    required_json: &str,
) -> Result<String, JsError> {
    use r402_svm::client::{ClientConfig, ExactSvmClient};
    use r402_svm::rpc::{RpcClient, RpcConfig};
    use r402_svm::signer::LocalSigner;

    let network: r402_core::network::Network = network_text.parse().map_err(js_error)?;
    let endpoint = r402_transport::Endpoint::parse(rpc_url).map_err(js_error)?;
    let signer: std::sync::Arc<dyn r402_svm::signer::Signer> =
        std::sync::Arc::new(LocalSigner::from_base58(private_key).map_err(js_error)?);
    let provider = std::sync::Arc::new(
        RpcClient::new(
            &network,
            vec![endpoint],
            std::sync::Arc::new(FetchTransport),
            RpcConfig {
                timeout: Duration::from_secs(10),
                read_retries: 2,
                max_response_bytes: 1024 * 1024,
                sleeper: std::sync::Arc::new(TimeoutSleeper),
            },
        )
        .map_err(js_error)?,
    );
    let mechanism =
        ExactSvmClient::new(signer, provider, ClientConfig::default()).map_err(js_error)?;
    let clock: std::sync::Arc<dyn r402_core::time::Clock> = std::sync::Arc::new(JsClock);
    let client = r402_client::Client::builder(clock)
        .mechanism(std::sync::Arc::new(mechanism))
        .build()
        .map_err(js_error)?;
    let required: r402_core::wire::PaymentRequired =
        serde_json::from_str(required_json).map_err(js_error)?;
    let payment = client
        .pay("wasm.example", &required)
        .await
        .map_err(js_error)?;
    serde_json::to_string(&payment.payload).map_err(js_error)
}

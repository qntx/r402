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

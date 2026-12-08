//! The optional axum HTTP adapter.

use std::sync::Arc;
use std::time::Duration;

use axum::body::to_bytes;
use axum::extract::{Request, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use r402_core::error::{ErrorCode, Rejection};
use r402_core::limits::MAX_JSON_BYTES;
use r402_core::network::Network;
use r402_core::scheme::Scheme;
use r402_core::settlement::ClaimantKey;
use r402_core::wire::{SettleResponse, VerifyResponse};

use crate::engine::{Denial, Either, race};
use crate::{Facilitator, Reply, Status, TooLarge};

/// Authorises a decoded request before the engine acts on it.
pub trait Authorize: Send + Sync {
    /// `parts` are the HTTP request's head (headers, extensions set by
    /// embedder middleware such as an authenticated key id).
    ///
    /// # Errors
    ///
    /// The [`Denial`] the request is refused with.
    fn authorize(
        &self,
        parts: &http::request::Parts,
        network: &Network,
        scheme: &Scheme,
    ) -> Result<(), Denial>;
}

/// Configuration of the HTTP adapter.
#[derive(Clone)]
pub struct RouterConfig {
    /// The most time one HTTP request waits for its engine answer.
    pub request_timeout: Duration,
    /// The authorisation hook of `/verify` and `/settle`; `/supported` and
    /// `/health` never call it.
    pub authorize: Option<Arc<dyn Authorize>>,
}

impl std::fmt::Debug for RouterConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RouterConfig")
            .field("request_timeout", &self.request_timeout)
            .finish_non_exhaustive()
    }
}

impl Default for RouterConfig {
    fn default() -> Self {
        Self {
            request_timeout: Duration::from_secs(30),
            authorize: None,
        }
    }
}

#[derive(Clone)]
struct AppState {
    facilitator: Facilitator,
    config: RouterConfig,
}

/// Builds the HTTP contract router.
///
/// The router has no authentication, CORS, global state or shutdown route.
pub fn router(facilitator: Facilitator, config: RouterConfig) -> axum::Router {
    let state = AppState {
        facilitator,
        config,
    };
    axum::Router::new()
        .route("/verify", post(verify))
        .route("/settle", post(settle))
        .route("/supported", get(supported))
        .route("/health", get(health))
        .with_state(state)
}

async fn verify(State(state): State<AppState>, request: Request) -> Response {
    let (parts, incoming) = request.into_parts();
    let bytes: Result<bytes::Bytes, axum::Error> = to_bytes(incoming, MAX_JSON_BYTES).await;
    let body = bytes.as_ref().map(AsRef::as_ref).map_err(|_| TooLarge);
    let work = state
        .facilitator
        .handle_verify(body, |n, s| authorize(&state, &parts, n, s));
    let timeout = state
        .facilitator
        .runtime()
        .sleeper
        .sleep(state.config.request_timeout);
    match race(work, timeout).await {
        Either::Left(reply) => reply_response(&reply),
        Either::Right(()) => {
            let rejection =
                Rejection::new(&ErrorCode::UnexpectedVerifyError).with_message("timed out");
            json_response(
                http::StatusCode::GATEWAY_TIMEOUT,
                &serde_json::json!(VerifyResponse::invalid(&rejection)),
            )
        }
    }
}

async fn settle(State(state): State<AppState>, request: Request) -> Response {
    let (parts, incoming) = request.into_parts();
    let idempotency_keys: Vec<Vec<u8>> = parts
        .headers
        .get_all(ClaimantKey::HEADER)
        .iter()
        .map(|value| value.as_bytes().to_vec())
        .collect();
    let bytes: Result<bytes::Bytes, axum::Error> = to_bytes(incoming, MAX_JSON_BYTES).await;
    let network = state
        .facilitator
        .network_hint(bytes.as_ref().ok().map(AsRef::as_ref));
    let body = bytes.as_ref().map(AsRef::as_ref).map_err(|_| TooLarge);
    let key_refs: Vec<&[u8]> = idempotency_keys.iter().map(Vec::as_slice).collect();
    let work = state
        .facilitator
        .handle_settle(body, &key_refs, |n, s| authorize(&state, &parts, n, s));
    let timeout = state
        .facilitator
        .runtime()
        .sleeper
        .sleep(state.config.request_timeout);
    match race(work, timeout).await {
        Either::Left(reply) => reply_response(&reply),
        Either::Right(()) => {
            let rejection = Rejection::new(&ErrorCode::UnexpectedSettleError).with_message(
                "timed out; the settlement continues, retry with the same Idempotency-Key for its outcome",
            );
            json_response(
                http::StatusCode::GATEWAY_TIMEOUT,
                &serde_json::json!(SettleResponse::failure(network, &rejection, None)),
            )
        }
    }
}

fn authorize(
    state: &AppState,
    parts: &http::request::Parts,
    network: &Network,
    scheme: &Scheme,
) -> Result<(), Denial> {
    state
        .config
        .authorize
        .as_ref()
        .map_or(Ok(()), |hook| hook.authorize(parts, network, scheme))
}

async fn supported(State(state): State<AppState>) -> Response {
    reply_response(&state.facilitator.handle_supported())
}

async fn health(State(state): State<AppState>) -> Response {
    if state.facilitator.is_accepting() {
        json_response(http::StatusCode::OK, &serde_json::json!({"status":"ok"}))
    } else {
        json_response(
            http::StatusCode::SERVICE_UNAVAILABLE,
            &serde_json::json!({"status":"shutting_down"}),
        )
    }
}

fn reply_response<T: WireBody>(reply: &Reply<T>) -> Response {
    let status = match reply.status {
        Status::Ok => http::StatusCode::OK,
        Status::BadRequest => http::StatusCode::BAD_REQUEST,
        Status::Forbidden => http::StatusCode::FORBIDDEN,
        Status::PayloadTooLarge => http::StatusCode::PAYLOAD_TOO_LARGE,
        Status::TooManyRequests => http::StatusCode::TOO_MANY_REQUESTS,
        Status::InternalError => http::StatusCode::INTERNAL_SERVER_ERROR,
        Status::ServiceUnavailable => http::StatusCode::SERVICE_UNAVAILABLE,
        Status::GatewayTimeout => http::StatusCode::GATEWAY_TIMEOUT,
    };
    json_bytes_response(status, reply.body.to_json())
}

fn json_response(status: http::StatusCode, value: &serde_json::Value) -> Response {
    json_bytes_response(status, json_vec(value))
}

fn json_bytes_response(status: http::StatusCode, body: Vec<u8>) -> Response {
    (
        status,
        [(http::header::CONTENT_TYPE, "application/json")],
        body,
    )
        .into_response()
}

fn json_vec(value: &serde_json::Value) -> Vec<u8> {
    serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec())
}

trait WireBody {
    fn to_json(&self) -> Vec<u8>;
}

impl WireBody for VerifyResponse {
    fn to_json(&self) -> Vec<u8> {
        serde_json::to_vec(self).unwrap_or_else(|_| b"{}".to_vec())
    }
}

impl WireBody for SettleResponse {
    fn to_json(&self) -> Vec<u8> {
        serde_json::to_vec(self).unwrap_or_else(|_| b"{}".to_vec())
    }
}

impl WireBody for r402_core::wire::SupportedResponse {
    fn to_json(&self) -> Vec<u8> {
        serde_json::to_vec(self).unwrap_or_else(|_| b"{}".to_vec())
    }
}

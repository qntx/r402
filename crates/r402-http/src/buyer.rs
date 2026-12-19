//! The buyer-side tower layer.

use std::error::Error;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use r402_core::header;
use r402_core::wire::DecodeError;
use r402_core::wire::{PaymentRequired, SettleResponse};
use reqwest::header::HeaderName;
use tower::{Layer, Service};

const PAYMENT_SIGNATURE: HeaderName = HeaderName::from_static("payment-signature");
const PAYMENT_REQUIRED: HeaderName = HeaderName::from_static("payment-required");
const PAYMENT_RESPONSE: HeaderName = HeaderName::from_static("payment-response");

/// Decodes the settlement receipt carried by the `PAYMENT-RESPONSE` header.
///
/// This intentionally reads the wire header rather than response extensions:
/// reqwest's wasm response type has no extensions, and the buyer API is the
/// same on every target.
#[must_use]
pub fn receipt(response: &reqwest::Response) -> Option<SettleResponse> {
    decode_receipt(response)
}

/// Why a paid request failed.
#[derive(Debug)]
pub enum PayError {
    /// HTTP transport failed.
    Http(reqwest::Error),
    /// No payment could be built.
    Payment(r402_client::PayError),
    /// The 402 `PAYMENT-REQUIRED` header did not decode.
    InvalidPaymentRequired(DecodeError),
    /// The selected payment payload did not encode.
    ///
    /// Encoding a payload that was itself decoded as JSON cannot fail in
    /// practice: `serde_json::Value` cannot hold non-finite numbers or
    /// non-string object keys. The error variant keeps the failure explicit
    /// instead of relying on a cfg-dependent future or returning the original
    /// 402 response across an await.
    Encode(serde_json::Error),
    /// The request body cannot be replayed.
    NotReplayable {
        /// The decoded payment offer, when one was present and valid.
        payment_required: Option<Box<PaymentRequired>>,
    },
}

impl fmt::Display for PayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Http(error) => write!(f, "HTTP transport failed: {error}"),
            Self::Payment(error) => write!(f, "payment selection failed: {error}"),
            Self::InvalidPaymentRequired(error) => {
                write!(f, "PAYMENT-REQUIRED did not decode: {error}")
            }
            Self::Encode(error) => write!(f, "payment payload did not encode: {error}"),
            Self::NotReplayable { .. } => f.write_str("request body cannot be replayed"),
        }
    }
}

impl Error for PayError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Http(error) => Some(error),
            Self::Payment(error) => Some(error),
            Self::InvalidPaymentRequired(error) => Some(error),
            Self::Encode(error) => Some(error),
            Self::NotReplayable { .. } => None,
        }
    }
}

/// A tower layer that pays 402 offers and retries once.
#[derive(Clone, Debug)]
pub struct PayLayer {
    client: Arc<r402_client::Client>,
}

impl PayLayer {
    /// Creates the layer.
    #[must_use]
    pub const fn new(client: Arc<r402_client::Client>) -> Self {
        Self { client }
    }
}

impl<S> Layer<S> for PayLayer {
    type Service = PayService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        PayService {
            inner,
            client: Arc::clone(&self.client),
        }
    }
}

/// The service produced by [`PayLayer`].
#[derive(Clone, Debug)]
pub struct PayService<S> {
    inner: S,
    client: Arc<r402_client::Client>,
}

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

impl<S> Service<reqwest::Request> for PayService<S>
where
    S: Service<reqwest::Request, Response = reqwest::Response, Error = reqwest::Error>
        + Clone
        + Send
        + 'static,
    S::Future: Send + 'static,
{
    type Response = reqwest::Response;
    type Error = PayError;
    type Future = BoxFuture<'static, Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx).map_err(PayError::Http)
    }

    fn call(&mut self, request: reqwest::Request) -> Self::Future {
        let mut inner = self.inner.clone();
        std::mem::swap(&mut self.inner, &mut inner);
        let client = Arc::clone(&self.client);
        Box::pin(async move { handle(&mut inner, client, request).await })
    }
}

async fn handle<S>(
    inner: &mut S,
    client: Arc<r402_client::Client>,
    request: reqwest::Request,
) -> Result<reqwest::Response, PayError>
where
    S: Service<reqwest::Request, Response = reqwest::Response, Error = reqwest::Error>,
{
    let host = host_with_port(request.url());
    let had_payment_signature = request.headers().contains_key(PAYMENT_SIGNATURE);
    let retry_request = request.try_clone();
    let (retry_request, required) = {
        let first = inner.call(request).await.map_err(PayError::Http)?;
        if had_payment_signature || first.status() != reqwest::StatusCode::PAYMENT_REQUIRED {
            return Ok(first);
        }
        let required = match decode_required(&first) {
            Required::Present(required) => Some(required),
            Required::Missing => None,
            Required::Invalid(error) => return Err(PayError::InvalidPaymentRequired(error)),
        };
        let Some(retry_request) = retry_request else {
            return Err(PayError::NotReplayable {
                payment_required: required.map(Box::new),
            });
        };
        let Some(required) = required else {
            return Ok(first);
        };
        (retry_request, required)
    };
    let payment = client
        .pay(&host, &required)
        .await
        .map_err(PayError::Payment)?;
    let encoded = match header::encode(&payment.payload) {
        Ok(encoded) => encoded,
        Err(error) => {
            payment.release();
            return Err(PayError::Encode(error));
        }
    };
    let mut retry_request = retry_request;
    if let Ok(value) = reqwest::header::HeaderValue::from_str(&encoded) {
        retry_request.headers_mut().insert(PAYMENT_SIGNATURE, value);
    }
    std::future::poll_fn(|cx| inner.poll_ready(cx))
        .await
        .map_err(PayError::Http)?;
    let retry = inner.call(retry_request).await.map_err(PayError::Http)?;
    let settlement = decode_receipt(&retry);
    let release = retry.status() == reqwest::StatusCode::PAYMENT_REQUIRED
        && settlement
            .is_none_or(|settlement| !settlement.success && settlement.transaction.is_empty());
    if release {
        payment.release();
    }
    Ok(retry)
}
enum Required {
    Present(PaymentRequired),
    Missing,
    Invalid(DecodeError),
}

fn decode_required(response: &reqwest::Response) -> Required {
    let mut values = response.headers().get_all(PAYMENT_REQUIRED).iter();
    let Some(value) = values.next() else {
        return Required::Missing;
    };
    if values.next().is_some() {
        return Required::Missing;
    }
    let Ok(text) = value.to_str() else {
        return Required::Missing;
    };
    match header::decode::<PaymentRequired>(text) {
        Ok(required) => Required::Present(required),
        Err(error) => Required::Invalid(error),
    }
}

fn decode_receipt(response: &reqwest::Response) -> Option<SettleResponse> {
    let value = response.headers().get(PAYMENT_RESPONSE)?;
    let text = value.to_str().ok()?;
    header::decode::<SettleResponse>(text).ok()
}

fn host_with_port(url: &reqwest::Url) -> String {
    let mut host = url.host_str().unwrap_or_default().to_owned();
    if let Some(port) = url.port() {
        host.push(':');
        host.push_str(&port.to_string());
    }
    host
}

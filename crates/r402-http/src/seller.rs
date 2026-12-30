//! The seller-side tower layer.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::error::Error;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use bytes::Bytes;
use http::header::{CACHE_CONTROL, CONTENT_TYPE};
use http::{HeaderMap, HeaderName, HeaderValue, Method, Request, Response, StatusCode};
use http_body::Body;
use http_body_util::{BodyExt, Full, Limited};
use r402_core::amount::Amount;
use r402_core::error::ErrorCode;
use r402_core::header;
use r402_core::limits::MAX_HEADER_BYTES;
use r402_core::wire::{PaymentPayload, PaymentRequired, SettleResponse};
use r402_server::{Begin, Presented, ResourceServer, Settlement};
use tower::{Layer, Service};

/// The boxed error type of response bodies.
pub type BoxError = Box<dyn Error + Send + Sync + 'static>;

/// The uniform response body type of the layer.
pub type ResponseBody = http_body_util::combinators::UnsyncBoxBody<Bytes, BoxError>;

/// The actual amount an authorization-flow handler chooses to settle.
///
/// A handler inserts this extension into its response. The payment layer
/// always removes it before the response leaves the layer, so it never
/// reaches the buyer, and passes it to `Authorized::settle`. Outside the
/// authorization flow (an upfront payment, already settled before the
/// handler runs) the value is removed and ignored. The amount is in atomic
/// units only; string price forms are not involved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettleAmount(pub Amount);

/// `PAYMENT-SIGNATURE`.
pub(crate) const PAYMENT_SIGNATURE: HeaderName = HeaderName::from_static("payment-signature");
/// `PAYMENT-REQUIRED`.
pub(crate) const PAYMENT_REQUIRED: HeaderName = HeaderName::from_static("payment-required");
/// `PAYMENT-RESPONSE`.
pub(crate) const PAYMENT_RESPONSE: HeaderName = HeaderName::from_static("payment-response");
/// `Access-Control-Expose-Headers`.
pub(crate) const EXPOSE: HeaderName = HeaderName::from_static("access-control-expose-headers");

/// Headers a product CORS layer must allow for a paid JSON request.
pub const ALLOW_HEADERS: [HeaderName; 2] = [PAYMENT_SIGNATURE, CONTENT_TYPE];
/// Headers a product CORS layer should expose from x402 responses.
pub const EXPOSE_HEADERS: [HeaderName; 2] = [PAYMENT_REQUIRED, PAYMENT_RESPONSE];

#[derive(Clone, Debug, PartialEq, Eq)]
struct Binding {
    route: String,
    streaming: bool,
}

/// Exact HTTP route bindings of priced resources.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Routes {
    exact: BTreeMap<(Method, String), Binding>,
}

impl Routes {
    /// An empty route table.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Binds `path` under `method` to a buffered resource-server route.
    #[must_use]
    pub fn route(
        mut self,
        method: Method,
        path: impl Into<String>,
        route: impl Into<String>,
    ) -> Self {
        self.exact.insert(
            (method, path.into()),
            Binding {
                route: route.into(),
                streaming: false,
            },
        );
        self
    }

    /// Binds `path` to an upfront route whose response streams unbuffered.
    #[must_use]
    pub fn streaming_route(
        mut self,
        method: Method,
        path: impl Into<String>,
        route: impl Into<String>,
    ) -> Self {
        self.exact.insert(
            (method, path.into()),
            Binding {
                route: route.into(),
                streaming: true,
            },
        );
        self
    }

    fn lookup(&self, method: &Method, path: &str) -> Option<&Binding> {
        let lookup_method = if method == Method::HEAD {
            Method::GET
        } else {
            method.clone()
        };
        self.exact.get(&(lookup_method, path.to_owned()))
    }
}

/// Seller-layer limits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LayerConfig {
    /// Most bytes of an inner response buffered before settlement. When an
    /// upfront payment is already settled, exceeding this bound answers 500
    /// with the `PAYMENT-RESPONSE` receipt rather than hiding the proof of payment.
    pub max_buffered_body: usize,
}

impl Default for LayerConfig {
    fn default() -> Self {
        Self {
            max_buffered_body: 8 * 1024 * 1024,
        }
    }
}

/// A tower layer pricing exact routes.
///
/// For compatibility with common HTTP clients, keep the base64-encoded
/// `PAYMENT-REQUIRED` value at or below 8,190 bytes on typical routes.
/// Keep the combined size of all response header names and values below
/// 16,384 bytes, including `Cache-Control`, CORS headers and cookies.
/// Route extensions count toward both budgets. Outer middleware can add
/// headers after this layer builds the 402, so the application owns the
/// final budget. The layer preserves the challenge's offers and extensions
/// without enforcing these recommendations.
#[derive(Clone, Debug)]
pub struct PaymentLayer {
    server: Arc<ResourceServer>,
    routes: Routes,
    config: LayerConfig,
}

impl PaymentLayer {
    /// Creates the layer.
    #[must_use]
    pub const fn new(server: Arc<ResourceServer>, routes: Routes, config: LayerConfig) -> Self {
        Self {
            server,
            routes,
            config,
        }
    }
}

impl<S> Layer<S> for PaymentLayer {
    type Service = PaymentService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        PaymentService {
            inner,
            server: Arc::clone(&self.server),
            routes: self.routes.clone(),
            config: self.config,
        }
    }
}

/// The service produced by [`PaymentLayer`].
#[derive(Clone, Debug)]
pub struct PaymentService<S> {
    inner: S,
    server: Arc<ResourceServer>,
    routes: Routes,
    config: LayerConfig,
}

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

impl<S, B, RB> Service<Request<B>> for PaymentService<S>
where
    S: Service<Request<B>, Response = Response<RB>> + Clone + Send + 'static,
    S::Future: Send + 'static,
    S::Error: Send + 'static,
    B: Send + 'static,
    RB: Body<Data = Bytes> + Send + 'static,
    RB::Error: Error + Send + Sync + 'static,
{
    type Response = Response<ResponseBody>;
    type Error = S::Error;
    type Future = BoxFuture<'static, Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: Request<B>) -> Self::Future {
        let mut inner = self.inner.clone();
        std::mem::swap(&mut self.inner, &mut inner);
        let server = Arc::clone(&self.server);
        let routes = self.routes.clone();
        let config = self.config;
        Box::pin(async move { handle(&mut inner, server, routes, config, request).await })
    }
}

fn never_error(never: Infallible) -> BoxError {
    match never {}
}

fn erase_error<E>(error: E) -> BoxError
where
    E: Error + Send + Sync + 'static,
{
    Box::new(error)
}

async fn call_inner_raw<S, B, RB>(
    inner: &mut S,
    request: Request<B>,
) -> Result<Response<RB>, S::Error>
where
    S: Service<Request<B>, Response = Response<RB>>,
{
    inner.call(request).await
}

fn box_response<RB>(response: Response<RB>) -> Response<ResponseBody>
where
    RB: Body<Data = Bytes> + Send + 'static,
    RB::Error: Error + Send + Sync + 'static,
{
    response.map(|body| body.map_err(erase_error).boxed_unsync())
}

async fn call_inner<S, B, RB>(
    inner: &mut S,
    request: Request<B>,
) -> Result<Response<ResponseBody>, S::Error>
where
    S: Service<Request<B>, Response = Response<RB>>,
    RB: Body<Data = Bytes> + Send + 'static,
    RB::Error: Error + Send + Sync + 'static,
{
    call_inner_raw(inner, request).await.map(box_response)
}

async fn handle<S, B, RB>(
    inner: &mut S,
    server: Arc<ResourceServer>,
    routes: Routes,
    config: LayerConfig,
    request: Request<B>,
) -> Result<Response<ResponseBody>, S::Error>
where
    S: Service<Request<B>, Response = Response<RB>>,
    RB: Body<Data = Bytes> + Send + 'static,
    RB::Error: Error + Send + Sync + 'static,
{
    let method = request.method().clone();
    if method == Method::OPTIONS {
        return call_inner(inner, request).await;
    }
    let path = request.uri().path().to_owned();
    let Some(binding) = routes.lookup(&method, &path).cloned() else {
        return call_inner(inner, request).await;
    };

    let presented = if method == Method::HEAD {
        Presented::Missing
    } else {
        presented(request.headers())
    };
    let begin = server.begin(&binding.route, presented).await;
    match begin {
        Begin::Required(required) => Ok(required_response(
            &required,
            StatusCode::PAYMENT_REQUIRED,
            None,
        )),
        Begin::Malformed(required) => {
            Ok(required_response(&required, StatusCode::BAD_REQUEST, None))
        }
        Begin::Refused {
            required,
            code,
            settlement,
        } => {
            let status = if code == ErrorCode::Permit2AllowanceRequired.as_str() {
                StatusCode::PRECONDITION_FAILED
            } else {
                StatusCode::PAYMENT_REQUIRED
            };
            Ok(required_response(&required, status, settlement.as_ref()))
        }
        Begin::Fault(_) | Begin::UnknownRoute => {
            Ok(empty_response(StatusCode::INTERNAL_SERVER_ERROR))
        }
        Begin::Authorized(authorized) => {
            let mut response = match call_inner_raw(inner, request).await {
                Ok(response) => response,
                Err(error) => return Err(error),
            };
            let settle_amount = response
                .extensions_mut()
                .remove::<SettleAmount>()
                .map(|amount| amount.0);
            if response.status().is_client_error() || response.status().is_server_error() {
                authorized.abandon();
                return Ok(touched(box_response(response)));
            }
            let (parts, body) = response.into_parts();
            let Some(bytes) = buffer_body(body, config.max_buffered_body).await else {
                authorized.abandon();
                return Ok(empty_response(StatusCode::INTERNAL_SERVER_ERROR));
            };
            let Ok(settlement) = authorized.settle(settle_amount).await else {
                return Ok(empty_response(StatusCode::INTERNAL_SERVER_ERROR));
            };
            match settlement {
                Settlement::Settled(receipt) => Ok(paid_response(parts, bytes, &receipt)),
                Settlement::Refused(settlement) | Settlement::Pending(settlement) => {
                    let status = if settlement.error_reason.as_deref()
                        == Some(ErrorCode::Permit2AllowanceRequired.as_str())
                    {
                        StatusCode::PRECONDITION_FAILED
                    } else {
                        StatusCode::PAYMENT_REQUIRED
                    };
                    Ok(settlement_response(status, &settlement))
                }
                Settlement::Fault(_) => Ok(empty_response(StatusCode::INTERNAL_SERVER_ERROR)),
            }
        }
        Begin::Settled(settled) => {
            let receipt = settled.receipt().clone();
            let mut response = match call_inner_raw(inner, request).await {
                Ok(response) => response,
                Err(error) => return Err(error),
            };
            let _ignored_settle_amount = response.extensions_mut().remove::<SettleAmount>();
            let (parts, body) = response.into_parts();
            if binding.streaming {
                let mut streaming_response = Response::from_parts(parts, body);
                decorate_paid(streaming_response.headers_mut(), &receipt);
                Ok(touched(box_response(streaming_response)))
            } else {
                let Some(bytes) = buffer_body(body, config.max_buffered_body).await else {
                    return Ok(error_response_with_receipt(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        &receipt,
                    ));
                };
                Ok(paid_response(parts, bytes, &receipt))
            }
        }
    }
}

fn presented(headers: &HeaderMap) -> Presented {
    let mut values = headers.get_all(PAYMENT_SIGNATURE).iter();
    let Some(value) = values.next() else {
        return Presented::Missing;
    };
    if values.next().is_some() {
        return Presented::Malformed(ErrorCode::InvalidPayload);
    }
    let bytes = value.as_bytes();
    if bytes.len() > MAX_HEADER_BYTES || !bytes.iter().all(|byte| (0x21..=0x7e).contains(byte)) {
        return Presented::Malformed(ErrorCode::InvalidPayload);
    }
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Presented::Malformed(ErrorCode::InvalidPayload);
    };
    match header::decode::<PaymentPayload>(text) {
        Ok(payload) => Presented::Payload(payload),
        Err(error) => Presented::Malformed(error.code()),
    }
}

async fn buffer_body<RB>(body: RB, max: usize) -> Option<Bytes>
where
    RB: Body<Data = Bytes>,
    RB::Error: Error + Send + Sync + 'static,
{
    Limited::new(body, max)
        .collect()
        .await
        .ok()
        .map(http_body_util::Collected::to_bytes)
}

fn full_body(bytes: Bytes) -> ResponseBody {
    Full::new(bytes).map_err(never_error).boxed_unsync()
}

fn empty_response(status: StatusCode) -> Response<ResponseBody> {
    let mut response = Response::new(full_body(Bytes::new()));
    *response.status_mut() = status;
    touch_headers(response.headers_mut());
    response
}

fn required_response(
    required: &PaymentRequired,
    status: StatusCode,
    settlement: Option<&SettleResponse>,
) -> Response<ResponseBody> {
    let mut response = Response::new(full_body(Bytes::from_static(b"{}")));
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Ok(encoded) = header::encode(required)
        && let Ok(value) = HeaderValue::from_str(&encoded)
    {
        headers.insert(PAYMENT_REQUIRED, value);
    }
    if let Some(settlement) = settlement
        && let Ok(encoded) = header::encode(settlement)
        && let Ok(value) = HeaderValue::from_str(&encoded)
    {
        headers.insert(PAYMENT_RESPONSE, value);
    }
    touch_headers(headers);
    response
}

fn error_response_with_receipt(
    status: StatusCode,
    receipt: &SettleResponse,
) -> Response<ResponseBody> {
    let mut response = empty_response(status);
    if let Ok(encoded) = header::encode(receipt)
        && let Ok(value) = HeaderValue::from_str(&encoded)
    {
        response.headers_mut().insert(PAYMENT_RESPONSE, value);
    }
    response
}

fn settlement_response(status: StatusCode, settlement: &SettleResponse) -> Response<ResponseBody> {
    let mut response = Response::new(full_body(Bytes::from_static(b"{}")));
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Ok(encoded) = header::encode(settlement)
        && let Ok(value) = HeaderValue::from_str(&encoded)
    {
        headers.insert(PAYMENT_RESPONSE, value);
    }
    touch_headers(headers);
    response
}

fn paid_response(
    parts: http::response::Parts,
    bytes: Bytes,
    receipt: &SettleResponse,
) -> Response<ResponseBody> {
    let mut response = Response::from_parts(parts, full_body(bytes));
    decorate_paid(response.headers_mut(), receipt);
    touched(response)
}

fn decorate_paid(headers: &mut HeaderMap, receipt: &SettleResponse) {
    if let Ok(encoded) = header::encode(receipt)
        && let Ok(value) = HeaderValue::from_str(&encoded)
    {
        headers.insert(PAYMENT_RESPONSE, value);
    }
    merge_cache_private(headers);
}

fn touched(mut response: Response<ResponseBody>) -> Response<ResponseBody> {
    touch_headers(response.headers_mut());
    response
}

fn touch_headers(headers: &mut HeaderMap) {
    merge_expose(headers);
}

fn values_csv(headers: &HeaderMap, name: &HeaderName) -> Vec<String> {
    headers
        .get_all(name)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
        .collect()
}

fn merge_expose(headers: &mut HeaderMap) {
    let mut items: Vec<String> = values_csv(headers, &EXPOSE)
        .into_iter()
        .filter(|item| item != "*")
        .collect();
    for required in EXPOSE_HEADERS {
        let required = required.as_str();
        if !items.iter().any(|item| item.eq_ignore_ascii_case(required)) {
            items.push(required.to_owned());
        }
    }
    if let Ok(value) = HeaderValue::from_str(&items.join(", ")) {
        headers.insert(EXPOSE, value);
    }
}

fn merge_cache_private(headers: &mut HeaderMap) {
    let mut items = values_csv(headers, &CACHE_CONTROL);
    if items.is_empty() {
        headers.insert(CACHE_CONTROL, HeaderValue::from_static("private"));
        return;
    }
    if !items
        .iter()
        .any(|item| item.eq_ignore_ascii_case("private"))
    {
        items.push("private".to_owned());
    }
    if let Ok(value) = HeaderValue::from_str(&items.join(", ")) {
        headers.insert(CACHE_CONTROL, value);
    }
}

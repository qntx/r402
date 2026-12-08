//! `r402-transport` — the redacting HTTP transport seam used by r402 RPC clients.
//!
//! The crate defines one outbound HTTP exchange and a minimal transport trait.
//! Errors classify only what the caller needs for correctness — connection
//! before any request byte was sent, timeout, an over-large response, or any
//! other failure — and never carry endpoint text, request bodies or response
//! bodies. The optional `reqwest` feature provides the hardened native
//! implementation used by the mechanism RPC clients: HTTP/1.1 only, all
//! proxies disabled and a deadline for the whole exchange.
#![forbid(unsafe_code)]
#![cfg_attr(
    test,
    allow(
        unused_crate_dependencies,
        clippy::panic,
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::missing_assert_message,
        clippy::too_many_lines,
        clippy::excessive_nesting,
        clippy::disallowed_methods,
        clippy::shadow_unrelated,
        clippy::assert_is_empty,
        reason = "unit tests use concise panic-driven fixtures and blocking socket stubs"
    )
)]

use std::time::Duration;

use r402_core::BoxFuture;
pub use url::Url;

/// A redacted HTTP(S) endpoint. Display and Debug show only `scheme://host[:port]`.
#[derive(Clone)]
pub struct Endpoint {
    url: Url,
    shown: String,
}

impl Endpoint {
    /// Parses an absolute HTTP(S) endpoint with a host. The input is never echoed.
    ///
    /// # Errors
    /// Returns [`EndpointError`] when the URL is not absolute HTTP(S) with a host.
    pub fn parse(text: &str) -> Result<Self, EndpointError> {
        let url: Url = text.parse().map_err(|_| EndpointError)?;
        if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
            return Err(EndpointError);
        }
        let mut shown = format!("{}://{}", url.scheme(), url.host_str().unwrap_or_default());
        if let Some(port) = url.port() {
            shown.push(':');
            shown.push_str(&port.to_string());
        }
        Ok(Self { url, shown })
    }

    /// The parsed endpoint URL passed to transports.
    #[must_use]
    pub const fn url(&self) -> &Url {
        &self.url
    }
}

impl std::fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.shown)
    }
}

impl std::fmt::Display for Endpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.shown)
    }
}

/// Invalid endpoint URL.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("invalid endpoint URL")]
pub struct EndpointError;

/// One outbound HTTP exchange.
///
/// Debug shows the redacted origin, method, header names, timeout and response
/// limit — never path, query, body or header values.
#[derive(Clone, Copy)]
pub struct Request<'a> {
    /// Endpoint URL.
    pub url: &'a Url,
    /// `Some(body)`: POST with `Content-Type: application/json` and this body; `None`: GET without a body.
    pub json_body: Option<&'a [u8]>,
    /// Additional request headers (ASCII header name, visible-ASCII value; HTTP matches names case-insensitively).
    pub headers: &'a [(&'static str, &'a str)],
    /// Deadline for the whole exchange, including reading the body.
    pub timeout: Duration,
    /// Largest accepted response body; larger is [`TransportErrorKind::TooLarge`].
    pub max_response_bytes: usize,
}

impl std::fmt::Debug for Request<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut shown = format!(
            "{}://{}",
            self.url.scheme(),
            self.url.host_str().unwrap_or_default()
        );
        if let Some(port) = self.url.port() {
            shown.push(':');
            shown.push_str(&port.to_string());
        }
        let names = self
            .headers
            .iter()
            .map(|(name, _)| *name)
            .collect::<Vec<_>>();
        f.debug_struct("Request")
            .field("endpoint", &shown)
            .field(
                "method",
                &if self.json_body.is_some() {
                    "POST"
                } else {
                    "GET"
                },
            )
            .field("header_names", &names)
            .field("timeout", &self.timeout)
            .field("max_response_bytes", &self.max_response_bytes)
            .finish()
    }
}

/// A complete response of any status. Debug shows status and body length only.
pub struct Response {
    /// HTTP status code.
    pub status: u16,
    /// Complete response body.
    pub body: Vec<u8>,
}

impl std::fmt::Debug for Response {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Response")
            .field("status", &self.status)
            .field("body_len", &self.body.len())
            .finish()
    }
}

/// Why an exchange produced no complete response.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransportErrorKind {
    /// The connection was never established: no request byte was sent.
    Connect,
    /// The deadline elapsed (the request may have been sent).
    Timeout,
    /// The response body exceeded `max_response_bytes`.
    TooLarge,
    /// Any other failure (the request may have been sent).
    Other,
}

impl std::fmt::Display for TransportErrorKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Connect => "HTTP connection failed before the request was sent",
            Self::Timeout => "HTTP exchange timed out",
            Self::TooLarge => "HTTP response exceeded the size limit",
            Self::Other => "HTTP exchange failed",
        })
    }
}

/// A failed exchange. `status` is present only when the response head was received.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{kind}")]
pub struct TransportError {
    kind: TransportErrorKind,
    status: Option<u16>,
}

impl TransportError {
    /// A failure of `kind` with no received response head.
    #[must_use]
    pub const fn new(kind: TransportErrorKind) -> Self {
        Self { kind, status: None }
    }

    /// Records that the response head was received with `status`.
    #[must_use]
    pub const fn with_status(self, status: u16) -> Self {
        Self {
            kind: self.kind,
            status: Some(status),
        }
    }

    /// The failure classification.
    #[must_use]
    pub const fn kind(self) -> TransportErrorKind {
        self.kind
    }

    /// The response status when the head was received.
    #[must_use]
    pub const fn status(self) -> Option<u16> {
        self.status
    }
}

/// The HTTP transport seam.
///
/// Implementations perform exactly one exchange and never retry. Redirect
/// policy is implementation-defined; the native reqwest implementation uses
/// reqwest's default policy. Errors use the four [`TransportErrorKind`] values
/// and carry a status only when the response head was received. Returned
/// futures are `Send`. Neither errors nor diagnostics may contain the URL,
/// credentials, request body, header values or response body.
pub trait HttpTransport: Send + Sync {
    /// Sends one request and returns its complete response.
    fn send<'a>(&'a self, request: Request<'a>) -> BoxFuture<'a, Result<Response, TransportError>>;
}

/// The hardened native [`HttpTransport`] implementation.
#[cfg(feature = "reqwest")]
pub struct ReqwestTransport {
    client: reqwest::Client,
}

#[cfg(feature = "reqwest")]
impl std::fmt::Debug for ReqwestTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReqwestTransport").finish_non_exhaustive()
    }
}

#[cfg(feature = "reqwest")]
impl ReqwestTransport {
    /// The hardened RPC client: HTTP/1.1 only, every proxy disabled (system and environment).
    ///
    /// # Errors
    /// Returns [`BuildError`] when reqwest cannot construct the client.
    pub fn new() -> Result<Self, BuildError> {
        let client = reqwest::Client::builder()
            .http1_only()
            .no_proxy()
            .build()
            .map_err(|_| BuildError)?;
        Ok(Self { client })
    }

    /// An embedder-built client used as is.
    #[must_use]
    pub const fn with_client(client: reqwest::Client) -> Self {
        Self { client }
    }
}

#[cfg(feature = "reqwest")]
fn classify(error: &reqwest::Error) -> TransportError {
    if error.is_connect() {
        TransportError::new(TransportErrorKind::Connect)
    } else if error.is_timeout() {
        TransportError::new(TransportErrorKind::Timeout)
    } else {
        TransportError::new(TransportErrorKind::Other)
    }
}

#[cfg(feature = "reqwest")]
async fn read_body(
    mut response: reqwest::Response,
    max_response_bytes: usize,
) -> Result<(u16, Vec<u8>), TransportError> {
    let status = response.status().as_u16();
    if response
        .content_length()
        .is_some_and(|length| length > u64::try_from(max_response_bytes).unwrap_or(u64::MAX))
    {
        return Err(TransportError::new(TransportErrorKind::TooLarge).with_status(status));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| classify(&error).with_status(status))?
    {
        if body.len().saturating_add(chunk.len()) > max_response_bytes {
            return Err(TransportError::new(TransportErrorKind::TooLarge).with_status(status));
        }
        body.extend_from_slice(&chunk);
    }
    Ok((status, body))
}

#[cfg(feature = "reqwest")]
impl HttpTransport for ReqwestTransport {
    fn send<'a>(&'a self, request: Request<'a>) -> BoxFuture<'a, Result<Response, TransportError>> {
        Box::pin(async move {
            let method = if request.json_body.is_some() {
                reqwest::Method::POST
            } else {
                reqwest::Method::GET
            };
            let mut builder = self
                .client
                .request(method, request.url.clone())
                .timeout(request.timeout);
            for (name, value) in request.headers {
                builder = builder.header(*name, *value);
            }
            if let Some(body) = request.json_body {
                builder = builder
                    .header(reqwest::header::CONTENT_TYPE, "application/json")
                    .body(body.to_vec());
            }
            let response = builder.send().await.map_err(|error| classify(&error))?;
            let (status, body) = read_body(response, request.max_response_bytes).await?;
            Ok(Response { status, body })
        })
    }
}

/// The HTTP client could not be built.
#[cfg(feature = "reqwest")]
#[derive(Clone, Copy, Debug, thiserror::Error)]
#[error("cannot build the HTTP client")]
pub struct BuildError;

#[cfg(test)]
mod tests {
    #[cfg(feature = "reqwest")]
    mod reqwest_transport {
        use std::future::Future;
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::{TcpListener, TcpStream};
        use std::sync::{Arc, Mutex};
        use std::thread;

        use crate::*;

        fn run<F: Future>(future: F) -> F::Output {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime")
                .block_on(future)
        }

        struct Captured {
            head: String,
            body: Vec<u8>,
        }

        struct Stub {
            port: u16,
            captured: Arc<Mutex<Vec<Captured>>>,
        }

        impl Stub {
            fn start(response: &'static [u8]) -> Self {
                Self::start_many(vec![response])
            }

            fn start_many(responses: Vec<&'static [u8]>) -> Self {
                let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
                let port = listener.local_addr().expect("addr").port();
                let captured = Arc::new(Mutex::new(Vec::new()));
                let thread_captured = Arc::clone(&captured);
                thread::spawn(move || {
                    for stream in listener.incoming() {
                        let Ok(stream) = stream else { continue };
                        let index = thread_captured.lock().expect("captured").len();
                        let Some(response) = responses
                            .get(index)
                            .copied()
                            .or_else(|| responses.last().copied())
                        else {
                            continue;
                        };
                        handle(stream, response, &thread_captured);
                    }
                });
                Self { port, captured }
            }

            fn captured(&self) -> Vec<(String, Vec<u8>)> {
                self.captured
                    .lock()
                    .expect("captured")
                    .iter()
                    .map(|capture| (capture.head.clone(), capture.body.clone()))
                    .collect()
            }
        }

        fn handle(stream: TcpStream, response: &[u8], captured: &Mutex<Vec<Captured>>) {
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut head = String::new();
            let mut content_length = 0usize;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).expect("read") == 0 {
                    return;
                }
                if line == "\r\n" {
                    break;
                }
                head.push_str(&line);
                if let Some((name, value)) = line.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    content_length = value.trim().parse().expect("length");
                }
            }
            let mut body = vec![0; content_length];
            reader.read_exact(&mut body).expect("body");
            captured
                .lock()
                .expect("captured")
                .push(Captured { head, body });
            let mut stream = stream;
            stream.write_all(response).expect("write");
        }

        fn endpoint(stub: &Stub) -> Endpoint {
            Endpoint::parse(&format!("http://127.0.0.1:{}/hidden?key=secret", stub.port))
                .expect("endpoint")
        }

        const fn request<'a>(endpoint: &'a Endpoint, body: Option<&'a [u8]>) -> Request<'a> {
            Request {
                url: endpoint.url(),
                json_body: body,
                headers: &[],
                timeout: Duration::from_secs(2),
                max_response_bytes: 1024,
            }
        }

        #[test]
        fn refused_port_is_connect_without_status() {
            let endpoint = Endpoint::parse("http://127.0.0.1:0").expect("endpoint");
            let transport = ReqwestTransport::new().expect("transport");
            let error = run(transport.send(request(&endpoint, Some(b"{}")))).expect_err("refused");
            assert_eq!(error.kind(), TransportErrorKind::Connect);
            assert_eq!(error.status(), None);
        }

        #[test]
        fn slow_stub_is_timeout() {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
            let port = listener.local_addr().expect("addr").port();
            thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(stream) = stream else { continue };
                    thread::sleep(Duration::from_secs(3));
                    drop(stream);
                }
            });
            let endpoint = Endpoint::parse(&format!("http://127.0.0.1:{port}")).expect("endpoint");
            let transport = ReqwestTransport::new().expect("transport");
            let mut req = request(&endpoint, Some(b"{}"));
            req.timeout = Duration::from_millis(100);
            let error = run(transport.send(req)).expect_err("timeout");
            assert_eq!(error.kind(), TransportErrorKind::Timeout);
        }

        #[test]
        fn error_status_with_body_is_a_complete_response() {
            let response =
                "HTTP/1.1 500 error\r\nContent-Length: 4\r\nConnection: close\r\n\r\noops";
            let stub = Stub::start(response.as_bytes());
            let endpoint = endpoint(&stub);
            let transport = ReqwestTransport::new().expect("transport");
            let response = run(transport.send(request(&endpoint, Some(b"{}")))).expect("response");
            assert_eq!(response.status, 500);
            assert_eq!(response.body, b"oops");
        }

        #[test]
        fn content_length_over_limit_is_too_large_with_status() {
            let response = "HTTP/1.1 200 OK\r\nContent-Length: 20\r\nConnection: close\r\n\r\n01234567890123456789";
            let stub = Stub::start(response.as_bytes());
            let endpoint = endpoint(&stub);
            let transport = ReqwestTransport::new().expect("transport");
            let mut req = request(&endpoint, Some(b"{}"));
            req.max_response_bytes = 5;
            let error = run(transport.send(req)).expect_err("too large");
            assert_eq!(error.kind(), TransportErrorKind::TooLarge);
            assert_eq!(error.status(), Some(200));
        }

        #[test]
        fn chunked_body_over_limit_is_too_large_with_status() {
            let response = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n4\r\n1234\r\n4\r\n5678\r\n0\r\n\r\n";
            let stub = Stub::start(response.as_bytes());
            let endpoint = endpoint(&stub);
            let transport = ReqwestTransport::new().expect("transport");
            let mut req = request(&endpoint, Some(b"{}"));
            req.max_response_bytes = 5;
            let error = run(transport.send(req)).expect_err("too large");
            assert_eq!(error.kind(), TransportErrorKind::TooLarge);
            assert_eq!(error.status(), Some(200));
        }

        #[test]
        fn post_carries_json_body_content_type_and_extra_headers() {
            let stub =
                Stub::start(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}");
            let endpoint = endpoint(&stub);
            let transport = ReqwestTransport::new().expect("transport");
            let mut req = request(&endpoint, Some(br#"{"a":1}"#));
            req.headers = &[("x-test", "secret-header")];
            run(transport.send(req)).expect("response");
            let (head, body) = stub.captured().pop().expect("captured");
            assert!(head.starts_with("POST /hidden?key=secret HTTP/1.1"));
            assert!(
                head.to_ascii_lowercase()
                    .contains("content-type: application/json")
            );
            assert!(head.to_ascii_lowercase().contains("x-test: secret-header"));
            assert_eq!(body, br#"{"a":1}"#);
        }

        #[test]
        fn no_json_body_sends_get_without_body() {
            let stub =
                Stub::start(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}");
            let endpoint = endpoint(&stub);
            let transport = ReqwestTransport::new().expect("transport");
            run(transport.send(request(&endpoint, None))).expect("response");
            let (head, body) = stub.captured().pop().expect("captured");
            assert!(head.starts_with("GET /hidden?key=secret HTTP/1.1"));
            assert!(body.is_empty());
        }

        #[test]
        fn debug_output_never_contains_secret_url_parts_or_bodies() {
            let endpoint = Endpoint::parse(
                "https://user:pass@example.com:8443/hidden/path?api-key=secret#fragment",
            )
            .expect("endpoint");
            let request = Request {
                url: endpoint.url(),
                json_body: Some(b"secret request body"),
                headers: &[("x-secret", "secret header value")],
                timeout: Duration::from_secs(1),
                max_response_bytes: 4,
            };
            let response = Response {
                status: 200,
                body: b"secret response body".to_vec(),
            };
            let error = TransportError::new(TransportErrorKind::Other).with_status(500);
            for rendered in [
                format!("{endpoint:?}"),
                format!("{endpoint}"),
                format!("{request:?}"),
                format!("{response:?}"),
                format!("{error:?}"),
                error.to_string(),
            ] {
                for secret in [
                    "user",
                    "pass",
                    "hidden",
                    "api-key=secret",
                    "secret request body",
                    "secret response body",
                    "secret header value",
                ] {
                    assert!(!rendered.contains(secret), "{rendered} contains {secret}");
                }
            }
            assert!(format!("{request:?}").contains("x-secret"));
        }

        #[test]
        fn invalid_endpoints_do_not_echo_input() {
            let error = Endpoint::parse("not a secret-token url").expect_err("invalid");
            assert_eq!(error.to_string(), "invalid endpoint URL");
        }
    }
}

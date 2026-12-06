//! The remote facilitator port.

use std::error::Error;
use std::fmt;
use std::time::Duration;

use r402_core::BoxFuture;
use r402_core::error::{Fault, FaultKind};
use r402_core::limits::MAX_JSON_BYTES;
use r402_core::settlement::ClaimantKey;
use r402_core::wire::{PaymentRequest, SettleResponse, SupportedResponse, VerifyResponse};
use r402_server::FacilitatorPort;

/// Remote facilitator timing and retry policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RemoteConfig {
    /// `/verify` total timeout.
    pub verify_timeout: Duration,
    /// `/settle` total timeout.
    pub settle_timeout: Duration,
    /// `/supported` total timeout.
    pub supported_timeout: Duration,
    /// Retries after the first attempt.
    pub retries: usize,
    /// Delay between attempts.
    pub retry_delay: Duration,
}

impl Default for RemoteConfig {
    fn default() -> Self {
        Self {
            verify_timeout: Duration::from_secs(15),
            settle_timeout: Duration::from_secs(45),
            supported_timeout: Duration::from_secs(10),
            retries: 2,
            retry_delay: Duration::from_millis(250),
        }
    }
}

/// Why a remote facilitator client cannot be constructed.
#[derive(Debug)]
pub enum RemoteError {
    /// The HTTP client could not be built.
    Http(reqwest::Error),
}

impl fmt::Display for RemoteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Http(error) => write!(f, "HTTP client construction failed: {error}"),
        }
    }
}

impl Error for RemoteError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Http(error) => Some(error),
        }
    }
}

#[derive(Clone, Copy)]
enum Endpoint {
    Verify,
    Settle,
    Supported,
}

/// A `FacilitatorPort` calling a remote x402 facilitator over HTTP.
pub struct RemoteFacilitator {
    client: reqwest::Client,
    base_url: reqwest::Url,
    config: RemoteConfig,
}

impl fmt::Debug for RemoteFacilitator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteFacilitator")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl RemoteFacilitator {
    /// Builds a client using reqwest's rustls platform verification.
    ///
    /// # Errors
    ///
    /// [`RemoteError`] when HTTP client construction fails.
    pub fn new(base_url: reqwest::Url, config: RemoteConfig) -> Result<Self, RemoteError> {
        let client = reqwest::Client::builder()
            .build()
            .map_err(RemoteError::Http)?;
        Ok(Self::with_client(base_url, client, config))
    }

    /// Uses a caller-provided reqwest client.
    ///
    /// A base path without a trailing slash is treated as a directory, so
    /// `https://host/facilitator` and `https://host/facilitator/` both
    /// address endpoints below `/facilitator/`.
    #[must_use]
    pub fn with_client(
        base_url: reqwest::Url,
        client: reqwest::Client,
        config: RemoteConfig,
    ) -> Self {
        Self {
            client,
            base_url: normalize_base(base_url),
            config,
        }
    }

    fn url(&self, endpoint: Endpoint) -> Option<reqwest::Url> {
        let path = match endpoint {
            Endpoint::Verify => "verify",
            Endpoint::Settle => "settle",
            Endpoint::Supported => "supported",
        };
        self.base_url.join(path).ok()
    }

    async fn post<T>(
        &self,
        endpoint: Endpoint,
        timeout: Duration,
        request: &PaymentRequest,
        claimant: Option<&ClaimantKey>,
    ) -> Result<T, Fault>
    where
        T: r402_core::wire::Message,
    {
        let Some(url) = self.url(endpoint) else {
            return Err(Fault::bare(FaultKind::Network));
        };
        let mut attempt = 0;
        loop {
            let outcome = self
                .attempt::<T>(endpoint, url.clone(), timeout, Some(request), claimant)
                .await;
            let retryable = outcome.retryable;
            let result = outcome.result;
            if retryable && attempt < self.config.retries {
                attempt += 1;
                tokio::time::sleep(self.config.retry_delay).await;
                continue;
            }
            return result;
        }
    }

    async fn get<T>(&self, endpoint: Endpoint, timeout: Duration) -> Result<T, Fault>
    where
        T: r402_core::wire::Message,
    {
        let Some(url) = self.url(endpoint) else {
            return Err(Fault::bare(FaultKind::Network));
        };
        let mut attempt = 0;
        loop {
            let outcome = self
                .attempt::<T>(endpoint, url.clone(), timeout, None, None)
                .await;
            let retryable = outcome.retryable;
            let result = outcome.result;
            if retryable && attempt < self.config.retries {
                attempt += 1;
                tokio::time::sleep(self.config.retry_delay).await;
                continue;
            }
            return result;
        }
    }

    async fn attempt<T>(
        &self,
        endpoint: Endpoint,
        url: reqwest::Url,
        timeout: Duration,
        body: Option<&PaymentRequest>,
        claimant: Option<&ClaimantKey>,
    ) -> Attempt<T>
    where
        T: r402_core::wire::Message,
    {
        let method = if body.is_some() {
            reqwest::Method::POST
        } else {
            reqwest::Method::GET
        };
        let mut builder = self.client.request(method, url).timeout(timeout);
        if let Some(body) = body {
            builder = builder.json(body);
        }
        if let Some(claimant) = claimant {
            builder = builder.header(ClaimantKey::HEADER, claimant.as_str());
        }
        let response = match builder.send().await {
            Ok(response) => response,
            Err(error) => {
                let transport_retry = match endpoint {
                    Endpoint::Settle => error.is_connect(),
                    Endpoint::Verify | Endpoint::Supported => {
                        error.is_connect() || error.is_timeout()
                    }
                };
                let kind = if error.is_timeout() {
                    FaultKind::Timeout
                } else {
                    FaultKind::Network
                };
                return Attempt {
                    retryable: transport_retry,
                    result: Err(Fault::new(kind, error.without_url())),
                };
            }
        };
        let status = response.status();
        if status != reqwest::StatusCode::OK && status != reqwest::StatusCode::BAD_REQUEST {
            let retryable = match endpoint {
                Endpoint::Settle => status == reqwest::StatusCode::SERVICE_UNAVAILABLE,
                Endpoint::Verify | Endpoint::Supported => {
                    status == reqwest::StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
                }
            };
            return Attempt {
                retryable,
                result: Err(Fault::new(
                    FaultKind::Network,
                    "unexpected facilitator status",
                )),
            };
        }
        match read_capped(response).await {
            Ok(bytes) => T::from_json(&bytes).map_or_else(
                |_| Attempt {
                    retryable: false,
                    result: Err(Fault::new(
                        FaultKind::Network,
                        "facilitator response did not decode",
                    )),
                },
                |decoded| Attempt {
                    retryable: false,
                    result: Ok(decoded),
                },
            ),
            Err(fault) => Attempt {
                retryable: false,
                result: Err(fault),
            },
        }
    }
}

fn normalize_base(mut url: reqwest::Url) -> reqwest::Url {
    if !url.path().ends_with('/') {
        let mut path = url.path().to_owned();
        path.push('/');
        url.set_path(&path);
    }
    url
}

struct Attempt<T> {
    retryable: bool,
    result: Result<T, Fault>,
}

async fn read_capped(mut response: reqwest::Response) -> Result<Vec<u8>, Fault> {
    if response
        .content_length()
        .is_some_and(|len| len > MAX_JSON_BYTES as u64)
    {
        return Err(Fault::new(FaultKind::Network, "facilitator body too large"));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| Fault::new(FaultKind::Network, error.without_url()))?
    {
        if bytes.len().saturating_add(chunk.len()) > MAX_JSON_BYTES {
            return Err(Fault::new(FaultKind::Network, "facilitator body too large"));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

impl FacilitatorPort for RemoteFacilitator {
    fn verify<'a>(
        &'a self,
        request: &'a PaymentRequest,
    ) -> BoxFuture<'a, Result<VerifyResponse, Fault>> {
        Box::pin(self.post(Endpoint::Verify, self.config.verify_timeout, request, None))
    }

    fn settle<'a>(
        &'a self,
        request: &'a PaymentRequest,
        claimant: &'a ClaimantKey,
    ) -> BoxFuture<'a, Result<SettleResponse, Fault>> {
        Box::pin(self.post(
            Endpoint::Settle,
            self.config.settle_timeout,
            request,
            Some(claimant),
        ))
    }

    fn supported(&self) -> BoxFuture<'_, Result<SupportedResponse, Fault>> {
        Box::pin(self.get(Endpoint::Supported, self.config.supported_timeout))
    }
}

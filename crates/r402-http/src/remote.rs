//! The remote facilitator port.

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

#[derive(Clone, Copy)]
enum Endpoint {
    Verify,
    Settle,
    Supported,
}

/// A `FacilitatorPort` calling a remote x402 facilitator over HTTP.
pub struct RemoteFacilitator {
    base_url: r402_transport::Url,
    transport: std::sync::Arc<dyn r402_transport::HttpTransport>,
    sleeper: std::sync::Arc<dyn r402_core::time::Sleeper>,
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
    /// Uses an injected transport and sleeper.
    ///
    /// A base path without a trailing slash is treated as a directory, so
    /// `https://host/facilitator` and `https://host/facilitator/` both
    /// address endpoints below `/facilitator/`.
    #[must_use]
    pub fn new(
        base_url: r402_transport::Url,
        transport: std::sync::Arc<dyn r402_transport::HttpTransport>,
        sleeper: std::sync::Arc<dyn r402_core::time::Sleeper>,
        config: RemoteConfig,
    ) -> Self {
        Self {
            base_url: normalize_base(base_url),
            transport,
            sleeper,
            config,
        }
    }

    fn url(&self, endpoint: Endpoint) -> Option<r402_transport::Url> {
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
                .attempt::<T>(endpoint, &url, timeout, Some(request), claimant)
                .await;
            let retryable = outcome.retryable;
            let result = outcome.result;
            if retryable && attempt < self.config.retries {
                attempt += 1;
                self.sleeper.sleep(self.config.retry_delay).await;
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
            let outcome = self.attempt::<T>(endpoint, &url, timeout, None, None).await;
            let retryable = outcome.retryable;
            let result = outcome.result;
            if retryable && attempt < self.config.retries {
                attempt += 1;
                self.sleeper.sleep(self.config.retry_delay).await;
                continue;
            }
            return result;
        }
    }

    async fn attempt<T>(
        &self,
        endpoint: Endpoint,
        url: &r402_transport::Url,
        timeout: Duration,
        body: Option<&PaymentRequest>,
        claimant: Option<&ClaimantKey>,
    ) -> Attempt<T>
    where
        T: r402_core::wire::Message,
    {
        let json_body = body.and_then(|body| serde_json::to_vec(body).ok());
        if body.is_some() && json_body.is_none() {
            return Attempt {
                retryable: false,
                result: Err(Fault::new(
                    FaultKind::Network,
                    "facilitator request did not encode",
                )),
            };
        }
        let claimant = claimant.map(|key| (ClaimantKey::HEADER, key.as_str().to_owned()));
        let headers = claimant
            .as_ref()
            .map_or_default(|(name, value)| vec![(*name, value.clone())]);
        let header_refs = headers
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect::<Vec<_>>();
        let result = self
            .transport
            .send(r402_transport::Request {
                url,
                json_body: json_body.as_deref(),
                headers: &header_refs,
                timeout,
                max_response_bytes: MAX_JSON_BYTES,
            })
            .await;
        let response = match result {
            Ok(response) => response,
            Err(error) => return transport_attempt(endpoint, error),
        };
        if response.status != 200 && response.status != 400 {
            return Attempt {
                retryable: status_retry(endpoint, response.status),
                result: Err(Fault::new(
                    FaultKind::Network,
                    "unexpected facilitator status",
                )),
            };
        }
        if let Ok(decoded) = T::from_json(&response.body) {
            return Attempt {
                retryable: false,
                result: Ok(decoded),
            };
        }
        Attempt {
            retryable: false,
            result: Err(Fault::new(
                FaultKind::Network,
                "facilitator response did not decode",
            )),
        }
    }
}

fn status_retry(endpoint: Endpoint, status: u16) -> bool {
    match endpoint {
        Endpoint::Settle => status == 503,
        Endpoint::Verify | Endpoint::Supported => status == 429 || (500..600).contains(&status),
    }
}

fn transport_attempt<T>(endpoint: Endpoint, error: r402_transport::TransportError) -> Attempt<T> {
    if let Some(status) = error.status() {
        if status != 200 && status != 400 {
            return Attempt {
                retryable: status_retry(endpoint, status),
                result: Err(Fault::new(
                    FaultKind::Network,
                    "unexpected facilitator status",
                )),
            };
        }
        let result = if error.kind() == r402_transport::TransportErrorKind::TooLarge {
            Err(Fault::new(FaultKind::Network, "facilitator body too large"))
        } else {
            Err(Fault::new(FaultKind::Network, error))
        };
        return Attempt {
            retryable: false,
            result,
        };
    }
    let retryable = match endpoint {
        Endpoint::Settle => error.kind() == r402_transport::TransportErrorKind::Connect,
        Endpoint::Verify | Endpoint::Supported => matches!(
            error.kind(),
            r402_transport::TransportErrorKind::Connect
                | r402_transport::TransportErrorKind::Timeout
        ),
    };
    let kind = if error.kind() == r402_transport::TransportErrorKind::Timeout {
        FaultKind::Timeout
    } else {
        FaultKind::Network
    };
    Attempt {
        retryable,
        result: Err(Fault::new(kind, error)),
    }
}

fn normalize_base(mut url: r402_transport::Url) -> r402_transport::Url {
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

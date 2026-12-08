//! Alloy-backed JSON-RPC provider with bounded retries and endpoint failover.
//!
//! `eth_getTransactionByHash` answers without a `to` address (contract creation)
//! are decode faults here: exact settlement transactions must be contract calls.

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

use alloy_json_rpc::RpcError;
use alloy_primitives::{Address, B256, Bytes, U256};
use alloy_rpc_client::RpcClient;
use alloy_transport::{TransportError, TransportErrorKind};
use alloy_transport_http::{Http, reqwest};
use r402_core::BoxFuture;
use r402_core::error::{Fault, FaultKind};
use r402_core::network::Network;
use r402_core::time::Sleeper;
use serde_json::{Value, json};

use crate::entropy::Entropy;
use crate::provider::{
    CallOutcome, CallRequest, FeeData, Log, Provider, Receipt, SendOutcome, SendRejection,
};

/// A redacted RPC endpoint. Display and Debug contain only scheme, host and port.
#[derive(Clone)]
pub struct RpcEndpoint {
    url: reqwest::Url,
    shown: String,
}

impl RpcEndpoint {
    /// Parses an HTTP(S) endpoint. The input is never echoed in errors.
    ///
    /// # Errors
    /// Returns [`RpcEndpointError`] when the URL is not absolute HTTP(S) with a host.
    pub fn parse(text: &str) -> Result<Self, RpcEndpointError> {
        let url: reqwest::Url = text.parse().map_err(|_| RpcEndpointError)?;
        if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
            return Err(RpcEndpointError);
        }
        let mut shown = format!("{}://{}", url.scheme(), url.host_str().unwrap_or_default());
        if let Some(port) = url.port() {
            shown.push(':');
            shown.push_str(&port.to_string());
        }
        Ok(Self { url, shown })
    }
}
impl std::fmt::Debug for RpcEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.shown)
    }
}
impl std::fmt::Display for RpcEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.shown)
    }
}
/// Invalid endpoint URL.
#[derive(Clone, Copy, Debug, thiserror::Error)]
#[error("invalid RPC endpoint")]
pub struct RpcEndpointError;

/// Why an [`RpcProvider`] could not be built. No endpoint text is carried.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum RpcProviderError {
    /// No endpoint is configured.
    #[error("no RPC endpoint configured")]
    NoEndpoint,
    /// The network has no eip155 chain id.
    #[error("the network has no eip155 chain id")]
    NotEvm,
    /// The HTTP transport could not be constructed.
    #[error("cannot build the HTTP transport")]
    Http,
}

/// Retry, timeout and sleeper configuration.
pub struct RpcConfig {
    /// Per-request timeout enforced by reqwest.
    pub timeout: Duration,
    /// Additional read attempts after the first.
    pub retries: usize,
    /// Initial backoff.
    pub backoff_initial: Duration,
    /// Maximum backoff.
    pub backoff_max: Duration,
    /// Injected sleeper.
    pub sleeper: Arc<dyn Sleeper>,
    /// Injected full-jitter entropy.
    pub entropy: Arc<dyn Entropy>,
}

#[allow(
    variant_size_differences,
    reason = "RPC error codes are rare diagnostics and boxing them would only obscure the error type"
)]
#[derive(Debug, thiserror::Error)]
enum RpcFault {
    #[error("RPC request timed out")]
    Timeout,
    #[error("RPC endpoint connection failed")]
    Connect,
    #[error("RPC endpoint returned HTTP status {0}")]
    HttpStatus(u16),
    #[error("RPC transport failed")]
    Transport,
    #[error("RPC server rejected the request with code {0}")]
    Rpc(i64),
    #[error("RPC response could not be decoded")]
    Decode,
    #[error("transaction has no contract-call target")]
    NoTransactionTarget,
}

const UNKNOWN: u8 = 0;
const VERIFIED: u8 = 1;
const MISMATCH: u8 = 2;

struct Endpoint {
    client: RpcClient,
    redacted: RpcEndpoint,
    identity: AtomicU8,
}

/// The endpoint serves a different chain than the configured network.
#[derive(Debug, thiserror::Error)]
#[error("endpoint serves a different chain than the configured network")]
struct ChainMismatch;

/// The identity answer of an endpoint could not be decoded.
#[derive(Debug, thiserror::Error)]
#[error("endpoint chain id answer could not be decoded")]
struct BadIdentity;

/// JSON-RPC implementation of [`Provider`].
pub struct RpcProvider {
    endpoints: Vec<Endpoint>,
    network_id: u64,
    config: RpcConfig,
}

impl std::fmt::Debug for RpcConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RpcConfig")
            .field("timeout", &self.timeout)
            .field("retries", &self.retries)
            .field("backoff_initial", &self.backoff_initial)
            .field("backoff_max", &self.backoff_max)
            .finish_non_exhaustive()
    }
}

fn chain_id_value(value: &Value) -> Option<u64> {
    let text = value.as_str()?;
    u64::from_str_radix(text.strip_prefix("0x").unwrap_or(text), 16).ok()
}

impl std::fmt::Debug for RpcProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let endpoints = self
            .endpoints
            .iter()
            .map(|endpoint| endpoint.redacted.to_string())
            .collect::<Vec<_>>();
        f.debug_struct("RpcProvider")
            .field("endpoints", &endpoints)
            .field("network_id", &self.network_id)
            .field("config", &self.config)
            .finish()
    }
}

impl RpcProvider {
    /// Builds a provider for `network`. The reqwest client is HTTP/1.1-only,
    /// disables all proxies, and applies `config.timeout` to every request.
    ///
    /// Every endpoint is fenced before its first use: one `eth_chainId`
    /// request decides whether it serves the configured chain. An endpoint
    /// that answers a different chain id is never used again; one whose
    /// identity cannot be established stays unused until a later attempt
    /// succeeds.
    ///
    /// # Errors
    /// Returns [`RpcProviderError`] when no endpoint is configured, the
    /// network has no eip155 chain id or the HTTP transport cannot be
    /// constructed.
    pub fn new(
        network: &Network,
        endpoints: Vec<RpcEndpoint>,
        config: RpcConfig,
    ) -> Result<Self, RpcProviderError> {
        if endpoints.is_empty() {
            return Err(RpcProviderError::NoEndpoint);
        }
        let network_id = crate::networks::chain_id(network).ok_or(RpcProviderError::NotEvm)?;
        let http = reqwest::Client::builder()
            .timeout(config.timeout)
            .http1_only()
            .no_proxy()
            .build()
            .map_err(|_| RpcProviderError::Http)?;
        let endpoints = endpoints
            .into_iter()
            .map(|redacted| {
                let transport = Http::with_client(http.clone(), redacted.url.clone());
                Endpoint {
                    client: RpcClient::new(transport, false),
                    redacted,
                    identity: AtomicU8::new(UNKNOWN),
                }
            })
            .collect();
        Ok(Self {
            endpoints,
            network_id,
            config,
        })
    }

    /// Establishes the endpoint's chain identity before its first use.
    /// A mismatch is permanent; a transport or decode failure leaves the
    /// endpoint unknown and fails the attempt with the identity fault.
    async fn gate(&self, endpoint: &Endpoint) -> Result<(), TransportError> {
        match endpoint.identity.load(Ordering::Acquire) {
            VERIFIED => return Ok(()),
            MISMATCH => return Err(TransportErrorKind::custom(ChainMismatch)),
            _ => {}
        }
        let value = endpoint
            .client
            .request::<_, Value>("eth_chainId", json!([]))
            .await?;
        match chain_id_value(&value) {
            Some(id) if id == self.network_id => {
                endpoint.identity.store(VERIFIED, Ordering::Release);
                Ok(())
            }
            Some(_) => {
                endpoint.identity.store(MISMATCH, Ordering::Release);
                Err(TransportErrorKind::custom(ChainMismatch))
            }
            None => Err(TransportErrorKind::custom(BadIdentity)),
        }
    }

    fn jitter(&self, attempt: usize) -> Duration {
        let cap = self
            .config
            .backoff_initial
            .saturating_mul(1u32 << attempt.min(20))
            .min(self.config.backoff_max);
        let mut bytes = [0u8; 8];
        if self.config.entropy.fill(&mut bytes).is_err() {
            return Duration::ZERO;
        }
        let cap_nanos = u64::try_from(cap.as_nanos()).unwrap_or(u64::MAX);
        Duration::from_nanos(u64::from_be_bytes(bytes) % cap_nanos.saturating_add(1))
    }

    async fn read(&self, method: &'static str, params: Value) -> Result<Value, TransportError> {
        let mut attempt = 0usize;
        loop {
            let Some(endpoint) = self.endpoints.get(attempt % self.endpoints.len()) else {
                return Err(TransportErrorKind::backend_gone());
            };
            let result = match self.gate(endpoint).await {
                Ok(()) => endpoint.client.request(method, params.clone()).await,
                Err(error) => Err(error),
            };
            let terminal_revert = matches!(method, "eth_call" | "eth_estimateGas")
                && matches!(
                    &result,
                    Err(RpcError::ErrorResp(payload)) if revert(payload).is_some()
                );
            let terminal_missing_method = method == "eth_maxPriorityFeePerGas"
                && matches!(
                    &result,
                    Err(RpcError::ErrorResp(payload)) if payload.code == -32601
                );
            if attempt >= self.config.retries
                || result.is_ok()
                || terminal_revert
                || terminal_missing_method
            {
                return result;
            }
            let delay = self.jitter(attempt);
            self.config.sleeper.sleep(delay).await;
            attempt += 1;
        }
    }
}

fn fault(err: &TransportError) -> Fault {
    if let RpcError::Transport(TransportErrorKind::Custom(error)) = err {
        if error.downcast_ref::<ChainMismatch>().is_some() {
            return Fault::new(FaultKind::ChainIdentity, ChainMismatch);
        }
        if error.downcast_ref::<BadIdentity>().is_some() {
            return Fault::new(FaultKind::Network, RpcFault::Decode);
        }
    }
    let source = match err {
        RpcError::ErrorResp(payload) => RpcFault::Rpc(payload.code),
        RpcError::NullResp | RpcError::SerError(_) | RpcError::DeserError { .. } => {
            RpcFault::Decode
        }
        RpcError::Transport(kind) => match kind {
            TransportErrorKind::HttpError(error) => RpcFault::HttpStatus(error.status),
            TransportErrorKind::HttpErrorWithRetryAfter { error, .. } => {
                RpcFault::HttpStatus(error.status)
            }
            TransportErrorKind::Custom(error) => {
                error
                    .downcast_ref::<reqwest::Error>()
                    .map_or(RpcFault::Transport, |error| {
                        if error.is_timeout() {
                            RpcFault::Timeout
                        } else if error.is_connect() {
                            RpcFault::Connect
                        } else {
                            RpcFault::Transport
                        }
                    })
            }
            _ => RpcFault::Transport,
        },
        _ => RpcFault::Transport,
    };
    let kind = if matches!(&source, RpcFault::Timeout) {
        FaultKind::Timeout
    } else {
        FaultKind::Network
    };
    Fault::new(kind, source)
}
fn hex_bytes(v: &Value) -> Result<Bytes, Fault> {
    let s = v
        .as_str()
        .ok_or_else(|| Fault::new(FaultKind::Network, RpcFault::Decode))?;
    alloy_primitives::hex::decode(s.strip_prefix("0x").unwrap_or(s))
        .map(Bytes::from)
        .map_err(|_| Fault::new(FaultKind::Network, RpcFault::Decode))
}
fn hex_u64(v: &Value) -> Result<u64, Fault> {
    let s = v
        .as_str()
        .ok_or_else(|| Fault::new(FaultKind::Network, RpcFault::Decode))?;
    u64::from_str_radix(s.strip_prefix("0x").unwrap_or(s), 16)
        .map_err(|_| Fault::new(FaultKind::Network, RpcFault::Decode))
}
fn hex_u128(v: &Value) -> Result<u128, Fault> {
    let s = v
        .as_str()
        .ok_or_else(|| Fault::new(FaultKind::Network, RpcFault::Decode))?;
    u128::from_str_radix(s.strip_prefix("0x").unwrap_or(s), 16)
        .map_err(|_| Fault::new(FaultKind::Network, RpcFault::Decode))
}
fn hex_u256(v: &Value) -> Result<U256, Fault> {
    let s = v
        .as_str()
        .ok_or_else(|| Fault::new(FaultKind::Network, RpcFault::Decode))?;
    U256::from_str_radix(s.strip_prefix("0x").unwrap_or(s), 16)
        .map_err(|_| Fault::new(FaultKind::Network, RpcFault::Decode))
}
fn topic(v: &Value) -> Result<B256, Fault> {
    v.as_str()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| Fault::new(FaultKind::Network, RpcFault::Decode))
}
fn call_tx(request: &CallRequest) -> Value {
    let mut tx = serde_json::Map::new();
    tx.insert("to".to_owned(), json!(request.to));
    tx.insert("data".to_owned(), json!(request.data));
    if let Some(from) = request.from {
        tx.insert("from".to_owned(), json!(from));
    }
    Value::Object(tx)
}
fn revert(
    payload: &alloy_json_rpc::ErrorPayload<Box<serde_json::value::RawValue>>,
) -> Option<Bytes> {
    let m = payload.message.to_ascii_lowercase();
    let data = payload
        .data
        .as_ref()
        .and_then(|d| serde_json::from_str::<String>(d.get()).ok())
        .and_then(|s| alloy_primitives::hex::decode(s.strip_prefix("0x").unwrap_or(&s)).ok())
        .map(Bytes::from);
    if !(m.contains("execution reverted")
        || m.contains("revert")
        || payload.code == 3 && data.is_some())
    {
        return None;
    }
    Some(data.unwrap_or_default())
}
fn connect(err: &TransportError) -> bool {
    let RpcError::Transport(TransportErrorKind::Custom(e)) = err else {
        return false;
    };
    e.downcast_ref::<reqwest::Error>()
        .is_some_and(reqwest::Error::is_connect)
}

fn send_error(err: &TransportError) -> Option<SendOutcome> {
    let RpcError::ErrorResp(payload) = err else {
        return None;
    };
    match crate::submitter::classify_send_message(&payload.message) {
        crate::submitter::SendMessage::Accepted => Some(SendOutcome::Accepted),
        crate::submitter::SendMessage::Rejected(kind) => Some(SendOutcome::Rejected(kind)),
        crate::submitter::SendMessage::Unknown => None,
    }
}

fn send_error_result(err: &TransportError) -> Result<Option<SendOutcome>, Fault> {
    if connect(err) {
        return Ok(None);
    }
    send_error(err).map_or_else(|| Err(fault(err)), |outcome| Ok(Some(outcome)))
}

async fn send_once(endpoint: &Endpoint, param: &Value) -> Result<Option<SendOutcome>, Fault> {
    let result = endpoint
        .client
        .request::<_, Value>("eth_sendRawTransaction", param.clone())
        .await;
    match result {
        Ok(_) => Ok(Some(SendOutcome::Accepted)),
        Err(e) => send_error_result(&e),
    }
}

async fn send_all(provider: &RpcProvider, param: &Value) -> Result<SendOutcome, Fault> {
    let mut endpoints = provider.endpoints.iter();
    let mut outcome = None;
    while outcome.is_none() {
        let Some(endpoint) = endpoints.next() else {
            break;
        };
        if provider.gate(endpoint).await.is_err() {
            continue;
        }
        outcome = send_once(endpoint, param).await?;
    }
    Ok(outcome.unwrap_or(SendOutcome::Rejected(SendRejection::Unreachable)))
}

impl Provider for RpcProvider {
    fn code(&self, address: Address) -> BoxFuture<'_, Result<Bytes, Fault>> {
        Box::pin(async move {
            self.read("eth_getCode", json!([address, "latest"]))
                .await
                .map_err(|e| fault(&e))
                .and_then(|v| hex_bytes(&v))
        })
    }
    fn call<'a>(&'a self, request: &'a CallRequest) -> BoxFuture<'a, Result<CallOutcome, Fault>> {
        Box::pin(async move {
            let tx = call_tx(request);
            match self.read("eth_call", json!([tx, "latest"])).await {
                Ok(v) => hex_bytes(&v).map(CallOutcome::Success),
                Err(e) => match &e {
                    RpcError::ErrorResp(p) if revert(p).is_some() => {
                        Ok(CallOutcome::Reverted(revert(p).unwrap_or_default()))
                    }
                    _ => Err(fault(&e)),
                },
            }
        })
    }
    fn estimate_gas<'a>(
        &'a self,
        request: &'a CallRequest,
    ) -> BoxFuture<'a, Result<Result<u64, Bytes>, Fault>> {
        Box::pin(async move {
            let tx = call_tx(request);
            match self.read("eth_estimateGas", json!([tx])).await {
                Ok(v) => hex_u64(&v).map(Ok),
                Err(e) => match &e {
                    RpcError::ErrorResp(p) if revert(p).is_some() => {
                        Ok(Err(revert(p).unwrap_or_default()))
                    }
                    _ => Err(fault(&e)),
                },
            }
        })
    }
    fn fees(&self) -> BoxFuture<'_, Result<FeeData, Fault>> {
        Box::pin(async move {
            let block = self
                .read("eth_getBlockByNumber", json!(["latest", false]))
                .await
                .map_err(|e| fault(&e))?;
            let base = block
                .get("baseFeePerGas")
                .filter(|v| !v.is_null())
                .map(hex_u128)
                .transpose()?;
            let priority = match self.read("eth_maxPriorityFeePerGas", json!([])).await {
                Ok(v) => hex_u128(&v)?,
                Err(e) => match &e {
                    RpcError::ErrorResp(p) if p.code == -32601 => 0,
                    _ => return Err(fault(&e)),
                },
            };
            let price = self
                .read("eth_gasPrice", json!([]))
                .await
                .map_err(|e| fault(&e))?;
            Ok(FeeData {
                base_fee: base,
                priority_fee: priority,
                gas_price: hex_u128(&price)?,
            })
        })
    }
    fn nonce(&self, account: Address, pending: bool) -> BoxFuture<'_, Result<u64, Fault>> {
        Box::pin(async move {
            self.read(
                "eth_getTransactionCount",
                json!([account, if pending { "pending" } else { "latest" }]),
            )
            .await
            .map_err(|e| fault(&e))
            .and_then(|v| hex_u64(&v))
        })
    }
    fn send_raw<'a>(&'a self, raw: &'a Bytes) -> BoxFuture<'a, Result<SendOutcome, Fault>> {
        Box::pin(async move {
            let param = json!([format!("0x{}", alloy_primitives::hex::encode(raw))]);
            send_all(self, &param).await
        })
    }
    fn transaction_input(
        &self,
        hash: B256,
    ) -> BoxFuture<'_, Result<Option<(Address, Bytes)>, Fault>> {
        Box::pin(async move {
            let tx = self
                .read("eth_getTransactionByHash", json!([hash]))
                .await
                .map_err(|e| fault(&e))?;
            if tx.is_null() {
                return Ok(None);
            }
            let to = tx
                .get("to")
                .and_then(Value::as_str)
                .and_then(|s| s.parse::<Address>().ok())
                .ok_or_else(|| Fault::new(FaultKind::Network, RpcFault::NoTransactionTarget))?;
            let input = tx
                .get("input")
                .ok_or_else(|| Fault::new(FaultKind::Network, RpcFault::Decode))
                .and_then(hex_bytes)?;
            Ok(Some((to, input)))
        })
    }
    fn receipt(&self, hash: B256) -> BoxFuture<'_, Result<Option<Receipt>, Fault>> {
        Box::pin(async move {
            let r = self
                .read("eth_getTransactionReceipt", json!([hash]))
                .await
                .map_err(|e| fault(&e))?;
            if r.is_null() {
                return Ok(None);
            }
            let logs = r
                .get("logs")
                .and_then(Value::as_array)
                .ok_or_else(|| Fault::new(FaultKind::Network, RpcFault::Decode))?;
            if logs.len() > 256 {
                return Err(Fault::new(FaultKind::Network, RpcFault::Decode));
            }
            let mut out = Vec::new();
            for log in logs {
                out.push(Log {
                    address: log
                        .get("address")
                        .and_then(Value::as_str)
                        .and_then(|s| s.parse().ok())
                        .ok_or_else(|| Fault::new(FaultKind::Network, RpcFault::Decode))?,
                    topics: log
                        .get("topics")
                        .and_then(Value::as_array)
                        .ok_or_else(|| Fault::new(FaultKind::Network, RpcFault::Decode))?
                        .iter()
                        .map(topic)
                        .collect::<Result<Vec<_>, _>>()?,
                    data: log
                        .get("data")
                        .ok_or_else(|| Fault::new(FaultKind::Network, RpcFault::Decode))
                        .and_then(hex_bytes)?,
                });
            }
            Ok(Some(Receipt {
                status: r
                    .get("status")
                    .ok_or_else(|| Fault::new(FaultKind::Network, RpcFault::Decode))
                    .and_then(hex_u64)?
                    == 1,
                block_number: r
                    .get("blockNumber")
                    .ok_or_else(|| Fault::new(FaultKind::Network, RpcFault::Decode))
                    .and_then(hex_u64)?,
                logs: out,
            }))
        })
    }
    fn block_number(&self) -> BoxFuture<'_, Result<u64, Fault>> {
        Box::pin(async move {
            self.read("eth_blockNumber", json!([]))
                .await
                .map_err(|e| fault(&e))
                .and_then(|v| hex_u64(&v))
        })
    }
    fn chain_id(&self) -> BoxFuture<'_, Result<u64, Fault>> {
        Box::pin(async move {
            self.read("eth_chainId", json!([]))
                .await
                .map_err(|e| fault(&e))
                .and_then(|v| hex_u64(&v))
        })
    }
    fn balance(&self, account: Address) -> BoxFuture<'_, Result<U256, Fault>> {
        Box::pin(async move {
            self.read("eth_getBalance", json!([account, "latest"]))
                .await
                .map_err(|e| fault(&e))
                .and_then(|v| hex_u256(&v))
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::error::Error as _;
    use std::future::Future;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::Mutex;
    use std::thread;

    use super::*;

    fn run<F: Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
            .block_on(future)
    }

    enum Reply {
        Json(Box<Value>),
        Http(u16, &'static str),
    }

    struct Stub {
        port: u16,
        requests: Arc<Mutex<Vec<Value>>>,
    }

    impl Stub {
        fn start(replies: Vec<Reply>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind stub");
            let port = listener.local_addr().expect("stub address").port();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let replies = Arc::new(Mutex::new(VecDeque::from(replies)));
            let thread_requests = Arc::clone(&requests);
            let thread_replies = Arc::clone(&replies);
            thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(stream) = stream else { continue };
                    handle(stream, &thread_replies, &thread_requests);
                }
            });
            Self { port, requests }
        }

        fn request_count(&self) -> usize {
            self.requests.lock().expect("requests").len()
        }

        fn methods(&self) -> Vec<String> {
            self.requests
                .lock()
                .expect("requests")
                .iter()
                .filter_map(|request| request.get("method")?.as_str().map(str::to_owned))
                .collect()
        }
    }

    fn handle(stream: TcpStream, replies: &Mutex<VecDeque<Reply>>, requests: &Mutex<Vec<Value>>) {
        let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
        let mut content_length = 0usize;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).expect("read header") == 0 {
                return;
            }
            if line == "\r\n" {
                break;
            }
            if let Some((name, value)) = line.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                content_length = value.trim().parse().expect("content length");
            }
        }
        let mut body = vec![0; content_length];
        reader.read_exact(&mut body).expect("read body");
        let request: Value = serde_json::from_slice(&body).expect("JSON-RPC request");
        requests.lock().expect("requests").push(request.clone());
        let Some(reply) = replies.lock().expect("replies").pop_front() else {
            return;
        };
        let (status, body) = match reply {
            Reply::Json(mut value) => {
                value["jsonrpc"] = json!("2.0");
                value["id"] = request.get("id").cloned().unwrap_or(Value::Null);
                (200, value.to_string())
            }
            Reply::Http(status, body) => (status, body.to_owned()),
        };
        let head = format!(
            "HTTP/1.1 {status} reply\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let mut stream = stream;
        stream
            .write_all(head.as_bytes())
            .and_then(|()| stream.write_all(body.as_bytes()))
            .expect("write response");
    }

    fn result(value: Value) -> Reply {
        Reply::Json(Box::new(json!({"result": value})))
    }

    fn error(code: i64, message: &str) -> Reply {
        Reply::Json(Box::new(
            json!({"error": {"code": code, "message": message}}),
        ))
    }

    fn revert_error(data: Option<&str>) -> Reply {
        let mut payload = json!({"code": 3, "message": "execution reverted"});
        if let Some(data) = data {
            payload["data"] = json!(data);
        }
        Reply::Json(Box::new(json!({"error": payload})))
    }

    struct FixedEntropy(u64);

    impl Entropy for FixedEntropy {
        fn fill(&self, out: &mut [u8]) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
            let bytes = self.0.to_be_bytes();
            for chunk in out.chunks_mut(bytes.len()) {
                chunk.copy_from_slice(&bytes[..chunk.len()]);
            }
            Ok(())
        }
    }

    struct RecordingSleeper {
        sleeps: Mutex<Vec<Duration>>,
    }

    impl Sleeper for RecordingSleeper {
        fn sleep(&self, duration: Duration) -> BoxFuture<'_, ()> {
            self.sleeps.lock().expect("sleeps").push(duration);
            Box::pin(async {})
        }
    }

    fn config(retries: usize, sleeper: Arc<RecordingSleeper>) -> RpcConfig {
        RpcConfig {
            timeout: Duration::from_secs(2),
            retries,
            backoff_initial: Duration::from_millis(100),
            backoff_max: Duration::from_millis(200),
            sleeper,
            entropy: Arc::new(FixedEntropy(7)),
        }
    }

    fn endpoint(stub: &Stub) -> RpcEndpoint {
        RpcEndpoint::parse(&format!(
            "http://127.0.0.1:{}/hidden?api-key=secret",
            stub.port
        ))
        .expect("endpoint")
    }

    fn network() -> Network {
        "eip155:1".parse().expect("network")
    }

    fn chainid() -> Reply {
        result(json!("0x1"))
    }

    fn make_provider(stubs: &[&Stub], config: RpcConfig) -> RpcProvider {
        RpcProvider::new(
            &network(),
            stubs.iter().map(|stub| endpoint(stub)).collect(),
            config,
        )
        .expect("provider")
    }

    fn send_reply(reply: Reply) -> Result<SendOutcome, Fault> {
        let stub = Stub::start(vec![chainid(), reply]);
        let sleeper = Arc::new(RecordingSleeper {
            sleeps: Mutex::new(Vec::new()),
        });
        let provider = make_provider(&[&stub], config(0, sleeper));
        let raw = Bytes::from_static(&[0xaa]);
        run(provider.send_raw(&raw))
    }

    fn source_chain(fault: &Fault) -> String {
        let mut text = fault.to_string();
        let mut source = fault.source();
        while let Some(error) = source {
            text.push_str(" -> ");
            text.push_str(&error.to_string());
            source = error.source();
        }
        text
    }

    #[test]
    fn endpoint_redaction_hides_credentials_path_and_query() {
        let endpoint = RpcEndpoint::parse(
            "https://user:pass@example.com:8443/hidden/path?api-key=secret#fragment",
        )
        .expect("endpoint");
        assert_eq!(endpoint.to_string(), "https://example.com:8443");
        assert_eq!(format!("{endpoint:?}"), "https://example.com:8443");
        for rendered in [endpoint.to_string(), format!("{endpoint:?}")] {
            for secret in ["user", "pass", "hidden", "secret", "fragment"] {
                assert!(!rendered.contains(secret));
            }
        }
        let error = RpcEndpoint::parse("not a url secret-token")
            .expect_err("invalid endpoint")
            .to_string();
        assert!(!error.contains("secret-token"));

        let stub = Stub::start(vec![result(json!("0x1"))]);
        let sleeper = Arc::new(RecordingSleeper {
            sleeps: Mutex::new(Vec::new()),
        });
        let provider = make_provider(&[&stub], config(0, sleeper));
        let debug = format!("{provider:?}");
        assert!(debug.contains("127.0.0.1"));
        assert!(!debug.contains("hidden") && !debug.contains("secret"));
    }

    #[test]
    fn send_classifies_json_rpc_answers() {
        let hash = format!("0x{}", "00".repeat(32));
        assert_eq!(
            send_reply(result(json!(hash))).expect("accepted"),
            SendOutcome::Accepted
        );
        assert_eq!(
            send_reply(error(-32000, "already known")).expect("already known"),
            SendOutcome::Accepted
        );
        assert_eq!(
            send_reply(error(-32000, "nonce too low")).expect("nonce too low"),
            SendOutcome::Rejected(SendRejection::NonceTooLow)
        );
        let unknown =
            send_reply(error(-32000, "node rejected the transaction")).expect_err("unknown");
        assert_eq!(unknown.kind(), FaultKind::Network);
    }

    #[test]
    fn call_and_estimate_gas_classify_reverts() {
        let request = CallRequest {
            from: None,
            to: Address::ZERO,
            data: Bytes::new(),
        };

        let stub = Stub::start(vec![chainid(), revert_error(Some("0x1234"))]);
        let sleeper = Arc::new(RecordingSleeper {
            sleeps: Mutex::new(Vec::new()),
        });
        let provider = make_provider(&[&stub], config(3, sleeper));
        assert_eq!(
            run(provider.call(&request)).expect("call"),
            CallOutcome::Reverted(Bytes::from_static(&[0x12, 0x34]))
        );
        assert_eq!(stub.request_count(), 2, "identity plus one terminal revert");
        let sent = stub
            .requests
            .lock()
            .expect("requests")
            .iter()
            .find(|request| request["method"] == "eth_call")
            .expect("eth_call request")
            .clone();
        assert!(sent["params"][0].get("from").is_none());

        let stub = Stub::start(vec![chainid(), revert_error(None)]);
        let sleeper = Arc::new(RecordingSleeper {
            sleeps: Mutex::new(Vec::new()),
        });
        let estimate_provider = make_provider(&[&stub], config(3, sleeper));
        assert_eq!(
            run(estimate_provider.estimate_gas(&request)).expect("estimate"),
            Err(Bytes::new())
        );
        assert_eq!(
            stub.request_count(),
            2,
            "identity plus one terminal estimate"
        );
    }

    #[test]
    fn reads_retry_bounded_times_with_full_jitter() {
        let stub = Stub::start(vec![
            chainid(),
            error(-32000, "temporary"),
            error(-32000, "temporary"),
            result(json!("0x2a")),
        ]);
        let sleeper = Arc::new(RecordingSleeper {
            sleeps: Mutex::new(Vec::new()),
        });
        let provider = make_provider(&[&stub], config(2, Arc::clone(&sleeper)));
        assert_eq!(run(provider.block_number()).expect("block number"), 42);
        assert_eq!(
            stub.request_count(),
            4,
            "one identity request plus three attempts"
        );
        assert_eq!(
            stub.methods()
                .iter()
                .filter(|method| method.as_str() == "eth_blockNumber")
                .count(),
            3
        );
        let sleeps = sleeper.sleeps.lock().expect("sleeps");
        assert_eq!(sleeps.len(), 2);
        assert!(sleeps.iter().all(|sleep| *sleep == Duration::from_nanos(7)));
    }

    #[test]
    fn missing_priority_fee_method_is_terminal_legacy_zero() {
        let stub = Stub::start(vec![
            chainid(),
            result(json!({"number": "0x1"})),
            error(-32601, "the method eth_maxPriorityFeePerGas does not exist"),
            result(json!("0x10")),
        ]);
        let sleeper = Arc::new(RecordingSleeper {
            sleeps: Mutex::new(Vec::new()),
        });
        let provider = make_provider(&[&stub], config(3, sleeper));
        assert_eq!(
            run(provider.fees()).expect("fees"),
            FeeData {
                base_fee: None,
                priority_fee: 0,
                gas_price: 16,
            }
        );
        assert_eq!(
            stub.request_count(),
            4,
            "one identity request plus three reads"
        );
    }

    #[test]
    fn read_failover_uses_endpoints_in_configured_order() {
        let first = Stub::start(vec![chainid(), error(-32000, "temporary")]);
        let second = Stub::start(vec![chainid(), result(json!("0x2a"))]);
        let sleeper = Arc::new(RecordingSleeper {
            sleeps: Mutex::new(Vec::new()),
        });
        let provider = make_provider(&[&first, &second], config(1, sleeper));
        assert_eq!(run(provider.block_number()).expect("block number"), 42);
        assert_eq!(first.request_count(), 2);
        assert_eq!(second.request_count(), 2);
        assert_eq!(first.methods(), ["eth_chainId", "eth_blockNumber"]);
        assert_eq!(second.methods(), ["eth_chainId", "eth_blockNumber"]);
    }

    #[test]
    fn send_is_never_retried_on_the_same_endpoint() {
        let stub = Stub::start(vec![chainid(), Reply::Http(500, "secret response body")]);
        let sleeper = Arc::new(RecordingSleeper {
            sleeps: Mutex::new(Vec::new()),
        });
        let provider = make_provider(&[&stub], config(4, sleeper));
        let raw = Bytes::from_static(&[0xaa]);
        let fault = run(provider.send_raw(&raw)).expect_err("HTTP failure");
        assert_eq!(stub.request_count(), 2, "identity plus one send");
        let chain = source_chain(&fault);
        assert!(chain.contains("HTTP status 500"));
        assert!(!chain.contains("secret response body"));
    }

    #[test]
    fn connect_failure_everywhere_is_unreachable() {
        let endpoints = vec![
            RpcEndpoint::parse("http://127.0.0.1:0").expect("endpoint"),
            RpcEndpoint::parse("http://127.0.0.1:0").expect("endpoint"),
        ];
        let sleeper = Arc::new(RecordingSleeper {
            sleeps: Mutex::new(Vec::new()),
        });
        let provider =
            RpcProvider::new(&network(), endpoints, config(0, sleeper)).expect("provider");
        let raw = Bytes::from_static(&[0xaa]);
        assert_eq!(
            run(provider.send_raw(&raw)).expect("unreachable"),
            SendOutcome::Rejected(SendRejection::Unreachable)
        );
    }
    fn sleeper() -> Arc<RecordingSleeper> {
        Arc::new(RecordingSleeper {
            sleeps: Mutex::new(Vec::new()),
        })
    }

    #[test]
    fn wrong_chain_endpoint_is_fenced_for_reads_and_sends() {
        let stub = Stub::start(vec![result(json!("0x2"))]);
        let provider = make_provider(&[&stub], config(0, sleeper()));
        let fault = run(provider.block_number()).expect_err("fenced read");
        assert_eq!(fault.kind(), FaultKind::ChainIdentity);
        let raw = Bytes::from_static(&[0xaa]);
        assert_eq!(
            run(provider.send_raw(&raw)).expect("unreachable"),
            SendOutcome::Rejected(SendRejection::Unreachable)
        );
        assert_eq!(
            stub.methods(),
            ["eth_chainId"],
            "the raw transaction was never transmitted"
        );
    }

    #[test]
    fn wrong_and_right_endpoints_serve_only_from_the_right_one() {
        let wrong = Stub::start(vec![result(json!("0x2"))]);
        let right = Stub::start(vec![
            chainid(),
            result(json!("0x2a")),
            result(json!(format!("0x{}", "00".repeat(32)))),
        ]);
        let provider = make_provider(&[&wrong, &right], config(1, sleeper()));
        assert_eq!(run(provider.block_number()).expect("block number"), 42);
        let raw = Bytes::from_static(&[0xaa]);
        assert_eq!(
            run(provider.send_raw(&raw)).expect("sent"),
            SendOutcome::Accepted
        );
        assert_eq!(
            wrong.methods(),
            ["eth_chainId"],
            "the wrong endpoint saw exactly one identity request"
        );
        assert!(
            right
                .methods()
                .contains(&"eth_sendRawTransaction".to_owned()),
            "the send reached the right endpoint: {:?}",
            right.methods()
        );
    }

    #[test]
    fn identity_is_requested_once_per_endpoint_over_many_calls() {
        let mut replies = vec![chainid()];
        for _ in 0..5 {
            replies.push(result(json!("0x2a")));
        }
        let stub = Stub::start(replies);
        let provider = make_provider(&[&stub], config(0, sleeper()));
        for _ in 0..5 {
            assert_eq!(run(provider.block_number()).expect("block number"), 42);
        }
        assert_eq!(
            stub.methods()
                .iter()
                .filter(|method| method.as_str() == "eth_chainId")
                .count(),
            1,
            "one identity request over many calls: {:?}",
            stub.methods()
        );
    }

    #[test]
    fn an_endpoint_unreachable_at_first_is_verified_on_a_later_use() {
        let probe = TcpListener::bind("127.0.0.1:0").expect("probe");
        let port = probe.local_addr().expect("port").port();
        drop(probe);
        let endpoint = RpcEndpoint::parse(&format!("http://127.0.0.1:{port}")).expect("endpoint");
        let provider =
            RpcProvider::new(&network(), vec![endpoint], config(0, sleeper())).expect("provider");
        assert!(
            run(provider.block_number()).is_err(),
            "the first read fails on the refused endpoint"
        );
        let stub = Stub {
            port,
            requests: {
                let listener = TcpListener::bind(("127.0.0.1", port)).expect("rebind");
                let requests = Arc::new(Mutex::new(Vec::new()));
                let replies = Arc::new(Mutex::new(VecDeque::from(vec![
                    chainid(),
                    result(json!("0x2a")),
                ])));
                let thread_requests = Arc::clone(&requests);
                thread::spawn(move || {
                    for stream in listener.incoming() {
                        let Ok(stream) = stream else { continue };
                        handle(stream, &replies, &thread_requests);
                    }
                });
                requests
            },
        };
        assert_eq!(run(provider.block_number()).expect("block number"), 42);
        assert_eq!(stub.methods(), ["eth_chainId", "eth_blockNumber"]);
    }

    #[test]
    fn balance_reads_the_full_256_bit_value() {
        let big = format!("0x1{}", "0".repeat(32));
        let stub = Stub::start(vec![chainid(), result(json!(big))]);
        let provider = make_provider(&[&stub], config(0, sleeper()));
        let balance = run(provider.balance(Address::ZERO)).expect("balance");
        assert_eq!(balance, U256::from(1u64) << 128);
    }

    #[test]
    fn chain_id_is_an_ordinary_read() {
        let stub = Stub::start(vec![chainid(), chainid()]);
        let provider = make_provider(&[&stub], config(0, sleeper()));
        assert_eq!(run(provider.chain_id()).expect("chain id"), 1);
    }
}

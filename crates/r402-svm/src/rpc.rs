//! Hand-written Solana JSON-RPC client.
//!
//! The reqwest client is built HTTP/1.1-only with proxies disabled: with
//! reqwest's default `system-proxy` feature the client reads the macOS system
//! HTTP proxy and ignores its exception list, and environment proxies apply
//! to every client built without `no_proxy`, so a plaintext RPC request to
//! `127.0.0.1` went to the proxy instead of the node. HTTP/1.1 is pinned as
//! the wire order requires.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

use base64::Engine as _;
use r402_core::error::{Fault, FaultKind};
use r402_core::network::Network;
use serde_json::{Value, json};
use solana_address::Address;
use solana_hash::Hash;
use solana_signature::Signature;

use crate::provider::{
    Account, ChainError, Commitment, LatestBlockhash, Provider, Sent, SignatureStatus, Simulation,
    Submitter,
};
use crate::signer::Signer;

/// RPC client behavior bounds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RpcConfig {
    /// Per-call timeout.
    pub timeout: Duration,
    /// Idempotent read retry count.
    pub read_retries: u8,
    /// Maximum response body bytes.
    pub max_response_bytes: usize,
}

impl Default for RpcConfig {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(10),
            read_retries: 2,
            max_response_bytes: 1024 * 1024,
        }
    }
}

/// RPC construction or transport failure with endpoint and bodies removed.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct RpcError {
    message: String,
    retryable: bool,
}

impl RpcError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: false,
        }
    }

    fn retryable(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: true,
        }
    }
}

/// A redacted RPC endpoint. Display and Debug show only scheme, host and port.
#[derive(Clone)]
pub struct RpcEndpoint {
    url: String,
    shown: String,
}

impl RpcEndpoint {
    /// Parses an HTTP(S) endpoint. The input is never echoed in errors.
    ///
    /// # Errors
    /// Returns [`RpcError`] when the URL is not absolute HTTP(S) with a host.
    pub fn parse(text: &str) -> Result<Self, RpcError> {
        let url: reqwest::Url = text
            .parse()
            .map_err(|_| RpcError::new("rpc endpoint must be an absolute http or https URL"))?;
        if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
            return Err(RpcError::new(
                "rpc endpoint must be http or https with a host",
            ));
        }
        let mut shown = format!("{}://{}", url.scheme(), url.host_str().unwrap_or_default());
        if let Some(port) = url.port() {
            shown.push(':');
            shown.push_str(&port.to_string());
        }
        Ok(Self {
            url: text.to_owned(),
            shown,
        })
    }
}

impl fmt::Debug for RpcEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.shown)
    }
}

impl fmt::Display for RpcEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.shown)
    }
}

const UNKNOWN: u8 = 0;
const VERIFIED: u8 = 1;
const MISMATCH: u8 = 2;

struct Endpoint {
    url: String,
    shown: String,
    identity: AtomicU8,
}

/// A bounded JSON-RPC 2.0 client.
pub struct RpcClient {
    endpoints: Vec<Endpoint>,
    reference: String,
    http: reqwest::Client,
    config: RpcConfig,
}

impl fmt::Debug for RpcClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let endpoints = self
            .endpoints
            .iter()
            .map(|endpoint| endpoint.shown.clone())
            .collect::<Vec<_>>();
        f.debug_struct("RpcClient")
            .field("endpoints", &endpoints)
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

fn fault() -> Fault {
    Fault::new(FaultKind::Network, RpcError::new("solana rpc failed"))
}

fn chain_identity_fault() -> Fault {
    Fault::new(
        FaultKind::ChainIdentity,
        RpcError::new("endpoint serves a different chain than the configured network"),
    )
}

fn chain_identity(fault: &Fault) -> bool {
    fault.kind() == FaultKind::ChainIdentity
}

fn connect_error(fault: &Fault) -> bool {
    std::error::Error::source(fault)
        .and_then(|source| source.downcast_ref::<ConnectFault>())
        .is_some()
}

fn retryable_fault() -> Fault {
    Fault::new(
        FaultKind::Network,
        RpcError::retryable("solana rpc transport failed"),
    )
}

fn retryable_source(fault: &Fault) -> bool {
    std::error::Error::source(fault)
        .and_then(|source| source.downcast_ref::<RpcError>())
        .is_some_and(|error| error.retryable)
}

fn transport_fault(error: reqwest::Error) -> Fault {
    let timeout = error.is_timeout();
    let connect = error.is_connect();
    let _ = error.without_url();
    if timeout {
        Fault::new(
            FaultKind::Timeout,
            RpcError::retryable("solana rpc timed out"),
        )
    } else if connect {
        Fault::new(FaultKind::Network, ConnectFault)
    } else {
        retryable_fault()
    }
}

/// The connection to an endpoint was never established.
#[derive(Debug)]
struct ConnectFault;

impl fmt::Display for ConnectFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("endpoint connection failed")
    }
}

impl std::error::Error for ConnectFault {}

fn chain_error(value: &Value) -> ChainError {
    if value.get("InstructionError").is_some() {
        let pair = value
            .get("InstructionError")
            .and_then(Value::as_array)
            .map_or((0, None), |items| {
                let index = items
                    .first()
                    .and_then(Value::as_u64)
                    .and_then(|v| u8::try_from(v).ok())
                    .unwrap_or(0);
                let custom = items
                    .get(1)
                    .and_then(|v| v.get("Custom"))
                    .and_then(Value::as_u64)
                    .and_then(|v| u32::try_from(v).ok());
                (index, custom)
            });
        return ChainError::InstructionError {
            index: pair.0,
            custom: pair.1,
        };
    }
    if value.get("BlockhashNotFound").is_some() || value.as_str() == Some("BlockhashNotFound") {
        ChainError::BlockhashNotFound
    } else if value.get("AlreadyProcessed").is_some() || value.as_str() == Some("AlreadyProcessed")
    {
        ChainError::AlreadyProcessed
    } else if value.get("InsufficientFundsForFee").is_some()
        || value.as_str() == Some("InsufficientFundsForFee")
    {
        ChainError::InsufficientFundsForFee
    } else {
        ChainError::Other
    }
}

const fn commitment_name(commitment: Commitment) -> &'static str {
    match commitment {
        Commitment::Processed => "processed",
        Commitment::Confirmed => "confirmed",
        Commitment::Finalized => "finalized",
    }
}

fn commitment_value(value: Option<&str>) -> Commitment {
    match value {
        Some("finalized") => Commitment::Finalized,
        Some("confirmed") => Commitment::Confirmed,
        _ => Commitment::Processed,
    }
}

impl RpcClient {
    /// Creates a client for `network` over one or more endpoints.
    ///
    /// Every endpoint is fenced before its first use: one `getGenesisHash`
    /// request decides whether the endpoint serves the configured chain
    /// (its base58 text starts with the network reference). An endpoint
    /// answering a different chain is never used again; one whose identity
    /// cannot be established stays unused until a later attempt verifies it.
    /// The reqwest client is HTTP/1.1-only with proxies disabled.
    ///
    /// # Errors
    /// Returns [`RpcError`] when the endpoint list is empty, the network is
    /// not in the `solana` namespace, its reference is not exactly 32
    /// characters or the HTTP client cannot be built.
    pub fn new(
        network: &Network,
        endpoints: Vec<RpcEndpoint>,
        config: RpcConfig,
    ) -> Result<Self, RpcError> {
        if endpoints.is_empty() {
            return Err(RpcError::new("no rpc endpoint configured"));
        }
        if network.namespace() != "solana" {
            return Err(RpcError::new("network namespace is not solana"));
        }
        let reference = network.reference().to_owned();
        if reference.chars().count() != 32 {
            return Err(RpcError::new(
                "network reference is not exactly 32 characters",
            ));
        }
        let http = reqwest::Client::builder()
            .http1_only()
            .no_proxy()
            .build()
            .map_err(|_| RpcError::new("cannot build http client"))?;
        let endpoints = endpoints
            .into_iter()
            .map(|endpoint| Endpoint {
                url: endpoint.url,
                shown: endpoint.shown,
                identity: AtomicU8::new(UNKNOWN),
            })
            .collect();
        Ok(Self {
            endpoints,
            reference,
            http,
            config,
        })
    }

    /// Establishes the endpoint's chain identity before its first use. A
    /// mismatch is permanent and a chain identity fault; a transport or
    /// decode failure leaves the endpoint unknown and fails the attempt
    /// with that fault.
    async fn gate(&self, endpoint: &Endpoint) -> Result<(), Fault> {
        match endpoint.identity.load(Ordering::Acquire) {
            VERIFIED => Ok(()),
            MISMATCH => Err(chain_identity_fault()),
            _ => {
                let result = self.rpc_once(endpoint, "getGenesisHash", json!([])).await;
                match result {
                    Err(error) => Err(error),
                    Ok(value) => {
                        let text = value.as_str();
                        match text {
                            Some(hash) if hash.starts_with(&self.reference) => {
                                endpoint.identity.store(VERIFIED, Ordering::Release);
                                Ok(())
                            }
                            Some(_) => {
                                endpoint.identity.store(MISMATCH, Ordering::Release);
                                Err(chain_identity_fault())
                            }
                            None => Err(fault()),
                        }
                    }
                }
            }
        }
    }

    async fn rpc_once(
        &self,
        endpoint: &Endpoint,
        method: &str,
        params: Value,
    ) -> Result<Value, Fault> {
        let body = json!({"jsonrpc":"2.0","id":1,"method":method,"params":params});
        let mut response = self
            .http
            .post(&endpoint.url)
            .timeout(self.config.timeout)
            .json(&body)
            .send()
            .await
            .map_err(transport_fault)?;
        let status = response.status();
        if !status.is_success() {
            return Err(if status.is_server_error() || status.as_u16() == 429 {
                retryable_fault()
            } else {
                fault()
            });
        }
        let mut bytes = Vec::new();
        loop {
            let chunk = response.chunk().await.map_err(transport_fault)?;
            let Some(chunk) = chunk else { break };
            if bytes.len().saturating_add(chunk.len()) > self.config.max_response_bytes {
                return Err(fault());
            }
            bytes.extend_from_slice(&chunk);
        }
        let value: Value = serde_json::from_slice(&bytes).map_err(|_| fault())?;
        if let Some(error) = value.get("error") {
            return Err(RpcCallError {
                code: error.get("code").and_then(Value::as_i64).unwrap_or(0),
            }
            .into_fault());
        }
        value.get("result").cloned().ok_or_else(fault)
    }

    async fn read(&self, method: &str, params: Value) -> Result<Value, Fault> {
        let mut last_fault = None;
        for attempt in 0..=usize::from(self.config.read_retries) {
            let Some(endpoint) = self.endpoints.get(attempt % self.endpoints.len()) else {
                return Err(fault());
            };
            let result = match self.gate(endpoint).await {
                Ok(()) => self.rpc_once(endpoint, method, params.clone()).await,
                Err(error) => Err(error),
            };
            match result {
                Ok(value) => return Ok(value),
                Err(error) if retryable_source(&error) || chain_identity(&error) => {
                    last_fault = Some(error);
                    let nanos = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |duration| duration.subsec_nanos());
                    let base = 50_u64.saturating_add(u64::from(nanos % 200));
                    tokio::time::sleep(Duration::from_millis(
                        base.saturating_mul(u64::from((attempt + 1) as u8)),
                    ))
                    .await;
                }
                Err(error) => return Err(error),
            }
        }
        Err(last_fault.unwrap_or_else(fault))
    }

    /// Sends a signed transaction without client-side retries.
    ///
    /// # Errors
    /// Returns a fault for transport, timeout, malformed or unclassified answers.
    pub async fn send_transaction(
        &self,
        wire: &[u8],
        signature: &Signature,
    ) -> Result<Sent, Fault> {
        let encoded = base64::engine::general_purpose::STANDARD.encode(wire);
        let params = json!([encoded,{"encoding":"base64","skipPreflight":true,"preflightCommitment":"confirmed"}]);
        for endpoint in &self.endpoints {
            if self.gate(endpoint).await.is_err() {
                continue;
            }
            let result = self
                .rpc_once(endpoint, "sendTransaction", params.clone())
                .await;
            if let Err(error) = &result
                && connect_error(error)
            {
                continue;
            }
            return match result {
                Ok(value) if value.as_str() == Some(signature.to_string().as_str()) => {
                    Ok(Sent::Accepted)
                }
                Ok(_) => Err(fault()),
                Err(error) => {
                    if let Some(source) = std::error::Error::source(&error)
                        && let Some(call) = source.downcast_ref::<RpcCallError>()
                        && matches!(call.code, -32600 | -32602 | -32003 | -32013)
                    {
                        return Ok(Sent::Refused);
                    }
                    Err(error)
                }
            };
        }
        Ok(Sent::Refused)
    }
}

#[derive(Debug)]
struct RpcCallError {
    code: i64,
}

impl fmt::Display for RpcCallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "json-rpc error code {}", self.code)
    }
}

impl std::error::Error for RpcCallError {}

impl RpcCallError {
    fn into_fault(self) -> Fault {
        Fault::new(FaultKind::Network, self)
    }
}

impl Provider for RpcClient {
    fn account<'a>(
        &'a self,
        address: &'a Address,
    ) -> r402_core::BoxFuture<'a, Result<Option<Account>, Fault>> {
        Box::pin(async move {
            let params =
                json!([address.to_string(),{"encoding":"base64","commitment":"confirmed"}]);
            let result = self.read("getAccountInfo", params).await?;
            let account = result.get("value").cloned().unwrap_or(Value::Null);
            if account.is_null() {
                return Ok(None);
            }
            let owner_text = account
                .get("owner")
                .and_then(Value::as_str)
                .ok_or_else(fault)?;
            let owner = owner_text.parse().map_err(|_| fault())?;
            let lamports = account
                .get("lamports")
                .and_then(Value::as_u64)
                .ok_or_else(fault)?;
            let data_text = account
                .get("data")
                .and_then(Value::as_array)
                .and_then(|items| items.first())
                .and_then(Value::as_str)
                .ok_or_else(fault)?;
            let data = base64::engine::general_purpose::STANDARD
                .decode(data_text)
                .map_err(|_| fault())?;
            Ok(Some(Account {
                owner,
                lamports,
                data,
            }))
        })
    }

    fn latest_blockhash(&self) -> r402_core::BoxFuture<'_, Result<LatestBlockhash, Fault>> {
        Box::pin(async move {
            let result = self
                .read("getLatestBlockhash", json!([{"commitment":"processed"}]))
                .await?;
            let value = result.get("value").ok_or_else(fault)?;
            let blockhash: Hash = value
                .get("blockhash")
                .and_then(Value::as_str)
                .ok_or_else(fault)?
                .parse()
                .map_err(|_| fault())?;
            let last_valid_block_height = value
                .get("lastValidBlockHeight")
                .and_then(Value::as_u64)
                .ok_or_else(fault)?;
            Ok(LatestBlockhash {
                blockhash,
                last_valid_block_height,
            })
        })
    }

    fn block_height(&self, commitment: Commitment) -> r402_core::BoxFuture<'_, Result<u64, Fault>> {
        Box::pin(async move {
            self.read(
                "getBlockHeight",
                json!([{"commitment":commitment_name(commitment)}]),
            )
            .await?
            .as_u64()
            .ok_or_else(fault)
        })
    }

    fn simulate<'a>(
        &'a self,
        transaction: &'a [u8],
        sig_verify: bool,
    ) -> r402_core::BoxFuture<'a, Result<Simulation, Fault>> {
        Box::pin(async move {
            let encoded = base64::engine::general_purpose::STANDARD.encode(transaction);
            let params = json!([encoded,{"encoding":"base64","sigVerify":sig_verify,"replaceRecentBlockhash":false,"commitment":"processed"}]);
            let result = self.read("simulateTransaction", params).await?;
            let value = result.get("value").ok_or_else(fault)?;
            let error = value
                .get("err")
                .filter(|error| !error.is_null())
                .map(chain_error);
            Ok(Simulation { error })
        })
    }

    fn signature_status<'a>(
        &'a self,
        signature: &'a Signature,
    ) -> r402_core::BoxFuture<'a, Result<Option<SignatureStatus>, Fault>> {
        Box::pin(async move {
            let params = json!([[signature.to_string()],{"searchTransactionHistory":true}]);
            let result = self.read("getSignatureStatuses", params).await?;
            let status = result
                .get("value")
                .and_then(Value::as_array)
                .and_then(|items| items.first())
                .cloned()
                .unwrap_or(Value::Null);
            if status.is_null() {
                return Ok(None);
            }
            let commitment =
                commitment_value(status.get("confirmationStatus").and_then(Value::as_str));
            let error = status
                .get("err")
                .filter(|error| !error.is_null())
                .map(chain_error);
            Ok(Some(SignatureStatus { commitment, error }))
        })
    }

    fn genesis_hash(&self) -> r402_core::BoxFuture<'_, Result<Hash, Fault>> {
        Box::pin(async move {
            self.read("getGenesisHash", json!([]))
                .await?
                .as_str()
                .ok_or_else(fault)?
                .parse()
                .map_err(|_| fault())
        })
    }

    fn balance<'a>(&'a self, address: &'a Address) -> r402_core::BoxFuture<'a, Result<u64, Fault>> {
        Box::pin(async move {
            let result = self
                .read(
                    "getBalance",
                    json!([address.to_string(),{"commitment":"confirmed"}]),
                )
                .await?;
            result
                .get("value")
                .and_then(Value::as_u64)
                .ok_or_else(fault)
        })
    }
}

/// A submitter that signs with local signer objects and sends through RPC.
pub struct RpcSubmitter {
    rpc: Arc<RpcClient>,
    signers: Vec<Arc<dyn Signer>>,
    fee_payers: Vec<Address>,
}

impl fmt::Debug for RpcSubmitter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RpcSubmitter")
            .field("signers", &self.signers.len())
            .finish_non_exhaustive()
    }
}

impl RpcSubmitter {
    /// Creates a submitter.
    #[must_use]
    pub fn new(rpc: Arc<RpcClient>, signers: Vec<Arc<dyn Signer>>) -> Self {
        let fee_payers = signers.iter().map(|signer| *signer.address()).collect();
        Self {
            rpc,
            signers,
            fee_payers,
        }
    }
}

impl Submitter for RpcSubmitter {
    fn fee_payers(&self) -> &[Address] {
        &self.fee_payers
    }

    fn sign<'a>(
        &'a self,
        fee_payer: &'a Address,
        message: &'a [u8],
    ) -> r402_core::BoxFuture<'a, Result<Signature, Fault>> {
        Box::pin(async move {
            let signer = self
                .signers
                .iter()
                .find(|signer| signer.address() == fee_payer)
                .ok_or_else(|| Fault::bare(FaultKind::Network))?;
            signer
                .sign_message(message)
                .await
                .map_err(|error| Fault::new(FaultKind::Network, error))
        })
    }

    fn send<'a>(&'a self, transaction: &'a [u8]) -> r402_core::BoxFuture<'a, Result<Sent, Fault>> {
        Box::pin(async move {
            let decoded = wincode::deserialize_exact::<
                solana_transaction::versioned::VersionedTransaction,
            >(transaction)
            .map_err(|_| Fault::bare(FaultKind::Network))?;
            let signature = decoded
                .signatures
                .first()
                .copied()
                .ok_or_else(|| Fault::bare(FaultKind::Network))?;
            self.rpc.send_transaction(transaction, &signature).await
        })
    }
}

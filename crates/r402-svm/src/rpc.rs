//! Hand-written Solana JSON-RPC client over the injected HTTP transport seam.
//!
//! Endpoint display redacts credentials, paths and query strings. Responses
//! are size-limited, transport errors are classified without URL or body
//! details, reads have bounded backoff with endpoint failover, and sends iterate
//! endpoints in order with identical signed bytes. A connect failure or uncertain
//! send outcome tries the next endpoint; a later matching signature wins. A
//! definitive refusal is terminal only before any uncertain outcome, because
//! after one it proves nothing about earlier delivery. The first uncertain fault
//! is returned when no endpoint accepts. No endpoint is retried within one send.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

use base64::Engine as _;
use r402_core::entropy::Entropy;
use r402_core::error::{Fault, FaultKind};
use r402_core::network::Network;
use r402_core::time::Sleeper;
use r402_transport::{
    Endpoint, HttpTransport, Request as TransportRequest, TransportError, TransportErrorKind,
};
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
pub struct RpcConfig {
    /// Per-call timeout. 10 seconds is a reasonable value.
    pub timeout: Duration,
    /// Idempotent read retry count. 2 is a reasonable value.
    pub read_retries: u8,
    /// Maximum response body bytes. 1 MiB is a reasonable value.
    pub max_response_bytes: usize,
    /// Injected sleeper used for read backoff.
    pub sleeper: Arc<dyn Sleeper>,
    /// Injected full-jitter entropy.
    pub entropy: Arc<dyn Entropy>,
}

impl fmt::Debug for RpcConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RpcConfig")
            .field("timeout", &self.timeout)
            .field("read_retries", &self.read_retries)
            .field("max_response_bytes", &self.max_response_bytes)
            .finish_non_exhaustive()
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

const UNKNOWN: u8 = 0;
const VERIFIED: u8 = 1;
const MISMATCH: u8 = 2;

struct EndpointState {
    endpoint: Endpoint,
    identity: AtomicU8,
}

/// A bounded JSON-RPC 2.0 client.
pub struct RpcClient {
    endpoints: Vec<EndpointState>,
    reference: String,
    transport: Arc<dyn HttpTransport>,
    config: RpcConfig,
}

impl fmt::Debug for RpcClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let endpoints = self
            .endpoints
            .iter()
            .map(|endpoint| endpoint.endpoint.to_string())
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

async fn read_backoff(sleeper: &dyn Sleeper, entropy: &dyn Entropy, attempt: usize) {
    let mut bytes = [0_u8; 4];
    let random = if entropy.fill(&mut bytes).is_ok() {
        u32::from_be_bytes(bytes)
    } else {
        0
    };
    let base = 50_u64.saturating_add(u64::from(random % 200));
    let multiplier = u64::try_from(attempt.saturating_add(1)).unwrap_or(u64::MAX);
    sleeper
        .sleep(Duration::from_millis(base.saturating_mul(multiplier)))
        .await;
}

fn send_refusal(fault: &Fault) -> bool {
    let Some(source) = std::error::Error::source(fault) else {
        return false;
    };
    let Some(call) = source.downcast_ref::<RpcCallError>() else {
        return false;
    };
    matches!(call.code, -32600 | -32602 | -32003 | -32013)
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

fn remember_uncertain(uncertain: &mut Option<Fault>, error: Fault) {
    if uncertain.is_none() {
        *uncertain = Some(error);
    }
}

fn retryable_source(fault: &Fault) -> bool {
    std::error::Error::source(fault)
        .and_then(|source| source.downcast_ref::<RpcError>())
        .is_some_and(|error| error.retryable)
}

fn status_fault(status: u16) -> Fault {
    if (500..600).contains(&status) || status == 429 {
        retryable_fault()
    } else {
        fault()
    }
}

fn transport_fault(error: TransportError) -> Fault {
    if let Some(status) = error.status().filter(|status| !(200..300).contains(status)) {
        return status_fault(status);
    }
    match error.kind() {
        TransportErrorKind::Timeout => Fault::new(
            FaultKind::Timeout,
            RpcError::retryable("solana rpc timed out"),
        ),
        TransportErrorKind::Connect => Fault::new(FaultKind::Network, ConnectFault),
        TransportErrorKind::TooLarge => fault(),
        TransportErrorKind::Other => retryable_fault(),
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
    ///
    /// # Errors
    /// Returns [`RpcError`] when the endpoint list is empty, the network is
    /// not in the `solana` namespace, its reference is not exactly 32
    /// characters.
    pub fn new(
        network: &Network,
        endpoints: Vec<Endpoint>,
        transport: Arc<dyn HttpTransport>,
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
        let endpoints = endpoints
            .into_iter()
            .map(|endpoint| EndpointState {
                endpoint,
                identity: AtomicU8::new(UNKNOWN),
            })
            .collect();
        Ok(Self {
            endpoints,
            reference,
            transport,
            config,
        })
    }

    /// Establishes the endpoint's chain identity before its first use. A
    /// mismatch is permanent and a chain identity fault; a transport or
    /// decode failure leaves the endpoint unknown and fails the attempt
    /// with that fault.
    async fn gate(&self, endpoint: &EndpointState) -> Result<(), Fault> {
        match endpoint.identity.load(Ordering::Acquire) {
            VERIFIED => return Ok(()),
            MISMATCH => return Err(chain_identity_fault()),
            _ => {}
        }
        let value = self.rpc_once(endpoint, "getGenesisHash", json!([])).await?;
        let Some(hash) = value.as_str() else {
            return Err(fault());
        };
        if !hash.starts_with(&self.reference) {
            endpoint.identity.store(MISMATCH, Ordering::Release);
            return Err(chain_identity_fault());
        }
        endpoint.identity.store(VERIFIED, Ordering::Release);
        Ok(())
    }

    async fn rpc_once(
        &self,
        endpoint: &EndpointState,
        method: &str,
        params: Value,
    ) -> Result<Value, Fault> {
        let body = json!({"jsonrpc":"2.0","id":1,"method":method,"params":params});
        let body = serde_json::to_vec(&body).map_err(|_| fault())?;
        let response = self
            .transport
            .send(TransportRequest {
                url: endpoint.endpoint.url(),
                json_body: Some(&body),
                headers: &[],
                timeout: self.config.timeout,
                max_response_bytes: self.config.max_response_bytes,
            })
            .await
            .map_err(transport_fault)?;
        if !(200..300).contains(&response.status) {
            return Err(status_fault(response.status));
        }
        let bytes = response.body;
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
        let retries = usize::from(self.config.read_retries);
        let mut last_fault = None;
        for attempt in 0..=retries {
            let Some(endpoint) = self.endpoints.get(attempt % self.endpoints.len()) else {
                return Err(fault());
            };
            let result = match self.gate(endpoint).await {
                Ok(()) => self.rpc_once(endpoint, method, params.clone()).await,
                Err(error) => Err(error),
            };
            let error = match result {
                Ok(value) => return Ok(value),
                Err(error)
                    if !retryable_source(&error)
                        && !chain_identity(&error)
                        && !connect_error(&error) =>
                {
                    return Err(error);
                }
                Err(error) => error,
            };
            last_fault = Some(error);
            if attempt < retries {
                read_backoff(&*self.config.sleeper, &*self.config.entropy, attempt).await;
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
        let mut uncertain = None;
        for endpoint in &self.endpoints {
            if self.gate(endpoint).await.is_err() {
                continue;
            }
            let result = self
                .rpc_once(endpoint, "sendTransaction", params.clone())
                .await;
            match result {
                Ok(value) if value.as_str() == Some(signature.to_string().as_str()) => {
                    return Ok(Sent::Accepted);
                }
                Ok(_) => remember_uncertain(&mut uncertain, fault()),
                Err(error) if connect_error(&error) => {}
                Err(error) if send_refusal(&error) && uncertain.is_none() => {
                    return Ok(Sent::Refused);
                }
                Err(error) if send_refusal(&error) => {}
                Err(error) => remember_uncertain(&mut uncertain, error),
            }
        }
        uncertain.map_or_else(|| Ok(Sent::Refused), Err)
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

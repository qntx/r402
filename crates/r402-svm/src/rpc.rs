//! Hand-written Solana JSON-RPC client.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use r402_core::error::{Fault, FaultKind};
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

struct Endpoint(String);

impl fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

/// A bounded JSON-RPC 2.0 client.
pub struct RpcClient {
    endpoint: Endpoint,
    http: reqwest::Client,
    config: RpcConfig,
}

impl fmt::Debug for RpcClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RpcClient")
            .field("endpoint", &self.endpoint)
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

fn fault() -> Fault {
    Fault::new(FaultKind::Network, RpcError::new("solana rpc failed"))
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
    let _ = error.without_url();
    if timeout {
        Fault::new(
            FaultKind::Timeout,
            RpcError::retryable("solana rpc timed out"),
        )
    } else {
        retryable_fault()
    }
}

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
    /// Creates a client. The endpoint is never shown in errors or debug output.
    ///
    /// # Errors
    /// Returns [`RpcError`] when the URL or HTTP client is invalid.
    pub fn new(url: &str, config: RpcConfig) -> Result<Self, RpcError> {
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return Err(RpcError::new("rpc endpoint must be http or https"));
        }
        let http = reqwest::Client::builder()
            .build()
            .map_err(|_| RpcError::new("cannot build http client"))?;
        Ok(Self {
            endpoint: Endpoint(url.to_owned()),
            http,
            config,
        })
    }

    async fn rpc_once(&self, method: &str, params: Value) -> Result<Value, Fault> {
        let body = json!({"jsonrpc":"2.0","id":1,"method":method,"params":params});
        let mut response = self
            .http
            .post(&self.endpoint.0)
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
        let mut attempts = 0_u8;
        loop {
            match self.rpc_once(method, params.clone()).await {
                Ok(value) => return Ok(value),
                Err(error) if attempts < self.config.read_retries && retryable_source(&error) => {
                    attempts = attempts.saturating_add(1);
                    let nanos = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |duration| duration.subsec_nanos());
                    let base = 50_u64.saturating_add(u64::from(nanos % 200));
                    tokio::time::sleep(Duration::from_millis(
                        base.saturating_mul(u64::from(attempts)),
                    ))
                    .await;
                }
                Err(error) => return Err(error),
            }
        }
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
        match self.rpc_once("sendTransaction", params).await {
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
        }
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
            let params = json!([encoded,{"encoding":"base64","sigVerify":sig_verify,"replaceRecentBlockhash":false,"commitment":"confirmed"}]);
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

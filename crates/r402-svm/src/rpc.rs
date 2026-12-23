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
    Account, ChainError, Commitment, ConfirmedTokenBalance, ConfirmedTransactionEvidence,
    InnerInstruction, InnerInstructionGroup, LatestBlockhash, ParsedTransferChecked, Provider,
    Sent, SignatureStatus, Simulation, Submitter,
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

fn parse_index(value: Option<&Value>) -> Result<u8, Fault> {
    value
        .and_then(Value::as_u64)
        .and_then(|index| u8::try_from(index).ok())
        .ok_or_else(fault)
}

fn parse_address_text(text: Option<&str>) -> Result<Address, Fault> {
    text.ok_or_else(fault)?.parse().map_err(|_| fault())
}

fn parse_optional_address(value: Option<&Value>) -> Result<Option<Address>, Fault> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(parse_address_text(Some(text))?)),
        Some(_) => Err(fault()),
    }
}

fn direct_info_addresses(info: &Value) -> Vec<Address> {
    let mut accounts = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    let Some(object) = info.as_object() else {
        return accounts;
    };
    for value in object.values() {
        let values: &[Value] = value
            .as_array()
            .map_or_else(|| std::slice::from_ref(value), Vec::as_slice);
        for item in values {
            let Some(text) = item.as_str() else {
                continue;
            };
            if let Ok(address) = text.parse::<Address>()
                && seen.insert(address)
            {
                accounts.push(address);
            }
        }
    }
    accounts
}

fn parse_transfer_checked(parsed: &Value) -> Result<Option<ParsedTransferChecked>, Fault> {
    if parsed.get("type").and_then(Value::as_str) != Some("transferChecked") {
        return Ok(None);
    }
    let info = parsed.get("info").ok_or_else(fault)?;
    let amount_text = info
        .get("tokenAmount")
        .and_then(|token_amount| token_amount.get("amount"))
        .and_then(Value::as_str)
        .or_else(|| info.get("amount").and_then(Value::as_str))
        .ok_or_else(fault)?;
    let amount = amount_text.parse().map_err(|_| fault())?;
    let mint = parse_address_text(info.get("mint").and_then(Value::as_str))?;
    let destination = parse_address_text(info.get("destination").and_then(Value::as_str))?;
    let authority = parse_optional_address(info.get("authority"))?;
    let multisig_authority = parse_optional_address(info.get("multisigAuthority"))?;
    let ((Some(authority), None) | (None, Some(authority))) = (authority, multisig_authority)
    else {
        return Err(fault());
    };
    let source = parse_address_text(info.get("source").and_then(Value::as_str))?;
    if let Some(raw) = info.get("amount")
        && raw.as_str() != Some(amount_text)
    {
        return Err(fault());
    }
    Ok(Some(ParsedTransferChecked {
        source,
        amount,
        mint,
        destination,
        authority,
    }))
}

fn parse_inner_instruction(value: &Value) -> Result<InnerInstruction, Fault> {
    if let Some(parsed) = value.get("parsed") {
        if value.get("programIdIndex").is_some()
            || value.get("accounts").is_some()
            || value.get("data").is_some()
        {
            return Err(fault());
        }
        let program_id = parse_optional_address(value.get("programId"))?;
        if parsed.is_string() {
            return Ok(InnerInstruction::Parsed {
                program_id,
                accounts: Vec::new(),
                transfer_checked: None,
            });
        }
        if parsed.get("type").and_then(Value::as_str).is_none()
            || parsed.get("info").and_then(Value::as_object).is_none()
        {
            return Err(fault());
        }
        let info = parsed.get("info").ok_or_else(fault)?;
        let transfer_checked = parse_transfer_checked(parsed)?;
        let program = program_id.ok_or_else(fault)?;
        if program == crate::programs::ATA_PROGRAM
            && matches!(parsed["type"].as_str(), Some("create" | "createIdempotent"))
        {
            return Ok(InnerInstruction::Resolved {
                program_id: program,
                accounts: direct_info_addresses(info),
                data: vec![1],
            });
        }
        if matches!(
            program,
            crate::programs::TOKEN_PROGRAM | crate::programs::TOKEN_2022_PROGRAM
        ) && parsed["type"] == "transfer"
        {
            let source = parse_address_text(info["source"].as_str())?;
            let destination = parse_address_text(info["destination"].as_str())?;
            let amount = info["amount"]
                .as_str()
                .ok_or_else(fault)?
                .parse::<u64>()
                .map_err(|_| fault())?;
            let mut accounts = vec![source, destination];
            accounts.extend(direct_info_addresses(info));
            let mut data = vec![3];
            data.extend_from_slice(&amount.to_le_bytes());
            return Ok(InnerInstruction::Resolved {
                program_id: program,
                accounts,
                data,
            });
        }
        if program == crate::programs::SYSTEM_PROGRAM
            && matches!(
                parsed["type"].as_str(),
                Some("createAccount" | "transfer" | "allocate" | "assign")
            )
        {
            return parse_system(&parsed["type"], info);
        }
        return Ok(InnerInstruction::Parsed {
            program_id,
            accounts: direct_info_addresses(info),
            transfer_checked,
        });
    }

    if value.get("programIdIndex").is_some() {
        if value.get("programId").is_some() {
            return Err(fault());
        }
        let program_id_index = parse_index(value.get("programIdIndex"))?;
        let accounts = value
            .get("accounts")
            .and_then(Value::as_array)
            .ok_or_else(fault)?
            .iter()
            .map(|account| parse_index(Some(account)))
            .collect::<Result<Vec<_>, _>>()?;
        let data_text = value
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(fault)?;
        let data = bs58::decode(data_text).into_vec().map_err(|_| fault())?;
        return Ok(InnerInstruction::Compiled {
            program_id_index,
            accounts,
            data,
        });
    }

    let program_id = parse_optional_address(value.get("programId"))?.ok_or_else(fault)?;
    let accounts = value["accounts"]
        .as_array()
        .ok_or_else(fault)?
        .iter()
        .map(|v| parse_address_text(v.as_str()))
        .collect::<Result<_, _>>()?;
    let data = bs58::decode(value["data"].as_str().ok_or_else(fault)?)
        .into_vec()
        .map_err(|_| fault())?;
    Ok(InnerInstruction::Resolved {
        program_id,
        accounts,
        data,
    })
}

fn parse_system(kind: &Value, info: &Value) -> Result<InnerInstruction, Fault> {
    let addr = |name: &str| parse_address_text(info[name].as_str());
    let number = |name: &str| info[name].as_u64().map(u64::to_le_bytes).ok_or_else(fault);
    let (opcode, accounts) = match kind.as_str() {
        Some("createAccount") => (0u32, vec![addr("source")?, addr("newAccount")?]),
        Some("transfer") => (2, vec![addr("source")?, addr("destination")?]),
        Some("allocate") => (8, vec![addr("account")?]),
        Some("assign") => (1, vec![addr("account")?]),
        _ => return Err(fault()),
    };
    let mut data = opcode.to_le_bytes().to_vec();
    if matches!(opcode, 0 | 2) {
        data.extend_from_slice(&number("lamports")?);
    }
    if matches!(opcode, 0 | 8) {
        data.extend_from_slice(&number("space")?);
    }
    if matches!(opcode, 0 | 1) {
        data.extend_from_slice(addr("owner")?.as_ref());
    }
    Ok(InnerInstruction::Resolved {
        program_id: crate::programs::SYSTEM_PROGRAM,
        accounts,
        data,
    })
}

/// Normalizes the `innerInstructions` field of a simulation or transaction
/// metadata response.
///
/// `None` and null both mean unavailable; an array, including an empty one,
/// is authoritative evidence. Malformed shapes are endpoint faults rather
/// than payment rejections.
///
/// # Errors
/// Returns a network fault for malformed JSON values, invalid base58 data or
/// invalid addresses and indexes.
fn normalize_inner_instructions(
    value: Option<&Value>,
) -> Result<Option<Vec<InnerInstructionGroup>>, Fault> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let groups = value
        .as_array()
        .ok_or_else(fault)?
        .iter()
        .map(|group| {
            let index = parse_index(group.get("index"))?;
            let instructions = group
                .get("instructions")
                .and_then(Value::as_array)
                .ok_or_else(fault)?
                .iter()
                .map(parse_inner_instruction)
                .collect::<Result<Vec<_>, _>>()?;
            Ok(InnerInstructionGroup {
                index,
                instructions,
            })
        })
        .collect::<Result<Vec<_>, Fault>>()?;
    let mut seen_indexes = std::collections::BTreeSet::new();
    if groups.iter().any(|group| !seen_indexes.insert(group.index)) {
        return Err(fault());
    }
    Ok(Some(groups))
}

fn parse_loaded_addresses(meta: &Value, key: &str) -> Result<Vec<Address>, Fault> {
    let Some(loaded) = meta.get("loadedAddresses") else {
        return Ok(Vec::new());
    };
    if loaded.is_null() {
        return Ok(Vec::new());
    }
    let value = loaded.get(key).ok_or_else(fault)?;
    if value.is_null() {
        return Ok(Vec::new());
    }
    value
        .as_array()
        .ok_or_else(fault)?
        .iter()
        .map(|address| parse_address_text(address.as_str()))
        .collect()
}

fn validate_inner_indexes(
    groups: Option<&[InnerInstructionGroup]>,
    account_key_count: usize,
    instruction_count: usize,
) -> Result<(), Fault> {
    let Some(groups) = groups else {
        return Ok(());
    };
    if groups
        .iter()
        .any(|group| usize::from(group.index) >= instruction_count)
    {
        return Err(fault());
    }
    for instruction in groups.iter().flat_map(|group| group.instructions.iter()) {
        let InnerInstruction::Compiled {
            program_id_index,
            accounts,
            ..
        } = instruction
        else {
            continue;
        };
        if usize::from(*program_id_index) >= account_key_count
            || accounts
                .iter()
                .any(|index| usize::from(*index) >= account_key_count)
        {
            return Err(fault());
        }
    }
    Ok(())
}

fn parse_token_balances(
    value: Option<&Value>,
    account_key_count: usize,
) -> Result<Option<Vec<ConfirmedTokenBalance>>, Fault> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let rows = value
        .as_array()
        .ok_or_else(fault)?
        .iter()
        .map(|row| {
            let account_index = row
                .get("accountIndex")
                .and_then(Value::as_u64)
                .and_then(|index| u16::try_from(index).ok())
                .ok_or_else(fault)?;
            if usize::from(account_index) >= account_key_count {
                return Err(fault());
            }
            let mint = parse_address_text(row.get("mint").and_then(Value::as_str))?;
            let owner = parse_optional_address(row.get("owner"))?;
            let program = parse_optional_address(row.get("programId"))?;
            let amount_text = row
                .get("uiTokenAmount")
                .and_then(|amount| amount.get("amount"))
                .and_then(Value::as_str)
                .ok_or_else(fault)?;
            let amount = amount_text.parse().map_err(|_| fault())?;
            Ok(ConfirmedTokenBalance {
                account_index,
                mint,
                owner,
                program,
                amount,
            })
        })
        .collect::<Result<Vec<_>, Fault>>()?;
    Ok(Some(rows))
}

/// Parses normalized execution evidence from a base64 `getTransaction` result.
///
/// `Ok(None)` means the transaction or its metadata is unavailable. Malformed
/// evidence for an otherwise present transaction is an endpoint fault.
///
/// # Errors
/// Returns a network fault for malformed JSON values, transaction bytes,
/// addresses, indexes or token-balance rows.
fn parse_confirmed_transaction(
    signature: &Signature,
    result: &Value,
) -> Result<Option<ConfirmedTransactionEvidence>, Fault> {
    if result.is_null() {
        return Ok(None);
    }
    let meta = result.get("meta").cloned().unwrap_or(Value::Null);
    if meta.is_null() {
        return Ok(None);
    }
    if meta.get("err") != Some(&Value::Null) {
        return Err(fault());
    }
    let transaction_field = result
        .get("transaction")
        .and_then(Value::as_array)
        .ok_or_else(fault)?;
    if transaction_field.len() != 2
        || transaction_field.get(1).and_then(Value::as_str) != Some("base64")
    {
        return Err(fault());
    }
    let encoded = transaction_field
        .first()
        .and_then(Value::as_str)
        .ok_or_else(fault)?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|_| fault())?;
    let transaction =
        wincode::deserialize_exact::<solana_transaction::versioned::VersionedTransaction>(&bytes)
            .map_err(|_| fault())?;
    if wincode::serialize(&transaction).map_err(|_| fault())? != bytes
        || transaction.sanitize().is_err()
    {
        return Err(fault());
    }
    if transaction.signatures.first() != Some(signature) {
        return Err(fault());
    }
    let message_hash = transaction.verify_and_hash_message().map_err(|_| fault())?;
    let mut account_keys = transaction.message.static_account_keys().to_vec();
    let (expected_writable, expected_readonly) = transaction
        .message
        .address_table_lookups()
        .map_or((0, 0), |lookups| {
            lookups.iter().fold((0, 0), |(writable, readonly), lookup| {
                (
                    writable + lookup.writable_indexes.len(),
                    readonly + lookup.readonly_indexes.len(),
                )
            })
        });
    let writable = parse_loaded_addresses(&meta, "writable")?;
    let readonly = parse_loaded_addresses(&meta, "readonly")?;
    if writable.len() != expected_writable || readonly.len() != expected_readonly {
        return Err(fault());
    }
    account_keys.extend(writable);
    account_keys.extend(readonly);
    let inner_instructions = normalize_inner_instructions(meta.get("innerInstructions"))?;
    validate_inner_indexes(
        inner_instructions.as_deref(),
        account_keys.len(),
        transaction.message.instructions().len(),
    )?;
    let pre_token_balances =
        parse_token_balances(meta.get("preTokenBalances"), account_keys.len())?;
    let post_token_balances =
        parse_token_balances(meta.get("postTokenBalances"), account_keys.len())?;
    let pre_balances = meta
        .get("preBalances")
        .map(|v| {
            v.as_array()
                .filter(|v| v.len() == account_keys.len())
                .ok_or_else(fault)?
                .iter()
                .map(|n| n.as_u64().ok_or_else(fault))
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()?;
    Ok(Some(ConfirmedTransactionEvidence {
        slot: result["slot"].as_u64().ok_or_else(fault)?,
        message_hash,
        pre_balances,
        account_keys,
        inner_instructions,
        pre_token_balances,
        post_token_balances,
    }))
}

const fn commitment_name(commitment: Commitment) -> &'static str {
    match commitment {
        Commitment::Processed => "processed",
        Commitment::Confirmed => "confirmed",
        Commitment::Finalized => "finalized",
    }
}

fn status_error(err: &Value) -> Result<Option<ChainError>, Fault> {
    use solana_transaction::TransactionError;
    if err.is_null() {
        return Ok(None);
    }
    let typed: TransactionError = serde_json::from_value(err.clone()).map_err(|_| fault())?;
    // Neither a stale hash nor a previously processed signature proves failure.
    if matches!(
        typed,
        TransactionError::AlreadyProcessed | TransactionError::BlockhashNotFound
    ) {
        return Err(fault());
    }
    Ok(Some(chain_error(err)))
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
        inner_instructions: bool,
    ) -> r402_core::BoxFuture<'a, Result<Simulation, Fault>> {
        Box::pin(async move {
            let encoded = base64::engine::general_purpose::STANDARD.encode(transaction);
            let config = if inner_instructions {
                json!({"encoding":"base64","sigVerify":sig_verify,"replaceRecentBlockhash":false,"commitment":"processed","innerInstructions":true})
            } else {
                json!({"encoding":"base64","sigVerify":sig_verify,"replaceRecentBlockhash":false,"commitment":"processed"})
            };
            let params = json!([encoded, config]);
            let result = self.read("simulateTransaction", params).await?;
            let value = result.get("value").ok_or_else(fault)?;
            let err = value.get("err").ok_or_else(fault)?;
            if !err.is_null() {
                return Ok(Simulation {
                    error: Some(chain_error(err)),
                    units_consumed: value
                        .get("unitsConsumed")
                        .and_then(Value::as_u64)
                        .unwrap_or_default(),
                    inner_instructions: None,
                });
            }
            let inner_instructions = if inner_instructions {
                normalize_inner_instructions(value.get("innerInstructions"))?
            } else {
                None
            };
            Ok(Simulation {
                units_consumed: value
                    .get("unitsConsumed")
                    .and_then(Value::as_u64)
                    .ok_or_else(fault)?,
                error: None,
                inner_instructions,
            })
        })
    }

    fn confirmed_transaction<'a>(
        &'a self,
        signature: &'a Signature,
        commitment: Commitment,
    ) -> r402_core::BoxFuture<'a, Result<Option<ConfirmedTransactionEvidence>, Fault>> {
        Box::pin(async move {
            let level = commitment_name(commitment.max(Commitment::Confirmed));
            let params = json!([signature.to_string(),{
                "encoding":"base64","commitment":level,"maxSupportedTransactionVersion":0
            }]);
            let result = self.read("getTransaction", params).await?;
            parse_confirmed_transaction(signature, &result)
        })
    }

    fn signature_status<'a>(
        &'a self,
        signature: &'a Signature,
    ) -> r402_core::BoxFuture<'a, Result<Option<SignatureStatus>, Fault>> {
        Box::pin(async move {
            let params = json!([[signature.to_string()],{"searchTransactionHistory":true}]);
            let result = self.read("getSignatureStatuses", params).await?;
            let [status] = result
                .get("value")
                .and_then(Value::as_array)
                .ok_or_else(fault)?
                .as_slice()
            else {
                return Err(fault());
            };
            if status.is_null() {
                return Ok(None);
            }
            let commitment = match status.get("confirmationStatus").and_then(Value::as_str) {
                Some("finalized") => Commitment::Finalized,
                Some("confirmed") => Commitment::Confirmed,
                Some("processed") => Commitment::Processed,
                _ => return Err(fault()),
            };
            let error = status_error(status.get("err").ok_or_else(fault)?)?;
            Ok(Some(SignatureStatus {
                slot: status
                    .get("slot")
                    .and_then(Value::as_u64)
                    .ok_or_else(fault)?,
                commitment,
                error,
            }))
        })
    }

    fn minimum_balance(&self, space: u64) -> r402_core::BoxFuture<'_, Result<u64, Fault>> {
        Box::pin(async move {
            self.read(
                "getMinimumBalanceForRentExemption",
                json!([space,{"commitment":"confirmed"}]),
            )
            .await?
            .as_u64()
            .ok_or_else(fault)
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

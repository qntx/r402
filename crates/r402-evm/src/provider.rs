//! Narrow chain access used by verification and settlement.
//!
//! The trait deliberately exposes alloy primitive value types only. Fakes can
//! implement it without an Alloy RPC runtime; the JSON-RPC implementation
//! owns timeouts, retries, failover and redaction.

use alloy_primitives::{Address, B256, Bytes, U256};
use r402_core::BoxFuture;
use r402_core::error::Fault;

/// A contract call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallRequest {
    /// Caller address, when the call needs one.
    pub from: Option<Address>,
    /// Contract being called.
    pub to: Address,
    /// Calldata.
    pub data: Bytes,
}

/// The outcome of a read-only call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CallOutcome {
    /// Returned bytes.
    Success(Bytes),
    /// Revert data. Node error text is never propagated here.
    Reverted(Bytes),
}

/// One receipt log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Log {
    /// Emitting contract.
    pub address: Address,
    /// Indexed topics.
    pub topics: Vec<B256>,
    /// Log data.
    pub data: Bytes,
}

/// A transaction receipt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Receipt {
    /// Whether the transaction succeeded.
    pub status: bool,
    /// Transaction sender.
    pub from: Address,
    /// Transaction destination; absent for contract creation.
    pub to: Option<Address>,
    /// Block number containing it.
    pub block_number: u64,
    /// Bounded receipt logs.
    pub logs: Vec<Log>,
}

/// Current fee market data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FeeData {
    /// Latest base fee for EIP-1559 chains.
    pub base_fee: Option<u128>,
    /// Suggested priority fee.
    pub priority_fee: u128,
    /// Gas price for legacy chains.
    pub gas_price: u128,
}

/// A classified raw-transaction send outcome.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendOutcome {
    /// The node accepted the transaction, including an already-known exact
    /// transaction.
    Accepted,
    /// The node certainly did not accept it and it cannot land as sent.
    Rejected(SendRejection),
}

/// Why a node certainly rejected a raw transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendRejection {
    /// Nonce already used.
    NonceTooLow,
    /// Another transaction holds the nonce with a higher fee.
    ReplacementUnderpriced,
    /// The sender cannot pay gas.
    InsufficientFunds,
    /// Intrinsic gas is too low.
    IntrinsicGasTooLow,
    /// Gas exceeds the block limit.
    ExceedsBlockGasLimit,
    /// The fee cap is below the current base fee or otherwise underpriced.
    Underpriced,
    /// Sender or signature is invalid.
    InvalidSender,
    /// The transaction type is unsupported.
    UnsupportedType,
    /// The node's gas limit was reached.
    GasLimitReached,
    /// No configured endpoint could be reached; the transaction certainly was not sent.
    Unreachable,
}

/// Outcome of classifying one JSON-RPC error message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendMessage {
    /// The transaction is in the node's pool.
    Accepted,
    /// Certainly not accepted and cannot land.
    Rejected(SendRejection),
    /// Unknown outcome.
    Unknown,
}

/// Classifies a JSON-RPC send error message case-insensitively by substring.
/// Error code alone is deliberately not trusted; unknown text stays unknown.
#[must_use]
pub fn classify_send_message(message: &str) -> SendMessage {
    let m = message.to_ascii_lowercase();
    if m.contains("already known") || m.contains("known transaction") {
        return SendMessage::Accepted;
    }
    let rejection = if m.contains("nonce too low") {
        Some(SendRejection::NonceTooLow)
    } else if m.contains("replacement transaction underpriced") {
        Some(SendRejection::ReplacementUnderpriced)
    } else if m.contains("insufficient funds for gas * price + value") {
        Some(SendRejection::InsufficientFunds)
    } else if m.contains("intrinsic gas too low") {
        Some(SendRejection::IntrinsicGasTooLow)
    } else if m.contains("exceeds block gas limit") {
        Some(SendRejection::ExceedsBlockGasLimit)
    } else if m.contains("max fee per gas less than block base fee")
        || m.contains("fee cap less than block base fee")
        || m.contains("transaction underpriced")
    {
        Some(SendRejection::Underpriced)
    } else if m.contains("invalid sender") || m.contains("invalid signature") {
        Some(SendRejection::InvalidSender)
    } else if m.contains("tx type not supported") || m.contains("transaction type not supported") {
        Some(SendRejection::UnsupportedType)
    } else if m.contains("gas limit reached") {
        Some(SendRejection::GasLimitReached)
    } else {
        None
    };
    rejection.map_or(SendMessage::Unknown, SendMessage::Rejected)
}

/// Read access plus raw-transaction send. Every implementation method is one
/// bounded call; retry policy belongs to the RPC implementation.
pub trait Provider: Send + Sync {
    /// Bytecode at `address`; empty means no contract code.
    fn code(&self, address: Address) -> BoxFuture<'_, Result<Bytes, Fault>>;

    /// Executes a read-only call.
    fn call<'a>(&'a self, request: &'a CallRequest) -> BoxFuture<'a, Result<CallOutcome, Fault>>;

    /// Estimates gas, returning revert data when execution fails.
    fn estimate_gas<'a>(
        &'a self,
        request: &'a CallRequest,
    ) -> BoxFuture<'a, Result<Result<u64, Bytes>, Fault>>;

    /// Current fee data.
    fn fees(&self) -> BoxFuture<'_, Result<FeeData, Fault>>;

    /// Account nonce, either latest or pending.
    fn nonce(&self, account: Address, pending: bool) -> BoxFuture<'_, Result<u64, Fault>>;

    /// Broadcasts a signed raw transaction.
    fn send_raw<'a>(&'a self, raw: &'a Bytes) -> BoxFuture<'a, Result<SendOutcome, Fault>>;

    /// Transaction destination and input by hash, when known.
    fn transaction_input(
        &self,
        hash: B256,
    ) -> BoxFuture<'_, Result<Option<(Address, Bytes)>, Fault>>;

    /// Receipt by hash, when known.
    fn receipt(&self, hash: B256) -> BoxFuture<'_, Result<Option<Receipt>, Fault>>;

    /// Current chain head block number.
    fn block_number(&self) -> BoxFuture<'_, Result<u64, Fault>>;

    /// The chain id the endpoint serves.
    fn chain_id(&self) -> BoxFuture<'_, Result<u64, Fault>>;

    /// Account balance in wei at the latest block, full 256-bit value.
    fn balance(&self, account: Address) -> BoxFuture<'_, Result<U256, Fault>>;
}

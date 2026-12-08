//! Chain provider and transaction submitter traits.

use r402_core::BoxFuture;
use r402_core::error::Fault;
use solana_address::Address;
use solana_hash::Hash;
use solana_signature::Signature;

/// Commitment level of a chain answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Commitment {
    /// Processed by the node.
    Processed,
    /// Confirmed by the cluster.
    Confirmed,
    /// Finalized by the cluster.
    Finalized,
}

/// A chain account relevant to verification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Account {
    /// Program owning the account.
    pub owner: Address,
    /// Lamport balance.
    pub lamports: u64,
    /// Account data.
    pub data: Vec<u8>,
}

/// A recent blockhash and its last valid block height.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LatestBlockhash {
    /// The blockhash.
    pub blockhash: Hash,
    /// Last block height at which it is valid.
    pub last_valid_block_height: u64,
}

/// A typed chain failure, with upstream text deliberately removed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChainError {
    /// An instruction failed.
    InstructionError {
        /// Instruction index in the transaction.
        index: u8,
        /// Program-specific custom error, when present.
        custom: Option<u32>,
    },
    /// The blockhash was not found.
    BlockhashNotFound,
    /// The transaction was already processed.
    AlreadyProcessed,
    /// The fee payer could not pay the fee.
    InsufficientFundsForFee,
    /// Any other typed failure.
    Other,
}

/// A transaction simulation result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Simulation {
    /// The typed failure, when simulation failed.
    pub error: Option<ChainError>,
}

/// The observed status of a transaction signature.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SignatureStatus {
    /// Commitment currently reached.
    pub commitment: Commitment,
    /// The typed execution failure, when present.
    pub error: Option<ChainError>,
}

/// The result of submitting a transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sent {
    /// The node accepted the transaction for forwarding or processing.
    Accepted,
    /// The node certainly refused the transaction before accepting it.
    Refused,
}

/// Read-only chain access used by verification and settlement.
pub trait Provider: Send + Sync {
    /// Fetches one account.
    fn account<'a>(&'a self, address: &'a Address)
    -> BoxFuture<'a, Result<Option<Account>, Fault>>;

    /// Fetches the latest blockhash at processed commitment.
    fn latest_blockhash(&self) -> BoxFuture<'_, Result<LatestBlockhash, Fault>>;

    /// Fetches the block height at `commitment`.
    fn block_height(&self, commitment: Commitment) -> BoxFuture<'_, Result<u64, Fault>>;

    /// Simulates a wire transaction without replacing its blockhash.
    fn simulate<'a>(
        &'a self,
        transaction: &'a [u8],
        sig_verify: bool,
    ) -> BoxFuture<'a, Result<Simulation, Fault>>;

    /// Fetches a signature status, searching transaction history.
    fn signature_status<'a>(
        &'a self,
        signature: &'a Signature,
    ) -> BoxFuture<'a, Result<Option<SignatureStatus>, Fault>>;

    /// The genesis hash of the chain the endpoint serves.
    fn genesis_hash(&self) -> BoxFuture<'_, Result<Hash, Fault>>;

    /// Account balance in lamports at the confirmed commitment.
    fn balance<'a>(&'a self, address: &'a Address) -> BoxFuture<'a, Result<u64, Fault>>;
}

/// Signing and sending authority owned by the facilitator.
pub trait Submitter: Send + Sync {
    /// Every fee-payer address this submitter manages.
    fn fee_payers(&self) -> &[Address];

    /// Signs a raw message with `fee_payer`.
    fn sign<'a>(
        &'a self,
        fee_payer: &'a Address,
        message: &'a [u8],
    ) -> BoxFuture<'a, Result<Signature, Fault>>;

    /// Sends a fully signed wire transaction with preflight skipped.
    fn send<'a>(&'a self, transaction: &'a [u8]) -> BoxFuture<'a, Result<Sent, Fault>>;
}

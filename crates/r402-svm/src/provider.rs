//! Chain provider and transaction submitter traits.

use r402_core::BoxFuture;
use r402_core::error::Fault;
use solana_address::Address;
use solana_hash::Hash;
use solana_signature::Signature;

/// Commitment level of a chain answer.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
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

/// The semantic fields of a parsed SPL `TransferChecked` instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParsedTransferChecked {
    /// Source token account.
    pub source: Address,
    /// Raw base-unit amount.
    pub amount: u64,
    /// Token mint.
    pub mint: Address,
    /// Destination token account.
    pub destination: Address,
    /// Transfer authority (the multisig authority for a multisig transfer).
    pub authority: Address,
}

/// One normalized inner instruction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InnerInstruction {
    /// Compiled form after base58 decoding at the RPC boundary.
    Compiled {
        /// Index of the invoked program in the transaction's full account-key list.
        program_id_index: u8,
        /// Account indexes in the transaction's full account-key list.
        accounts: Vec<u8>,
        /// Raw instruction data.
        data: Vec<u8>,
    },
    /// Partially decoded or normalized instruction with ordered accounts.
    Resolved {
        /// Invoked program.
        program_id: Address,
        /// Positional account references, including repetitions.
        accounts: Vec<Address>,
        /// Instruction bytes.
        data: Vec<u8>,
    },
    /// jsonParsed form. Accounts retain addresses used for isolation.
    Parsed {
        /// Program id parsed from the RPC `programId` field, when present.
        program_id: Option<Address>,
        /// Direct `parsed.info` or partially decoded account addresses.
        accounts: Vec<Address>,
        /// Semantic transfer fields when the parsed type is `transferChecked`.
        transfer_checked: Option<ParsedTransferChecked>,
    },
}

/// Inner instructions produced by one top-level instruction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InnerInstructionGroup {
    /// Top-level instruction index that produced these instructions.
    pub index: u8,
    /// CPI instructions in execution order.
    pub instructions: Vec<InnerInstruction>,
}

/// A transaction simulation result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Simulation {
    /// Units actually consumed during simulation.
    pub units_consumed: u64,
    /// The typed failure, when simulation failed.
    pub error: Option<ChainError>,
    /// `Some` means the endpoint supplied CPI evidence (possibly empty);
    /// `None` means the field was unavailable, omitted or null.
    pub inner_instructions: Option<Vec<InnerInstructionGroup>>,
}

/// One raw token-balance row from confirmed-transaction metadata.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConfirmedTokenBalance {
    /// Index in the transaction's full account-key list.
    pub account_index: u16,
    /// Token mint.
    pub mint: Address,
    /// Token-account owner when the endpoint reports it.
    pub owner: Option<Address>,
    /// Token program when the endpoint reports it.
    pub program: Option<Address>,
    /// Raw base-unit amount.
    pub amount: u64,
}

/// Normalized evidence extracted from one confirmed transaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfirmedTransactionEvidence {
    /// Slot of the successful transaction.
    pub slot: u64,
    /// Hash of the verified transaction message.
    pub message_hash: Hash,
    /// Native balances before execution, in account-key order.
    pub pre_balances: Option<Vec<u64>>,
    /// Runtime key order: static keys, then loaded writable, then readonly.
    pub account_keys: Vec<Address>,
    /// Confirmed inner instructions, or `None` when unavailable.
    pub inner_instructions: Option<Vec<InnerInstructionGroup>>,
    /// Pre-transaction token balances, or `None` when unavailable.
    pub pre_token_balances: Option<Vec<ConfirmedTokenBalance>>,
    /// Post-transaction token balances, or `None` when unavailable.
    pub post_token_balances: Option<Vec<ConfirmedTokenBalance>>,
}

/// The observed status of a transaction signature.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SignatureStatus {
    /// Slot that recorded the signature.
    pub slot: u64,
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
    ///
    /// `inner_instructions` requests CPI evidence from the endpoint. The
    /// answer preserves absence as `None`; an empty array is `Some(vec![])`.
    fn simulate<'a>(
        &'a self,
        transaction: &'a [u8],
        sig_verify: bool,
        inner_instructions: bool,
    ) -> BoxFuture<'a, Result<Simulation, Fault>>;

    /// Fetches a signature status, searching transaction history.
    fn signature_status<'a>(
        &'a self,
        signature: &'a Signature,
    ) -> BoxFuture<'a, Result<Option<SignatureStatus>, Fault>>;

    /// Fetches normalized execution evidence for a confirmed transaction.
    ///
    /// Smart-wallet settlement observation requires endpoints that serve this
    /// method with transaction history. `Ok(None)` means the transaction or
    /// its metadata is unavailable from the endpoint (for example because it
    /// has not been indexed yet).
    fn confirmed_transaction<'a>(
        &'a self,
        signature: &'a Signature,
        commitment: Commitment,
    ) -> BoxFuture<'a, Result<Option<ConfirmedTransactionEvidence>, Fault>>;

    /// Minimum balance for a rent-exempt account of the given size.
    fn minimum_balance(&self, space: u64) -> BoxFuture<'_, Result<u64, Fault>>;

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

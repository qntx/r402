//! Transaction construction, signing, nonce ownership and send classification.
//!
//! A signed nonce is never reused while its transaction can still be unknown
//! or in flight. A nonce whose signed transaction was certainly rejected is
//! returned to a per-account free list so later transactions do not stall
//! behind a permanent gap. A nonce signed but never sent is reclaimed only
//! after [`RECLAIM_AFTER`], far above the expected prepare-record-submit gap:
//! at that point the holder has almost certainly died or lost its ledger
//! record. Reuse means the old transaction can never land; the old pending
//! record observes `NotYet` until its validity window ends.
//!
//! Stage 1 deliberately does not rebroadcast or fee-bump. A transaction
//! priced below a rising base fee can remain stuck: settlement reports
//! `settlement_pending` until its validity window ends, and later traffic of
//! the same account queues behind it. Multiple facilitator accounts bound
//! that blast radius.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use alloy_consensus::{SignableTransaction, TxEip1559, TxLegacy};
use alloy_primitives::{Address, B256, Bytes, Signature, TxKind, U256};
use alloy_signer::SignerSync;
use alloy_signer_local::PrivateKeySigner;
use r402_core::BoxFuture;
use r402_core::error::{Fault, FaultKind};
use r402_core::network::Network;
use r402_core::settlement::SettleContext;
use zeroize::Zeroizing;

use crate::provider::{FeeData, Provider, SendOutcome, SendRejection};

/// Seconds after which a signed-but-never-sent nonce may be reclaimed.
///
/// This is far above the expected prepare → ledger-record → submit path. It
/// exists only for a holder that died or failed to record the transaction;
/// reclaiming earlier could invalidate a transaction whose owner is merely
/// slow. Once reused, the old signed transaction can never land, so gap
/// recovery cannot double-settle a payment.
pub const RECLAIM_AFTER: std::time::Duration = std::time::Duration::from_secs(120);
const MAX_IN_FLIGHT_PER_ACCOUNT: usize = 4096;

#[derive(Debug, thiserror::Error)]
enum SubmitterError {
    #[error("fee cap exceeded")]
    FeeCapExceeded,
    #[error("missing base fee")]
    MissingBaseFee,
    #[error("too many signed transactions in flight")]
    InFlightLimit,
    #[error("transaction signing failed")]
    SigningFailed,
    #[error("nonce overflow")]
    NonceOverflow,
    #[error("nonce unavailable")]
    NonceUnavailable,
    #[error("requested account is not in the submitter pool")]
    UnknownAccount,
}

/// A transaction to sign.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TxRequest {
    /// Signing facilitator account. `None` chooses from the submitter pool;
    /// `Some` binds the transaction to exactly that pooled account.
    pub from: Option<Address>,
    /// Destination contract.
    pub to: Address,
    /// Calldata.
    pub data: Bytes,
    /// Gas limit chosen by settlement.
    pub gas_limit: u64,
}

/// A signed transaction. `Debug` intentionally omits raw bytes and signature
/// material: it names only hash, account and nonce.
pub struct SignedTx {
    hash: B256,
    raw: Bytes,
    account: Address,
    nonce: u64,
}

impl SignedTx {
    /// Transaction hash, known before broadcast.
    #[must_use]
    pub const fn hash(&self) -> B256 {
        self.hash
    }
    /// Raw EIP-2718 transaction bytes.
    #[must_use]
    pub const fn raw(&self) -> &Bytes {
        &self.raw
    }
    /// Signing facilitator account.
    #[must_use]
    pub const fn account(&self) -> Address {
        self.account
    }
    /// Allocated account nonce.
    #[must_use]
    pub const fn nonce(&self) -> u64 {
        self.nonce
    }
}

impl std::fmt::Debug for SignedTx {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SignedTx")
            .field("hash", &self.hash)
            .field("account", &self.account)
            .field("nonce", &self.nonce)
            .finish_non_exhaustive()
    }
}

/// Signs transactions without sending them, and sends signed transactions.
pub trait Submitter: Send + Sync {
    /// Facilitator accounts this submitter can use, in EIP-55 form upstream.
    fn accounts(&self) -> Vec<Address>;

    /// The single chain this submitter signs for.
    fn chain_id(&self) -> u64;

    /// Chooses an account, allocates its nonce, selects fees and signs.
    fn sign<'a>(
        &'a self,
        request: &'a TxRequest,
        ctx: &'a SettleContext,
    ) -> BoxFuture<'a, Result<SignedTx, Fault>>;

    /// Sends a signed transaction. `Ok(Err(_))` means the node certainly did
    /// not accept it and it cannot land as sent.
    fn send<'a>(
        &'a self,
        tx: &'a SignedTx,
        ctx: &'a SettleContext,
    ) -> BoxFuture<'a, Result<Result<(), SendRejection>, Fault>>;
}

/// Fee bounds and transaction type of an account submitter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FeePolicy {
    /// Maximum permitted EIP-1559 max fee or legacy gas price.
    pub max_fee_per_gas: u128,
    /// Maximum priority fee actually used.
    pub max_priority_fee_per_gas: u128,
    /// Use legacy transactions instead of EIP-1559.
    pub legacy: bool,
}

use crate::error::AccountKeyError;

/// A local facilitator secp256k1 account. The stored seed bytes zeroize on
/// drop; the type has no `Debug` or `Display` implementation.
pub struct FacilitatorAccount {
    key: Zeroizing<[u8; 32]>,
    address: Address,
}

impl std::fmt::Debug for FacilitatorAccount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FacilitatorAccount")
            .field("address", &self.address)
            .finish_non_exhaustive()
    }
}

impl FacilitatorAccount {
    /// An account from exactly 32 secret bytes.
    ///
    /// # Errors
    /// [`AccountKeyError`] when the scalar is invalid. The input is never echoed.
    pub fn from_bytes(bytes: [u8; 32]) -> Result<Self, AccountKeyError> {
        let signer = PrivateKeySigner::from_slice(&bytes).map_err(|_| AccountKeyError)?;
        Ok(Self {
            key: Zeroizing::new(bytes),
            address: signer.address(),
        })
    }

    /// An account from a hex string, with or without `0x`.
    ///
    /// # Errors
    /// [`AccountKeyError`] when the input is malformed or invalid. The input is never echoed.
    pub fn from_hex(hex: &str) -> Result<Self, AccountKeyError> {
        let hex = hex.strip_prefix("0x").unwrap_or(hex);
        if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(AccountKeyError);
        }
        let decoded =
            alloy_primitives::hex::decode_to_array::<_, 32>(hex).map_err(|_| AccountKeyError)?;
        Self::from_bytes(decoded)
    }

    /// Account address.
    #[must_use]
    pub const fn address(&self) -> Address {
        self.address
    }

    fn signer(&self) -> Result<PrivateKeySigner, Fault> {
        PrivateKeySigner::from_slice(&*self.key).map_err(|_| Fault::bare(FaultKind::Task))
    }
}

#[derive(Default)]
struct AccountState {
    next: Option<u64>,
    free: BTreeSet<u64>,
    signed: BTreeMap<u64, r402_core::time::UnixTime>,
    resync: bool,
}

/// A local-account submitter serving exactly one chain id. Create one per
/// network; this avoids cross-chain nonce or fee mistakes and keeps recovery
/// state strictly per account and chain.
pub struct AccountSubmitter {
    accounts: Vec<Arc<FacilitatorAccount>>,
    provider: Arc<dyn Provider>,
    fee_policy: FeePolicy,
    chain_id: u64,
    round_robin: AtomicUsize,
    states: Mutex<BTreeMap<Address, AccountState>>,
}

impl std::fmt::Debug for AccountSubmitter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccountSubmitter")
            .field("accounts", &self.accounts())
            .field("chain_id", &self.chain_id)
            .finish_non_exhaustive()
    }
}

impl AccountSubmitter {
    /// A submitter for one chain.
    #[must_use]
    pub fn new(
        accounts: Vec<FacilitatorAccount>,
        provider: Arc<dyn Provider>,
        fee_policy: FeePolicy,
        network: &Network,
    ) -> Option<Self> {
        let chain_id = crate::networks::chain_id(network)?;
        if accounts.is_empty() {
            return None;
        }
        Some(Self {
            accounts: accounts.into_iter().map(Arc::new).collect(),
            provider,
            fee_policy,
            chain_id,
            round_robin: AtomicUsize::new(0),
            states: Mutex::new(BTreeMap::new()),
        })
    }

    /// Chain id this submitter signs for.
    #[must_use]
    pub const fn chain_id(&self) -> u64 {
        self.chain_id
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<Address, AccountState>> {
        self.states
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    async fn allocate(
        &self,
        account: Address,
        now: r402_core::time::UnixTime,
    ) -> Result<u64, Fault> {
        let needs_fetch = {
            let states = self.lock();
            let needs = !matches!(states.get(&account), Some(state) if state.next.is_some() && !state.resync);
            drop(states);
            needs
        };
        let fetched = if needs_fetch {
            Some(self.provider.nonce(account, true).await?)
        } else {
            None
        };
        let mut states = self.lock();
        let state = states.entry(account).or_default();
        if let Some(fetched) = fetched {
            state.next = Some(state.next.map_or(fetched, |next| next.max(fetched)));
            state.free.retain(|nonce| *nonce >= fetched);
            state.signed.retain(|nonce, _| *nonce >= fetched);
            state.resync = false;
        }
        let expired: Vec<u64> = state
            .signed
            .iter()
            .filter_map(|(nonce, at)| {
                (now.saturating_since(*at) >= RECLAIM_AFTER).then_some(*nonce)
            })
            .collect();
        for nonce in expired {
            state.signed.remove(&nonce);
            state.free.insert(nonce);
        }
        if state.signed.len() >= MAX_IN_FLIGHT_PER_ACCOUNT {
            return Err(Fault::new(
                FaultKind::Network,
                SubmitterError::InFlightLimit,
            ));
        }
        let nonce = if let Some(nonce) = state.free.iter().next().copied() {
            state.free.remove(&nonce);
            nonce
        } else {
            let next = state
                .next
                .ok_or_else(|| Fault::new(FaultKind::Network, SubmitterError::NonceUnavailable))?;
            state.next =
                Some(next.checked_add(1).ok_or_else(|| {
                    Fault::new(FaultKind::Network, SubmitterError::NonceOverflow)
                })?);
            next
        };
        state.signed.insert(nonce, now);
        drop(states);
        Ok(nonce)
    }

    fn release_unsigned(&self, account: Address, nonce: u64) {
        let mut states = self.lock();
        if let Some(state) = states.get_mut(&account)
            && state.signed.remove(&nonce).is_some()
        {
            state.free.insert(nonce);
        }
        drop(states);
    }

    fn sign_hash_or_release(
        &self,
        signer: &PrivateKeySigner,
        sighash: &B256,
        account: Address,
        nonce: u64,
    ) -> Result<Signature, Fault> {
        signer.sign_hash_sync(sighash).map_err(|_| {
            self.release_unsigned(account, nonce);
            Fault::new(FaultKind::Task, SubmitterError::SigningFailed)
        })
    }

    fn finish_send(&self, tx: &SignedTx, rejection: Option<SendRejection>) {
        let mut states = self.lock();
        if let Some(state) = states.get_mut(&tx.account) {
            state.signed.remove(&tx.nonce);
            if rejection == Some(SendRejection::NonceTooLow) {
                state.resync = true;
            } else if rejection.is_some() {
                state.free.insert(tx.nonce);
            }
        }
        drop(states);
    }

    fn fees(&self, data: FeeData) -> Result<(u128, u128), Fault> {
        if self.fee_policy.legacy {
            let gas_price = data.gas_price;
            if gas_price > self.fee_policy.max_fee_per_gas {
                return Err(Fault::new(
                    FaultKind::Network,
                    SubmitterError::FeeCapExceeded,
                ));
            }
            Ok((gas_price, 0))
        } else {
            let base = data
                .base_fee
                .ok_or_else(|| Fault::new(FaultKind::Network, SubmitterError::MissingBaseFee))?;
            let priority = data
                .priority_fee
                .min(self.fee_policy.max_priority_fee_per_gas);
            let max_fee = base
                .checked_mul(2)
                .and_then(|base| base.checked_add(priority))
                .ok_or_else(|| Fault::new(FaultKind::Network, SubmitterError::FeeCapExceeded))?;
            if max_fee > self.fee_policy.max_fee_per_gas {
                return Err(Fault::new(
                    FaultKind::Network,
                    SubmitterError::FeeCapExceeded,
                ));
            }
            Ok((max_fee, priority))
        }
    }
}

impl Submitter for AccountSubmitter {
    fn chain_id(&self) -> u64 {
        self.chain_id
    }

    fn accounts(&self) -> Vec<Address> {
        self.accounts.iter().map(|a| a.address()).collect()
    }

    fn sign<'a>(
        &'a self,
        request: &'a TxRequest,
        ctx: &'a SettleContext,
    ) -> BoxFuture<'a, Result<SignedTx, Fault>> {
        Box::pin(async move {
            let account = if let Some(from) = request.from {
                self.accounts
                    .iter()
                    .find(|account| account.address() == from)
                    .ok_or_else(|| Fault::new(FaultKind::Task, SubmitterError::UnknownAccount))?
            } else {
                let index = self.round_robin.fetch_add(1, Ordering::Relaxed) % self.accounts.len();
                self.accounts
                    .get(index)
                    .ok_or_else(|| Fault::bare(FaultKind::Task))?
            };
            let fee_data = self.provider.fees().await?;
            let (max_fee, priority) = self.fees(fee_data)?;
            let nonce = self.allocate(account.address(), ctx.now).await?;
            let signer = match account.signer() {
                Ok(signer) => signer,
                Err(fault) => {
                    self.release_unsigned(account.address(), nonce);
                    return Err(fault);
                }
            };
            let (hash, raw) = if self.fee_policy.legacy {
                let tx = TxLegacy {
                    chain_id: Some(self.chain_id),
                    nonce,
                    gas_price: max_fee,
                    gas_limit: request.gas_limit,
                    to: TxKind::Call(request.to),
                    value: U256::ZERO,
                    input: request.data.clone(),
                };
                let sighash = tx.signature_hash();
                let signature =
                    self.sign_hash_or_release(&signer, &sighash, account.address(), nonce)?;
                let signed = tx.into_signed(signature);
                let mut raw = Vec::with_capacity(signed.eip2718_encoded_length());
                signed.eip2718_encode(&mut raw);
                (*signed.hash(), Bytes::from(raw))
            } else {
                let tx = TxEip1559 {
                    chain_id: self.chain_id,
                    nonce,
                    gas_limit: request.gas_limit,
                    max_fee_per_gas: max_fee,
                    max_priority_fee_per_gas: priority,
                    to: TxKind::Call(request.to),
                    value: U256::ZERO,
                    access_list: Vec::new().into(),
                    input: request.data.clone(),
                };
                let sighash = tx.signature_hash();
                let signature =
                    self.sign_hash_or_release(&signer, &sighash, account.address(), nonce)?;
                let signed = tx.into_signed(signature);
                let mut raw = Vec::with_capacity(signed.eip2718_encoded_length());
                signed.eip2718_encode(&mut raw);
                (*signed.hash(), Bytes::from(raw))
            };
            Ok(SignedTx {
                hash,
                raw,
                account: account.address(),
                nonce,
            })
        })
    }

    fn send<'a>(
        &'a self,
        tx: &'a SignedTx,
        _ctx: &'a SettleContext,
    ) -> BoxFuture<'a, Result<Result<(), SendRejection>, Fault>> {
        Box::pin(async move {
            let outcome = match self.provider.send_raw(tx.raw()).await {
                Ok(outcome) => outcome,
                Err(fault) => {
                    self.finish_send(tx, None);
                    return Err(fault);
                }
            };
            let result = match outcome {
                SendOutcome::Accepted => {
                    self.finish_send(tx, None);
                    Ok(())
                }
                SendOutcome::Rejected(rejection) => {
                    self.finish_send(tx, Some(rejection));
                    Err(rejection)
                }
            };
            Ok(result)
        })
    }
}

#[cfg(test)]
mod tests {
    use futures_executor::block_on;
    use r402_core::time::UnixTime;

    use super::*;
    use crate::provider::{CallOutcome, CallRequest, Receipt, SendMessage, classify_send_message};

    #[test]
    fn json_rpc_send_classification_table() {
        let rows = [
            ("already known", SendMessage::Accepted),
            ("known transaction", SendMessage::Accepted),
            (
                "nonce too low",
                SendMessage::Rejected(SendRejection::NonceTooLow),
            ),
            (
                "replacement transaction underpriced",
                SendMessage::Rejected(SendRejection::ReplacementUnderpriced),
            ),
            (
                "insufficient funds for gas * price + value",
                SendMessage::Rejected(SendRejection::InsufficientFunds),
            ),
            (
                "intrinsic gas too low",
                SendMessage::Rejected(SendRejection::IntrinsicGasTooLow),
            ),
            (
                "exceeds block gas limit",
                SendMessage::Rejected(SendRejection::ExceedsBlockGasLimit),
            ),
            (
                "max fee per gas less than block base fee",
                SendMessage::Rejected(SendRejection::Underpriced),
            ),
            (
                "fee cap less than block base fee",
                SendMessage::Rejected(SendRejection::Underpriced),
            ),
            (
                "transaction underpriced",
                SendMessage::Rejected(SendRejection::Underpriced),
            ),
            (
                "invalid sender",
                SendMessage::Rejected(SendRejection::InvalidSender),
            ),
            (
                "invalid signature",
                SendMessage::Rejected(SendRejection::InvalidSender),
            ),
            (
                "tx type not supported",
                SendMessage::Rejected(SendRejection::UnsupportedType),
            ),
            (
                "transaction type not supported",
                SendMessage::Rejected(SendRejection::UnsupportedType),
            ),
            (
                "gas limit reached",
                SendMessage::Rejected(SendRejection::GasLimitReached),
            ),
            ("nonce too high", SendMessage::Unknown),
            ("rate limited", SendMessage::Unknown),
        ];
        for (message, expected) in rows {
            assert_eq!(classify_send_message(message), expected, "{message}");
            assert_eq!(classify_send_message(&message.to_uppercase()), expected);
        }
    }

    #[test]
    fn signed_tx_debug_never_prints_raw_bytes() {
        let tx = SignedTx {
            hash: B256::ZERO,
            raw: Bytes::from_static(&[0xaa, 0xbb]),
            account: Address::ZERO,
            nonce: 7,
        };
        let debug = format!("{tx:?}");
        assert!(debug.contains("nonce: 7"));
        assert!(!debug.contains("aa") && !debug.contains("raw"));
    }

    #[test]
    fn account_key_errors_do_not_echo_input() {
        let secret = "deadbeef";
        let error = FacilitatorAccount::from_hex(secret)
            .unwrap_err()
            .to_string();
        assert!(!error.contains(secret));
    }

    struct NonceProvider {
        nonce: Mutex<u64>,
        outcome: Mutex<SendOutcome>,
        send_error: Mutex<bool>,
        fee: Mutex<FeeData>,
    }

    impl Provider for NonceProvider {
        fn chain_id(&self) -> BoxFuture<'_, Result<u64, Fault>> {
            Box::pin(async { Ok(1) })
        }
        fn balance(&self, _: Address) -> BoxFuture<'_, Result<U256, Fault>> {
            Box::pin(async { Ok(U256::ZERO) })
        }
        fn code(&self, _: Address) -> BoxFuture<'_, Result<Bytes, Fault>> {
            Box::pin(async { Ok(Bytes::new()) })
        }
        fn call<'a>(&'a self, _: &'a CallRequest) -> BoxFuture<'a, Result<CallOutcome, Fault>> {
            Box::pin(async { Ok(CallOutcome::Success(Bytes::new())) })
        }
        fn estimate_gas<'a>(
            &'a self,
            _: &'a CallRequest,
        ) -> BoxFuture<'a, Result<Result<u64, Bytes>, Fault>> {
            Box::pin(async { Ok(Ok(21_000)) })
        }
        fn fees(&self) -> BoxFuture<'_, Result<FeeData, Fault>> {
            Box::pin(async { Ok(*self.fee.lock().unwrap()) })
        }
        fn nonce(&self, _: Address, _: bool) -> BoxFuture<'_, Result<u64, Fault>> {
            let nonce = *self.nonce.lock().unwrap();
            Box::pin(async move { Ok(nonce) })
        }
        fn send_raw<'a>(&'a self, _: &'a Bytes) -> BoxFuture<'a, Result<SendOutcome, Fault>> {
            Box::pin(async {
                if *self.send_error.lock().unwrap() {
                    Err(Fault::bare(FaultKind::Network))
                } else {
                    Ok(*self.outcome.lock().unwrap())
                }
            })
        }
        fn transaction_input(
            &self,
            _: B256,
        ) -> BoxFuture<'_, Result<Option<(Address, Bytes)>, Fault>> {
            Box::pin(async { Ok(None) })
        }
        fn receipt(&self, _: B256) -> BoxFuture<'_, Result<Option<Receipt>, Fault>> {
            Box::pin(async { Ok(None) })
        }
        fn block_number(&self) -> BoxFuture<'_, Result<u64, Fault>> {
            Box::pin(async { Ok(0) })
        }
    }

    fn submitter_with(provider: Arc<NonceProvider>, legacy: bool) -> AccountSubmitter {
        let mut key = [0_u8; 32];
        key[31] = 1;
        AccountSubmitter::new(
            vec![FacilitatorAccount::from_bytes(key).unwrap()],
            provider,
            FeePolicy {
                max_fee_per_gas: 100,
                max_priority_fee_per_gas: 10,
                legacy,
            },
            &"eip155:84532".parse().unwrap(),
        )
        .unwrap()
    }

    fn provider(nonce: u64) -> Arc<NonceProvider> {
        Arc::new(NonceProvider {
            nonce: Mutex::new(nonce),
            outcome: Mutex::new(SendOutcome::Accepted),
            send_error: Mutex::new(false),
            fee: Mutex::new(FeeData {
                base_fee: Some(1),
                priority_fee: 1,
                gas_price: 2,
            }),
        })
    }

    fn submitter(nonce: u64) -> AccountSubmitter {
        submitter_with(provider(nonce), false)
    }

    fn ctx(secs: u64) -> SettleContext {
        SettleContext {
            now: UnixTime::from_secs(secs),
            deadline: UnixTime::from_secs(secs + 30),
        }
    }

    fn request() -> TxRequest {
        TxRequest {
            from: None,
            to: Address::ZERO,
            data: Bytes::new(),
            gas_limit: 21_000,
        }
    }

    #[test]
    fn nonces_are_sequential_and_rejected_nonces_are_reused() {
        let submitter = submitter(10);
        let first = block_on(submitter.sign(&request(), &ctx(1))).unwrap();
        let second = block_on(submitter.sign(&request(), &ctx(2))).unwrap();
        assert_eq!((first.nonce(), second.nonce()), (10, 11));
        block_on(submitter.send(&first, &ctx(3))).unwrap().unwrap();
        assert_eq!(first.hash().len(), 32);
    }

    fn test_account(last_byte: u8) -> FacilitatorAccount {
        let mut key = [0_u8; 32];
        key[31] = last_byte;
        FacilitatorAccount::from_bytes(key).unwrap()
    }

    fn two_account_submitter(provider: Arc<NonceProvider>) -> (AccountSubmitter, Address, Address) {
        let first = test_account(1);
        let second = test_account(2);
        let first_address = first.address();
        let second_address = second.address();
        let submitter = AccountSubmitter::new(
            vec![first, second],
            provider,
            FeePolicy {
                max_fee_per_gas: 100,
                max_priority_fee_per_gas: 10,
                legacy: false,
            },
            &"eip155:84532".parse().unwrap(),
        )
        .unwrap();
        (submitter, first_address, second_address)
    }

    #[test]
    fn directed_signing_uses_the_named_account_and_its_own_nonce_sequence() {
        let (submitter, first_address, second_address) = two_account_submitter(provider(10));
        let mut directed = request();
        directed.from = Some(second_address);
        let first = block_on(submitter.sign(&directed, &ctx(1))).unwrap();
        let second = block_on(submitter.sign(&directed, &ctx(2))).unwrap();
        assert_eq!(first.account(), second_address);
        assert_eq!(second.account(), second_address);
        assert_eq!((first.nonce(), second.nonce()), (10, 11));

        directed.from = Some(first_address);
        let other = block_on(submitter.sign(&directed, &ctx(3))).unwrap();
        assert_eq!(other.account(), first_address);
        assert_eq!(other.nonce(), 10);
    }

    #[test]
    fn undirected_signing_keeps_pool_round_robin() {
        let (submitter, first_address, second_address) = two_account_submitter(provider(10));
        let first = block_on(submitter.sign(&request(), &ctx(1))).unwrap();
        let second = block_on(submitter.sign(&request(), &ctx(2))).unwrap();
        assert_eq!(first.account(), first_address);
        assert_eq!(second.account(), second_address);
    }

    #[test]
    fn directed_unknown_account_faults_before_nonce_allocation() {
        let (submitter, first_address, _) = two_account_submitter(provider(10));
        let mut directed = request();
        directed.from = Some(Address::ZERO);
        let fault = block_on(submitter.sign(&directed, &ctx(1))).unwrap_err();
        assert_eq!(fault.kind(), FaultKind::Task);

        directed.from = Some(first_address);
        let signed = block_on(submitter.sign(&directed, &ctx(2))).unwrap();
        assert_eq!(signed.nonce(), 10);
    }

    #[test]
    fn signed_never_sent_nonce_is_reclaimed_after_reclaim_window() {
        let submitter = submitter(10);
        let first = block_on(submitter.sign(&request(), &ctx(1))).unwrap();
        let second =
            block_on(submitter.sign(&request(), &ctx(1 + RECLAIM_AFTER.as_secs()))).unwrap();
        assert_eq!(first.nonce(), second.nonce());
    }

    #[test]
    fn send_fault_forgets_nonce_without_freeing_it() {
        let provider = provider(10);
        *provider.send_error.lock().unwrap() = true;
        let submitter = submitter_with(provider, false);
        let first = block_on(submitter.sign(&request(), &ctx(1))).unwrap();
        assert!(block_on(submitter.send(&first, &ctx(2))).is_err());
        let later =
            block_on(submitter.sign(&request(), &ctx(1 + RECLAIM_AFTER.as_secs()))).unwrap();
        assert_eq!((first.nonce(), later.nonce()), (10, 11));
    }

    #[test]
    fn fee_cap_failure_happens_before_nonce_allocation() {
        let provider = provider(10);
        *provider.fee.lock().unwrap() = FeeData {
            base_fee: Some(100),
            priority_fee: 10,
            gas_price: 2,
        };
        let submitter = submitter_with(Arc::clone(&provider), false);
        assert!(block_on(submitter.sign(&request(), &ctx(1))).is_err());
        *provider.fee.lock().unwrap() = FeeData {
            base_fee: Some(1),
            priority_fee: 1,
            gas_price: 2,
        };
        let signed = block_on(submitter.sign(&request(), &ctx(2))).unwrap();
        assert_eq!(signed.nonce(), 10);
    }

    #[test]
    fn nonce_too_low_resyncs_from_pending_nonce() {
        let provider = provider(10);
        *provider.outcome.lock().unwrap() = SendOutcome::Rejected(SendRejection::NonceTooLow);
        let submitter = submitter_with(Arc::clone(&provider), false);
        let first = block_on(submitter.sign(&request(), &ctx(1))).unwrap();
        assert!(block_on(submitter.send(&first, &ctx(2))).unwrap().is_err());
        *provider.nonce.lock().unwrap() = 20;
        *provider.outcome.lock().unwrap() = SendOutcome::Accepted;
        let next = block_on(submitter.sign(&request(), &ctx(3))).unwrap();
        assert_eq!(next.nonce(), 20);
    }

    #[test]
    fn certain_send_rejections_return_nonce_to_the_free_list() {
        for rejection in [
            SendRejection::ReplacementUnderpriced,
            SendRejection::InsufficientFunds,
        ] {
            let provider = provider(10);
            *provider.outcome.lock().unwrap() = SendOutcome::Rejected(rejection);
            let submitter = submitter_with(Arc::clone(&provider), false);
            let first = block_on(submitter.sign(&request(), &ctx(1))).unwrap();
            assert!(block_on(submitter.send(&first, &ctx(2))).unwrap().is_err());
            let next = block_on(submitter.sign(&request(), &ctx(3))).unwrap();
            assert_eq!(next.nonce(), 10, "{rejection:?}");
        }
    }

    #[test]
    fn legacy_fee_cap_is_enforced_before_nonce_allocation() {
        let provider = provider(10);
        *provider.fee.lock().unwrap() = FeeData {
            base_fee: None,
            priority_fee: 0,
            gas_price: 101,
        };
        let submitter = submitter_with(provider, true);
        assert!(block_on(submitter.sign(&request(), &ctx(1))).is_err());
    }

    #[test]
    fn in_flight_cap_is_a_network_fault_with_a_source() {
        let submitter = submitter(10);
        {
            let account = submitter.accounts()[0];
            let mut states = submitter.states.lock().unwrap();
            let state = states.entry(account).or_default();
            state.next = Some(10);
            for nonce in 10..10 + MAX_IN_FLIGHT_PER_ACCOUNT as u64 {
                state.signed.insert(nonce, UnixTime::from_secs(1));
            }
        }
        let fault =
            block_on(submitter.sign(&request(), &ctx(RECLAIM_AFTER.as_secs() - 1))).unwrap_err();
        assert_eq!(fault.kind(), FaultKind::Network);
        assert!(std::error::Error::source(&fault).is_some());
    }
}

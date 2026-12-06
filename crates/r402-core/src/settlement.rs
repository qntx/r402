//! The chain half of settlement ([`Settlement`]) and the idempotency
//! ledger ([`SettlementLedger`]) the state machine of [`crate::settle`]
//! drives.

use std::time::Duration;

use crate::BoxFuture;
use crate::amount::Amount;
use crate::error::{Fault, FaultKind, Rejection};
use crate::time::UnixTime;
use crate::wire::PaymentRequest;

/// The idempotency key of one payment, e.g. chain, asset, payer and nonce
/// for EIP-3009. Mechanisms include their scheme and network so keys of
/// different mechanisms never collide.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SettlementKey(String);

impl SettlementKey {
    /// A key from its canonical string form.
    #[must_use]
    pub fn new(key: impl Into<String>) -> Self {
        Self(key.into())
    }

    /// The canonical string form.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A reference to a broadcast transaction (hash or signature) as it
/// appears in `SettleResponse.transaction`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TxRef(String);

impl TxRef {
    /// A transaction reference; must not be empty.
    #[must_use]
    pub fn new(tx: impl Into<String>) -> Self {
        Self(tx.into())
    }

    /// The reference as written on the wire.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A transaction that left the facilitator.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Broadcast {
    /// The transaction reference.
    pub tx: TxRef,
    /// The payer, when the mechanism knows it.
    pub payer: Option<String>,
}

/// One bounded look at a broadcast transaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Observation {
    /// Not final yet.
    NotYet,
    /// Final and successful.
    Confirmed {
        /// Amount actually settled, where the scheme reports one.
        amount: Option<Amount>,
    },
    /// Final and failed.
    Failed(Rejection),
}

/// The final result of a settlement, kept by the ledger for idempotent
/// replay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SettledOutcome {
    /// The transaction confirmed.
    Confirmed {
        /// The transaction.
        broadcast: Broadcast,
        /// Amount actually settled, where the scheme reports one.
        amount: Option<Amount>,
    },
    /// The transaction failed on chain.
    Failed {
        /// The transaction.
        broadcast: Broadcast,
        /// Why it failed.
        rejection: Rejection,
    },
}

/// Inputs of the [`Settlement`] steps.
#[derive(Clone, Copy, Debug)]
pub struct SettleContext {
    /// The current time.
    pub now: UnixTime,
    /// The settle deadline; implementations bound their own calls by it.
    pub deadline: UnixTime,
}

/// The chain-specific steps of settlement. The state machine of
/// [`crate::settle`] owns ordering, idempotency and deadlines.
pub trait Settlement: Send + Sync {
    /// The idempotency key of the payment.
    ///
    /// # Errors
    ///
    /// A [`Rejection`] when the payload is malformed for this mechanism.
    fn key(&self, request: &PaymentRequest) -> Result<SettlementKey, Rejection>;

    /// The instant after which this payment can no longer land on chain
    /// (EIP-3009 `validBefore`, an SVM blockhash expiry). The ledger keeps
    /// the key at least until then, so an unknown broadcast can never be
    /// repeated while it could still land.
    ///
    /// # Errors
    ///
    /// A [`Rejection`] when the payload is malformed for this mechanism.
    fn valid_until(&self, request: &PaymentRequest) -> Result<UnixTime, Rejection>;

    /// Re-checks the payment, then builds, signs and broadcasts it, and
    /// returns as soon as the transaction is broadcast. Must return within
    /// a bound of its own.
    ///
    /// Return a [`Rejection`] only when no transaction left the process. A
    /// [`Fault`] means the broadcast state is unknown: the key then stays
    /// reserved until its TTL.
    fn broadcast<'a>(
        &'a self,
        request: &'a PaymentRequest,
        ctx: &'a SettleContext,
    ) -> BoxFuture<'a, Result<Result<Broadcast, Rejection>, Fault>>;

    /// One bounded observation of a broadcast transaction. Dropping the
    /// future must be harmless.
    fn observe<'a>(
        &'a self,
        tx: &'a TxRef,
        ctx: &'a SettleContext,
    ) -> BoxFuture<'a, Result<Observation, Fault>>;
}

/// Exclusive ownership of a reserved key, handed out by
/// [`SettlementLedger::reserve`].
///
/// A lease whose reservation expired and
/// was taken over is refused by every later ledger call, so a stale holder
/// can never release or overwrite the new holder's state.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Lease {
    key: SettlementKey,
    token: u64,
}

impl Lease {
    /// A lease for `key`; `token` must be unique per reservation of the
    /// key within the ledger.
    #[must_use]
    pub const fn new(key: SettlementKey, token: u64) -> Self {
        Self { key, token }
    }

    /// The reserved key.
    #[must_use]
    pub const fn key(&self) -> &SettlementKey {
        &self.key
    }

    /// The ledger's token for this reservation.
    #[must_use]
    pub const fn token(&self) -> u64 {
        self.token
    }
}

/// What [`SettlementLedger::reserve`] found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reservation {
    /// The key was free and is now reserved by the caller.
    Acquired(Lease),
    /// Another settle holds the key and has not recorded a broadcast.
    InFlight,
    /// A transaction was broadcast for this key and its outcome is not
    /// known; the caller may observe it and complete the lease.
    Pending {
        /// The holder's lease, shared with the reconciling caller.
        lease: Lease,
        /// The broadcast transaction.
        broadcast: Broadcast,
    },
    /// The payment is settled; this is its outcome.
    Settled(SettledOutcome),
}

/// Why a ledger call failed.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum LedgerError {
    /// The ledger cannot be reached or refused the operation.
    #[error("ledger unavailable: {0}")]
    Unavailable(String),
    /// The ledger is at capacity; it refuses new keys instead of evicting
    /// live ones.
    #[error("ledger is full")]
    Full,
    /// The lease is no longer valid: its reservation expired or was taken
    /// over.
    #[error("lease is no longer valid")]
    LeaseLost,
    /// The operation does not apply to the key's state (a release after a
    /// broadcast, a second broadcast, a different outcome).
    #[error("operation conflicts with the recorded state")]
    Conflict,
}

impl From<LedgerError> for Fault {
    fn from(error: LedgerError) -> Self {
        Self::new(FaultKind::Ledger, error)
    }
}

/// The idempotency ledger shared by every process serving `/settle`.
///
/// Implementations make each call atomic with respect to every other call
/// on the same key, across processes, and fail closed: when the ledger is
/// unavailable the call returns an error, never a guess.
pub trait SettlementLedger: Send + Sync {
    /// Reserves `key` for `ttl` if it is free (or its previous entry
    /// expired), otherwise reports its state.
    fn reserve<'a>(
        &'a self,
        key: &'a SettlementKey,
        ttl: Duration,
    ) -> BoxFuture<'a, Result<Reservation, LedgerError>>;

    /// Records that the lease holder broadcast a transaction.
    fn record_broadcast<'a>(
        &'a self,
        lease: &'a Lease,
        broadcast: &'a Broadcast,
    ) -> BoxFuture<'a, Result<(), LedgerError>>;

    /// Stores the final outcome for idempotent replay until the
    /// reservation's TTL ends.
    fn complete<'a>(
        &'a self,
        lease: &'a Lease,
        outcome: &'a SettledOutcome,
    ) -> BoxFuture<'a, Result<(), LedgerError>>;

    /// Frees a reservation for which nothing was broadcast.
    fn release<'a>(&'a self, lease: &'a Lease) -> BoxFuture<'a, Result<(), LedgerError>>;
}

//! The chain half of settlement ([`Settlement`]) and the idempotency
//! ledger ([`SettlementLedger`]) the state machine of [`crate::settle`]
//! drives.

use std::any::Any;
use std::time::Duration;

use crate::BoxFuture;
use crate::amount::Amount;
use crate::error::{Fault, FaultKind, Rejection};
use crate::limits::MAX_ID_BYTES;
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

/// A reference to a transaction (hash or signature) as it appears in
/// `SettleResponse.transaction`: non-empty and at most
/// [`MAX_ID_BYTES`] long, so every response naming it decodes.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TxRef(String);

/// Why a string is not a transaction reference.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum TxRefError {
    /// The reference is empty.
    #[error("transaction reference is empty")]
    Empty,
    /// The reference is longer than [`MAX_ID_BYTES`].
    #[error("transaction reference exceeds {MAX_ID_BYTES} bytes")]
    TooLong,
}

impl TxRef {
    /// A transaction reference.
    ///
    /// # Errors
    ///
    /// A [`TxRefError`] when `tx` is empty or longer than
    /// [`MAX_ID_BYTES`].
    pub fn new(tx: impl Into<String>) -> Result<Self, TxRefError> {
        let tx = tx.into();
        if tx.is_empty() {
            Err(TxRefError::Empty)
        } else if tx.len() > MAX_ID_BYTES {
            Err(TxRefError::TooLong)
        } else {
            Ok(Self(tx))
        }
    }

    /// The reference as written on the wire.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The transaction of a settlement, known before it is sent: an EVM
/// transaction hash after signing, a Solana first signature.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Broadcast {
    /// The transaction reference.
    pub tx: TxRef,
    /// The payer, when the mechanism knows it.
    pub payer: Option<String>,
}

/// A signed transaction ready to send, from [`Settlement::prepare`].
///
/// It carries the [`Broadcast`] the ledger records before anything is
/// sent, and a payload only the mechanism that prepared it reads in
/// [`Settlement::submit`] (typically its signed transaction). The payload
/// is an [`Any`] value rather than bytes: the mechanism keeps its own
/// typed transaction without encoding and re-parsing it, and nothing can
/// serialise, store or print it by accident (it is never written to the
/// ledger, and `Debug` shows only the broadcast). It is `Sync` because
/// [`Settlement::submit`] borrows it across awaits of a `Send` future.
pub struct Prepared {
    broadcast: Broadcast,
    payload: Box<dyn Any + Send + Sync>,
}

impl Prepared {
    /// A prepared transaction named by `broadcast`, carrying the
    /// mechanism's `payload`.
    #[must_use]
    pub fn new(broadcast: Broadcast, payload: impl Any + Send + Sync) -> Self {
        Self {
            broadcast,
            payload: Box::new(payload),
        }
    }

    /// The transaction reference and payer.
    #[must_use]
    pub const fn broadcast(&self) -> &Broadcast {
        &self.broadcast
    }

    /// The payload, if it is a `T`.
    #[must_use]
    pub fn payload<T: Any>(&self) -> Option<&T> {
        self.payload.downcast_ref()
    }
}

impl std::fmt::Debug for Prepared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Prepared")
            .field("broadcast", &self.broadcast)
            .finish_non_exhaustive()
    }
}

/// One bounded look at a transaction.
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
/// [`crate::settle`] owns ordering, idempotency and deadlines: it records
/// the transaction [`prepare`](Self::prepare) names in the ledger before
/// it calls [`submit`](Self::submit).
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

    /// Re-checks the payment, builds and signs the transaction. Sends
    /// nothing. Must return within a bound of its own.
    ///
    /// Because nothing is sent, neither outcome is an unknown state: on a
    /// [`Rejection`] or a [`Fault`] the reservation is released and the
    /// payment may be settled again.
    fn prepare<'a>(
        &'a self,
        request: &'a PaymentRequest,
        ctx: &'a SettleContext,
    ) -> BoxFuture<'a, Result<Result<Prepared, Rejection>, Fault>>;

    /// Sends a prepared transaction and returns as soon as it is handed to
    /// the network. Must return within a bound of its own.
    ///
    /// Return a [`Rejection`] only when it is certain the transaction was
    /// not accepted by any node and cannot land: the pending record is
    /// then released and the same payment may be settled again. A
    /// [`Fault`] means the outcome is unknown: the record stays pending
    /// and the transaction is observed as after a successful send.
    fn submit<'a>(
        &'a self,
        prepared: &'a Prepared,
        ctx: &'a SettleContext,
    ) -> BoxFuture<'a, Result<Result<(), Rejection>, Fault>>;

    /// One bounded observation of a transaction. Dropping the future must
    /// be harmless.
    ///
    /// A transaction the chain does not know is [`Observation::NotYet`],
    /// never [`Observation::Failed`]: a recorded transaction may not have
    /// been sent yet, or may still be propagating.
    fn observe<'a>(
        &'a self,
        tx: &'a TxRef,
        ctx: &'a SettleContext,
    ) -> BoxFuture<'a, Result<Observation, Fault>>;
}

/// A fencing token for a reserved key, handed out by
/// [`SettlementLedger::reserve`].
///
/// The holder's lease comes from [`Reservation::Acquired`]; a reconciling
/// caller gets a distinct reconcile lease from [`Reservation::Pending`],
/// which can store the outcome but never record a transaction or release
/// the key. A lease whose reservation expired and was taken over is
/// refused by every later ledger call, so a stale holder can never release
/// or overwrite the new holder's state.
///
/// A lease is not a capability against hostile code: it guards correct
/// callers from stale and concurrent ones. It never travels on the wire
/// (it has no serialisation), only the ledger that issued it gives it
/// meaning, and [`Lease::new`] exists for ledger implementations to
/// rebuild leases from their stored tokens. Code that forges a lease
/// already holds the ledger it presents it to, so it can only affect
/// that ledger.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Lease {
    key: SettlementKey,
    token: u64,
}

impl Lease {
    /// A lease for `key`; `token` must be unique per reservation of the
    /// key within the ledger, and a reconcile token distinct from the
    /// holder's.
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
    /// A transaction was recorded for this key and its outcome is not
    /// known (it may not even have been sent); the caller may observe it
    /// and complete the record with the reconcile lease.
    Pending {
        /// The reconcile lease: it can [`complete`](SettlementLedger::complete)
        /// the record, nothing else.
        lease: Lease,
        /// The recorded transaction.
        broadcast: Broadcast,
    },
    /// The payment is settled; this is its outcome.
    Settled(SettledOutcome),
}

/// Why a ledger call failed.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum LedgerError {
    /// The ledger cannot be reached or refused the operation. The text is
    /// logged when a settlement write fails; it must never contain
    /// connection strings or credentials.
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
    /// The operation does not apply to the key's state or is not open to
    /// this lease (a second transaction, a different outcome, a release
    /// after the outcome is stored, a reconcile lease recording or
    /// releasing).
    #[error("operation conflicts with the recorded state")]
    Conflict,
}

impl From<LedgerError> for Fault {
    fn from(error: LedgerError) -> Self {
        let kind = match error {
            LedgerError::Full => FaultKind::LedgerFull,
            LedgerError::Unavailable(_) | LedgerError::LeaseLost | LedgerError::Conflict => {
                FaultKind::Ledger
            }
        };
        Self::new(kind, error)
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

    /// Records the transaction the lease holder is about to send, before
    /// anything is sent. Holder lease only; repeating the same record is
    /// accepted.
    fn record_broadcast<'a>(
        &'a self,
        lease: &'a Lease,
        broadcast: &'a Broadcast,
    ) -> BoxFuture<'a, Result<(), LedgerError>>;

    /// Stores the final outcome for idempotent replay until the
    /// reservation's TTL ends. Holder or reconcile lease; repeating the
    /// same outcome is accepted.
    fn complete<'a>(
        &'a self,
        lease: &'a Lease,
        outcome: &'a SettledOutcome,
    ) -> BoxFuture<'a, Result<(), LedgerError>>;

    /// Frees the key, reserved or pending, once the holder is certain
    /// nothing it recorded was sent or can land. Holder lease only; a
    /// stored outcome is never released.
    fn release<'a>(&'a self, lease: &'a Lease) -> BoxFuture<'a, Result<(), LedgerError>>;
}

#[cfg(test)]
mod tests {
    use super::{Broadcast, Prepared, TxRef, TxRefError};

    #[test]
    fn a_transaction_reference_is_bounded() {
        assert_eq!(TxRef::new(""), Err(TxRefError::Empty));
        assert_eq!(TxRef::new("x".repeat(513)), Err(TxRefError::TooLong));
        assert!(TxRef::new("x".repeat(512)).is_ok());
        assert_eq!(
            TxRef::new("0xabc")
                .map(|tx| tx.as_str().to_owned())
                .as_deref(),
            Ok("0xabc")
        );
    }

    struct Marker(&'static str);

    fn prepared() -> Prepared {
        Prepared::new(
            Broadcast {
                tx: TxRef::new("tx-1").unwrap(),
                payer: Some("payer".to_owned()),
            },
            Marker("secret payload marker"),
        )
    }

    #[test]
    fn a_prepared_payload_downcasts_to_its_type() {
        let prepared = prepared();
        assert_eq!(
            prepared.payload::<Marker>().map(|m| m.0),
            Some("secret payload marker")
        );
        assert!(prepared.payload::<String>().is_none());
    }

    #[test]
    fn debug_names_the_transaction_but_never_the_payload() {
        let debug = format!("{:?}", prepared());
        assert!(debug.contains("tx-1"), "{debug}");
        assert!(!debug.contains("secret payload marker"), "{debug}");
    }
}

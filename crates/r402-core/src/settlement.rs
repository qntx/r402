//! The chain half of settlement ([`Settlement`]) and the idempotency
//! ledger ([`SettlementLedger`]) the state machine of [`crate::settle`]
//! drives.

use std::any::Any;
use std::time::Duration;

use crate::BoxFuture;
use crate::amount::Amount;
use crate::error::{Fault, FaultKind, Rejection};
use crate::limits::{MAX_CLAIMANT_KEY_BYTES, MAX_ID_BYTES};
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

/// The claimant of a settlement: an opaque idempotency key a resource
/// server chooses per incoming paid request.
///
/// The server sends it with every settle call of that request
/// (architecture §11). `1..=MAX_CLAIMANT_KEY_BYTES` bytes, each a visible
/// ASCII character (`0x21..=0x7E`). Not part of any wire message; never on
/// a buyer-facing type.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ClaimantKey(String);

/// Why a value is not a claimant key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ClaimantKeyError {
    /// The key is empty.
    #[error("claimant key is empty")]
    Empty,
    /// The key is longer than [`MAX_CLAIMANT_KEY_BYTES`].
    #[error("claimant key exceeds {MAX_CLAIMANT_KEY_BYTES} bytes")]
    TooLong,
    /// The key contains a byte outside visible ASCII.
    #[error("claimant key is not visible ASCII")]
    NotVisibleAscii,
}

impl ClaimantKey {
    /// The HTTP header that carries it on `POST /settle`.
    pub const HEADER: &'static str = "Idempotency-Key";

    /// A claimant key from its canonical string form.
    ///
    /// # Errors
    ///
    /// A [`ClaimantKeyError`] when the key is empty, too long, or not
    /// visible ASCII.
    pub fn new(key: impl Into<String>) -> Result<Self, ClaimantKeyError> {
        Self::from_header(key.into().as_bytes())
    }

    /// Decodes a raw header value (bytes as received).
    ///
    /// # Errors
    ///
    /// A [`ClaimantKeyError`] when the value is empty, too long, or not
    /// visible ASCII.
    pub fn from_header(value: &[u8]) -> Result<Self, ClaimantKeyError> {
        if value.is_empty() {
            return Err(ClaimantKeyError::Empty);
        }
        if value.len() > MAX_CLAIMANT_KEY_BYTES {
            return Err(ClaimantKeyError::TooLong);
        }
        if !value.iter().all(|byte| (0x21..=0x7e).contains(byte)) {
            return Err(ClaimantKeyError::NotVisibleAscii);
        }
        let key = std::str::from_utf8(value)
            .map_err(|_| ClaimantKeyError::NotVisibleAscii)?
            .to_owned();
        Ok(Self(key))
    }

    /// The canonical string form.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// What [`SettlementLedger::complete`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Completion {
    /// This call moved the record to its final outcome.
    Stored,
    /// The same outcome was already stored (by this lease or another).
    AlreadyStored,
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

/// Mechanism evidence committed before dispatch. Its presence pins a payment
/// until a finalized on-chain failure proves that it cannot pay.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reconciliation {
    /// Digest of the original authorization, independent of the deduplication key.
    pub binding: [u8; 32],
    /// Mechanism-specific admission facts, without signed payloads.
    pub evidence: Vec<u8>,
}

/// The transaction of a settlement, known before it is sent: an EVM
/// transaction hash after signing, a Solana first signature.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Broadcast {
    /// Durable facts for mechanisms requiring chain-based retention.
    pub context: Option<Box<Reconciliation>>,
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

/// What [`Settlement::prepare`] validated and built. Sends nothing.
#[derive(Debug)]
pub enum Prepare {
    /// A signed transaction ready for [`Settlement::submit`].
    Transaction(Prepared),
    /// A validated zero charge. Nothing is sent, no transaction reference
    /// exists and the state machine stores nothing in the ledger. Only a
    /// mechanism whose scheme defines a zero settlement may return this.
    NoCharge {
        /// The payer, when the mechanism knows it.
        payer: Option<String>,
    },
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
    /// Finalized execution failed, ruling out a successful payment.
    FinalizedFailure(Rejection),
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
        /// The chain finalized an unsuccessful execution.
        finalized: bool,
        /// The transaction.
        broadcast: Broadcast,
        /// Why it failed.
        rejection: Rejection,
    },
}

impl SettledOutcome {
    /// The immutable write-ahead record.
    #[must_use]
    pub const fn broadcast(&self) -> &Broadcast {
        match self {
            Self::Confirmed { broadcast, .. } | Self::Failed { broadcast, .. } => broadcast,
        }
    }

    /// Whether time alone is insufficient to evict this outcome.
    #[must_use]
    pub const fn pinned(&self) -> bool {
        self.broadcast().context.is_some()
            && !matches!(
                self,
                Self::Failed {
                    finalized: true,
                    ..
                }
            )
    }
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

    /// Earliest expiry for the payment reservation. For time-bounded
    /// authorizations this covers the last possible landing. A recorded
    /// chain-bound payment remains pinned until final failure is proven.
    ///
    /// # Errors
    ///
    /// A [`Rejection`] when the payload is malformed for this mechanism.
    fn valid_until(&self, request: &PaymentRequest) -> Result<UnixTime, Rejection>;

    /// Re-checks the payment and either builds and signs its transaction
    /// or validates a zero charge defined by the scheme. Sends nothing.
    /// Must return within a bound of its own.
    ///
    /// Because nothing is sent, neither outcome is an unknown state: on a
    /// [`Rejection`] or a [`Fault`] the reservation is released and the
    /// payment may be settled again. [`Prepare::NoCharge`] is a validated
    /// zero charge, never a way to skip validation or transmission of a
    /// nonzero payment.
    fn prepare<'a>(
        &'a self,
        request: &'a PaymentRequest,
        ctx: &'a SettleContext,
    ) -> BoxFuture<'a, Result<Result<Prepare, Rejection>, Fault>>;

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

    /// Verifies the retry against immutable admission facts before observation or replay.
    ///
    /// # Errors
    /// A fault if the persisted context cannot be interpreted.
    fn matches_request(
        &self,
        _request: &PaymentRequest,
        broadcast: &Broadcast,
    ) -> Result<bool, Fault> {
        Ok(broadcast.context.is_none())
    }

    /// One bounded observation of a transaction. Dropping the future must
    /// be harmless. `request` has passed the binding check for this broadcast.
    ///
    /// A transaction the chain does not know is [`Observation::NotYet`],
    /// never [`Observation::Failed`]: a recorded transaction may not have
    /// been sent yet, or may still be propagating.
    fn observe<'a>(
        &'a self,
        broadcast: &'a Broadcast,
        request: &'a PaymentRequest,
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
        /// The claimant stored with the first reservation.
        claimant: Option<ClaimantKey>,
    },
    /// The payment is settled; this is its outcome and the claimant stored
    /// with the first reservation.
    Settled {
        /// The stored outcome.
        outcome: SettledOutcome,
        /// The claimant stored with the first reservation.
        claimant: Option<ClaimantKey>,
    },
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

/// Live records of a ledger by state, for operators. Never names keys.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LedgerStats {
    /// Reserved keys with nothing recorded.
    pub reserved: usize,
    /// Recorded transactions whose outcome is not known.
    pub pending: usize,
    /// Stored final outcomes.
    pub settled: usize,
    /// How long the oldest pending record has been pending (since its
    /// `record_broadcast`), at the ledger's clock; `None` when none is.
    pub oldest_pending: Option<Duration>,
}

/// The idempotency ledger shared by every process serving `/settle`.
///
/// Implementations make each call atomic with respect to every other call
/// on the same key, across processes, and fail closed: when the ledger is
/// unavailable the call returns an error, never a guess.
pub trait SettlementLedger: Send + Sync {
    /// Reserves `key` for `ttl` for `claimant` if it is free (or its
    /// previous entry expired), storing `claimant` with the reservation
    /// atomically; otherwise reports its state and the claimant stored with
    /// it, never changing that claimant.
    fn reserve<'a>(
        &'a self,
        key: &'a SettlementKey,
        claimant: Option<&'a ClaimantKey>,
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
    /// reservation's TTL ends. Holder or reconcile lease.
    ///
    /// Returns [`Completion::Stored`] exactly once, for the call that made
    /// the transition. Repeating the same outcome with a valid lease of the
    /// same reservation returns [`Completion::AlreadyStored`]; a different
    /// outcome is [`LedgerError::Conflict`].
    fn complete<'a>(
        &'a self,
        lease: &'a Lease,
        outcome: &'a SettledOutcome,
    ) -> BoxFuture<'a, Result<Completion, LedgerError>>;

    /// Frees the key, reserved or pending, once the holder is certain
    /// nothing it recorded was sent or can land. Holder lease only; a
    /// stored outcome is never released.
    fn release<'a>(&'a self, lease: &'a Lease) -> BoxFuture<'a, Result<(), LedgerError>>;

    /// Counts the live (unexpired) records by state and the age of the
    /// oldest pending record, reading time from the ledger's injected
    /// clock. Read-only, one bounded pass over at most the ledger's
    /// capacity; it never lists keys.
    fn stats(&self) -> BoxFuture<'_, Result<LedgerStats, LedgerError>>;
}

#[cfg(test)]
mod tests {
    use super::{Broadcast, ClaimantKey, ClaimantKeyError, Prepared, TxRef, TxRefError};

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

    #[test]
    fn a_claimant_key_is_bounded_visible_ascii() {
        assert_eq!(ClaimantKey::new(""), Err(ClaimantKeyError::Empty));
        assert!(ClaimantKey::new("a".repeat(128)).is_ok());
        assert_eq!(
            ClaimantKey::new("a".repeat(129)),
            Err(ClaimantKeyError::TooLong)
        );
        assert_eq!(
            ClaimantKey::from_header(b"a b"),
            Err(ClaimantKeyError::NotVisibleAscii)
        );
        assert_eq!(
            ClaimantKey::from_header(b"a\x7f"),
            Err(ClaimantKeyError::NotVisibleAscii)
        );
        assert_eq!(
            ClaimantKey::from_header(b"\x80"),
            Err(ClaimantKeyError::NotVisibleAscii)
        );
        assert!(ClaimantKey::from_header(b"\x21").is_ok());
        assert!(ClaimantKey::from_header(b"~").is_ok());
    }

    struct Marker(&'static str);

    fn prepared() -> Prepared {
        Prepared::new(
            Broadcast {
                context: None,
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

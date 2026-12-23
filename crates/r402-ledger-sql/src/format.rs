//! The stored format: schema version 3.
//!
//! A ledger file holds one row per settlement key in the `settlements`
//! table and one counter row in the `ledger` table (the next lease token
//! and the number of settlement rows); the driver's storage carries
//! [`SCHEMA_VERSION`] (the native SQLite driver uses `PRAGMA user_version`).
//! A settlement row's columns are [`Columns`]; this
//! module decodes them into a [`Row`] and encodes a [`Row`] back, and is
//! the only code that reads or writes them.
//!
//! | column | type | meaning |
//! |---|---|---|
//! | `key` | text, primary key | the settlement key |
//! | `holder` | integer >= 0 | the holder's lease token |
//! | `reconcile` | integer >= 0, distinct from `holder` | the reconcile lease token |
//! | `claimant` | text or null | the claimant key stored with the first reservation |
//! | `state` | 0, 1, 2 or 3 | reserved, pending, settled, finalized failure |
//! | `tx` | text or null | the recorded (pending) or settled transaction; null when reserved |
//! | `payer` | text or null | the payer of that transaction, when known |
//! | `context` | text or null | immutable reconciliation facts for chain-bound payments |
//! | `outcome` | text or null | the settled outcome (JSON, below); only when settled |
//! | `expires` | integer >= 0 | expiry, nanoseconds since the Unix epoch |
//! | `since` | integer >= 0 | when the row entered its current state, nanoseconds since the Unix epoch |
//!
//! The outcome is canonical JSON with a format version, the fields the
//! transaction columns do not hold, and nothing else:
//! `{"v":1,"result":"confirmed","amount":"1000"}` (`amount` absent when the
//! scheme reports none) or
//! `{"v":1,"result":"failed","code":"invalid_transaction_state","message":"…","payer":"…"}`
//! (`message` and `payer` absent when the rejection has none). Decoding is
//! strict: a column combination the state does not allow, a field out of
//! its core type's bounds, an unknown outcome version or field, and any
//! outcome text that is not exactly the canonical encoding of what it
//! decodes to are refused, so `encode(decode(columns)) == columns` for
//! every row that decodes.
//!
//! Only keys, lease tokens, claimant keys, transaction references, payers
//! and bounded reconciliation facts and outcomes are stored. No signed
//! transactions are stored.

use std::time::Duration;

use r402_core::error::Rejection;
use r402_core::settlement::{Broadcast, ClaimantKey, SettledOutcome, SettlementKey, TxRef};
use r402_core::time::UnixTime;
use serde::{Deserialize, Serialize};

/// The schema version this crate reads and writes through the connection seam.
pub const SCHEMA_VERSION: i32 = 3;

/// The version of the outcome JSON (its `v` field).
pub const OUTCOME_VERSION: u8 = 1;

/// Longest outcome text decoded. A stored outcome is a code, an amount
/// and a diagnostic of a few hundred bytes; 64 KiB bounds what a damaged
/// or hostile file can make the decoder parse.
pub const MAX_OUTCOME_BYTES: usize = 64 * 1024;

/// The column values of one `settlements` row, as stored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Columns {
    /// `key`.
    pub key: String,
    /// `holder`.
    pub holder: i64,
    /// `reconcile`.
    pub reconcile: i64,
    /// `claimant`.
    pub claimant: Option<String>,
    /// `state`.
    pub state: i64,
    /// `tx`.
    pub tx: Option<String>,
    /// `payer`.
    pub payer: Option<String>,
    /// Canonical reconciliation data.
    pub context: Option<String>,
    /// `outcome`.
    pub outcome: Option<String>,
    /// `expires`.
    pub expires: i64,
    /// `since`.
    pub since: i64,
}

/// A decoded `settlements` row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    /// The settlement key.
    pub key: SettlementKey,
    /// The holder's lease token.
    pub holder: u64,
    /// The reconcile lease token.
    pub reconcile: u64,
    /// The claimant stored with the first reservation.
    pub claimant: Option<ClaimantKey>,
    /// Where the settlement stands.
    pub state: RowState,
    /// When the reservation expires. Stored with nanosecond precision up to
    /// the year 2262; later instants are stored as that bound, which no
    /// clock reading reaches.
    pub expires: UnixTime,
    /// When the row entered its current state: the reserving, recording or
    /// completing call's clock reading. An idempotent repeat that changes
    /// nothing does not touch it.
    pub since: UnixTime,
}

/// Where a stored settlement stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RowState {
    /// Reserved; nothing recorded.
    Reserved,
    /// A transaction was recorded; its outcome is not known.
    Pending(Broadcast),
    /// The final outcome.
    Settled(SettledOutcome),
}

/// Why columns do not decode, or a row does not encode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum FormatError {
    /// A lease token is negative, the two tokens are equal, or a token
    /// does not fit the column.
    #[error("lease tokens out of range")]
    Tokens,
    /// The expiry is negative.
    #[error("expiry out of range")]
    Expiry,
    /// The state timestamp is negative.
    #[error("state timestamp out of range")]
    Since,
    /// The state is not 0, 1, 2 or 3.
    #[error("unknown state")]
    State,
    /// The transaction, payer and outcome columns do not match the state.
    #[error("columns do not match the state")]
    Columns,
    /// The claimant is not a claimant key.
    #[error("malformed claimant key")]
    Claimant,
    /// The transaction is not a transaction reference.
    #[error("malformed transaction reference")]
    Transaction,
    /// The outcome is longer than [`MAX_OUTCOME_BYTES`].
    #[error("outcome too long")]
    OutcomeTooLong,
    /// The outcome is not JSON of the expected shape.
    #[error("malformed outcome")]
    Outcome,
    /// The outcome carries a format version this crate does not read.
    #[error("unsupported outcome version")]
    OutcomeVersion,
    /// The outcome is not the canonical encoding of its value.
    #[error("outcome is not canonical")]
    NotCanonical,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Confirmed,
    Failed,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredOutcome {
    v: u8,
    result: Kind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    amount: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    payer: Option<String>,
}

pub(crate) const RESERVED: i64 = 0;
pub(crate) const PENDING: i64 = 1;
pub(crate) const SETTLED: i64 = 2;
pub(crate) const FINALIZED_FAILURE: i64 = 3;

/// Nanoseconds since the epoch, saturating at `i64::MAX` (the year 2262).
#[must_use]
pub(crate) fn nanos(at: UnixTime) -> i64 {
    i64::try_from(at.since_epoch().as_nanos()).unwrap_or(i64::MAX)
}

impl Row {
    /// Decodes stored columns.
    ///
    /// # Errors
    ///
    /// A [`FormatError`] naming the first column that is out of its bounds
    /// or inconsistent with the others.
    pub fn decode(columns: &Columns) -> Result<Self, FormatError> {
        let holder = u64::try_from(columns.holder).map_err(|_| FormatError::Tokens)?;
        let reconcile = u64::try_from(columns.reconcile).map_err(|_| FormatError::Tokens)?;
        if holder == reconcile {
            return Err(FormatError::Tokens);
        }
        let expires = u64::try_from(columns.expires).map_err(|_| FormatError::Expiry)?;
        let since = u64::try_from(columns.since).map_err(|_| FormatError::Since)?;
        let claimant = columns
            .claimant
            .as_deref()
            .map(ClaimantKey::new)
            .transpose()
            .map_err(|_| FormatError::Claimant)?;
        let broadcast = || -> Result<Broadcast, FormatError> {
            let tx = columns.tx.as_deref().ok_or(FormatError::Columns)?;
            Ok(Broadcast {
                context: columns.context.as_deref().map(decode_context).transpose()?,
                tx: TxRef::new(tx).map_err(|_| FormatError::Transaction)?,
                payer: columns.payer.clone(),
            })
        };
        let state = match (columns.state, &columns.outcome) {
            (RESERVED, None)
                if columns.tx.is_none() && columns.payer.is_none() && columns.context.is_none() =>
            {
                RowState::Reserved
            }
            (PENDING, None) => RowState::Pending(broadcast()?),
            (SETTLED | FINALIZED_FAILURE, Some(outcome)) => RowState::Settled(decode_outcome(
                broadcast()?,
                outcome,
                columns.state == FINALIZED_FAILURE,
            )?),
            (RESERVED | PENDING | SETTLED | FINALIZED_FAILURE, _) => {
                return Err(FormatError::Columns);
            }
            _ => return Err(FormatError::State),
        };
        Ok(Self {
            key: SettlementKey::new(columns.key.clone()),
            holder,
            reconcile,
            claimant,
            state,
            expires: UnixTime::from_duration(Duration::from_nanos(expires)),
            since: UnixTime::from_duration(Duration::from_nanos(since)),
        })
    }

    /// Encodes the row as stored columns.
    ///
    /// # Errors
    ///
    /// [`FormatError::Tokens`] when a token exceeds `i64::MAX` or the two
    /// are equal, [`FormatError::Outcome`] when a failed outcome's code is
    /// not a well-formed code (it could not be read back),
    /// [`FormatError::OutcomeTooLong`] when the outcome encodes to more
    /// than [`MAX_OUTCOME_BYTES`].
    pub fn encode(&self) -> Result<Columns, FormatError> {
        let holder = i64::try_from(self.holder).map_err(|_| FormatError::Tokens)?;
        let reconcile = i64::try_from(self.reconcile).map_err(|_| FormatError::Tokens)?;
        if holder == reconcile {
            return Err(FormatError::Tokens);
        }
        let (state, broadcast, outcome) = match &self.state {
            RowState::Reserved => (RESERVED, None, None),
            RowState::Pending(broadcast) => (PENDING, Some(broadcast), None),
            RowState::Settled(outcome) => {
                let (broadcast, text) = encode_outcome(outcome)?;
                (
                    if matches!(
                        outcome,
                        SettledOutcome::Failed {
                            finalized: true,
                            ..
                        }
                    ) {
                        FINALIZED_FAILURE
                    } else {
                        SETTLED
                    },
                    Some(broadcast),
                    Some(text),
                )
            }
        };
        Ok(Columns {
            key: self.key.as_str().to_owned(),
            holder,
            reconcile,
            claimant: self.claimant.as_ref().map(|c| c.as_str().to_owned()),
            state,
            tx: broadcast.map(|b| b.tx.as_str().to_owned()),
            context: broadcast
                .and_then(|b| b.context.as_ref())
                .map(|context| {
                    let text = serde_json::to_string(context).map_err(|_| FormatError::Columns)?;
                    if text.len() > MAX_OUTCOME_BYTES {
                        return Err(FormatError::Columns);
                    }
                    Ok(text)
                })
                .transpose()?,
            payer: broadcast.and_then(|b| b.payer.clone()),
            outcome,
            expires: nanos(self.expires),
            since: nanos(self.since),
        })
    }
}

fn encode_outcome(outcome: &SettledOutcome) -> Result<(&Broadcast, String), FormatError> {
    let (broadcast, stored) = match outcome {
        SettledOutcome::Confirmed { broadcast, amount } => (
            broadcast,
            StoredOutcome {
                v: OUTCOME_VERSION,
                result: Kind::Confirmed,
                amount: amount.as_ref().map(|a| a.as_str().to_owned()),
                code: None,
                message: None,
                payer: None,
            },
        ),
        SettledOutcome::Failed {
            broadcast,
            rejection,
            ..
        } if Rejection::from_code(rejection.code()).is_ok() => (
            broadcast,
            StoredOutcome {
                v: OUTCOME_VERSION,
                result: Kind::Failed,
                amount: None,
                code: Some(rejection.code().to_owned()),
                message: rejection.message().map(str::to_owned),
                payer: rejection.payer().map(str::to_owned),
            },
        ),
        SettledOutcome::Failed { .. } => return Err(FormatError::Outcome),
    };
    let text = serde_json::to_string(&stored).map_err(|_| FormatError::Outcome)?;
    if text.len() > MAX_OUTCOME_BYTES {
        return Err(FormatError::OutcomeTooLong);
    }
    Ok((broadcast, text))
}

fn decode_context(text: &str) -> Result<Box<r402_core::settlement::Reconciliation>, FormatError> {
    if text.len() > MAX_OUTCOME_BYTES {
        return Err(FormatError::Columns);
    }
    let value: Box<r402_core::settlement::Reconciliation> =
        serde_json::from_str(text).map_err(|_| FormatError::Columns)?;
    if serde_json::to_string(&value).map_err(|_| FormatError::Columns)? != text {
        return Err(FormatError::NotCanonical);
    }
    Ok(value)
}

fn decode_outcome(
    broadcast: Broadcast,
    text: &str,
    finalized: bool,
) -> Result<SettledOutcome, FormatError> {
    if text.len() > MAX_OUTCOME_BYTES {
        return Err(FormatError::OutcomeTooLong);
    }
    let stored: StoredOutcome = serde_json::from_str(text).map_err(|_| FormatError::Outcome)?;
    if stored.v != OUTCOME_VERSION {
        return Err(FormatError::OutcomeVersion);
    }
    let outcome = match stored {
        StoredOutcome {
            result: Kind::Confirmed,
            ..
        } if finalized => return Err(FormatError::Columns),
        StoredOutcome {
            result: Kind::Confirmed,
            amount,
            code: None,
            message: None,
            payer: None,
            ..
        } => SettledOutcome::Confirmed {
            broadcast,
            amount: amount
                .map(|a| a.parse())
                .transpose()
                .map_err(|_| FormatError::Outcome)?,
        },
        StoredOutcome {
            result: Kind::Failed,
            amount: None,
            code: Some(code),
            message,
            payer,
            ..
        } => {
            let mut rejection = Rejection::from_code(&code).map_err(|_| FormatError::Outcome)?;
            if let Some(message) = message {
                rejection = rejection.with_message(message);
            }
            if let Some(payer) = payer {
                rejection = rejection.with_payer(payer);
            }
            SettledOutcome::Failed {
                finalized,
                broadcast,
                rejection,
            }
        }
        _ => return Err(FormatError::Outcome),
    };
    match encode_outcome(&outcome) {
        Ok((_, canonical)) if canonical == text => Ok(outcome),
        _ => Err(FormatError::NotCanonical),
    }
}

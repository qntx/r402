//! Wire error codes, business rejections and infrastructure faults.
//!
//! Business results are values: a mechanism that refuses a payment returns
//! a [`Rejection`] carrying a wire code. Infrastructure failures (RPC down,
//! ledger unavailable, timeout) are [`Fault`]s; they never carry a wire
//! code of their own and are mapped by the engine to
//! `unexpected_verify_error` or `unexpected_settle_error`, without RPC
//! URLs, keys or upstream response bodies.
//!
//! [`ErrorCode`] is the table of codes that core and the engines must know
//! by name: every code of the core specification's §9, plus
//! `duplicate_settlement` (emitted by the settlement state machine) and
//! `permit2_allowance_required` (mapped to HTTP 412 by resource servers,
//! spelled in lower case as every SDK emits it). Mechanism crates add
//! their scheme codes through their own enums implementing
//! [`AsErrorCode`], never through string literals at use sites.

use std::borrow::Cow;
use std::fmt;
use std::str::FromStr;

use crate::limits::MAX_ID_BYTES;

macro_rules! error_codes {
    ($($(#[$doc:meta])* $variant:ident = $code:literal,)+) => {
        /// A wire error code defined by the x402 specification and known to
        /// core by name.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum ErrorCode {
            $($(#[$doc])* $variant,)+
        }

        impl ErrorCode {
            /// Every code in the table, in table order.
            pub const ALL: &'static [Self] = &[$(Self::$variant,)+];

            /// The code as written on the wire.
            #[must_use]
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $code,)+
                }
            }
        }

        impl FromStr for ErrorCode {
            type Err = UnknownErrorCode;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                match s {
                    $($code => Ok(Self::$variant),)+
                    _ => Err(UnknownErrorCode),
                }
            }
        }
    };
}

error_codes! {
    /// The payer does not hold enough of the asset.
    InsufficientFunds = "insufficient_funds",
    /// The EIP-3009 authorization is not valid yet.
    InvalidExactEvmPayloadAuthorizationValidAfter = "invalid_exact_evm_payload_authorization_valid_after",
    /// The EIP-3009 authorization has expired.
    InvalidExactEvmPayloadAuthorizationValidBefore = "invalid_exact_evm_payload_authorization_valid_before",
    /// The authorized value differs from the required amount.
    InvalidExactEvmPayloadAuthorizationValueMismatch = "invalid_exact_evm_payload_authorization_value_mismatch",
    /// The authorization signature is invalid.
    InvalidExactEvmPayloadSignature = "invalid_exact_evm_payload_signature",
    /// The authorized recipient differs from `payTo`.
    InvalidExactEvmPayloadRecipientMismatch = "invalid_exact_evm_payload_recipient_mismatch",
    /// The facilitator's own native balance cannot cover the gas for the
    /// settlement transaction; the payment itself is valid.
    InvalidExactEvmFacilitatorInsufficientBalance = "invalid_exact_evm_facilitator_insufficient_balance",
    /// The network is not supported.
    InvalidNetwork = "invalid_network",
    /// The payment payload is malformed or contains invalid data.
    InvalidPayload = "invalid_payload",
    /// The payment requirements are malformed or invalid.
    InvalidPaymentRequirements = "invalid_payment_requirements",
    /// The scheme is not supported; accepted when parsing, never emitted
    /// (core emits `unsupported_scheme`).
    InvalidScheme = "invalid_scheme",
    /// The facilitator does not support the scheme.
    UnsupportedScheme = "unsupported_scheme",
    /// The protocol version is not supported.
    InvalidX402Version = "invalid_x402_version",
    /// The transaction failed or was rejected on chain.
    InvalidTransactionState = "invalid_transaction_state",
    /// An unexpected error occurred during verification.
    UnexpectedVerifyError = "unexpected_verify_error",
    /// An unexpected error occurred during settlement.
    UnexpectedSettleError = "unexpected_settle_error",
    /// The settlement was broadcast but its confirmation could not be
    /// established; non-terminal.
    SettlementPending = "settlement_pending",
    /// Another settlement of the same payment is in flight.
    DuplicateSettlement = "duplicate_settlement",
    /// The payer has not approved Permit2 for the asset.
    Permit2AllowanceRequired = "permit2_allowance_required",
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The string is not a code of the [`ErrorCode`] table (it may still be a
/// scheme-defined code).
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("not a core error code")]
pub struct UnknownErrorCode;

/// The string is not a well-formed wire error code: empty, longer than
/// [`MAX_ID_BYTES`], or containing a character other than `a`–`z`, `0`–`9`
/// and `_`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("malformed error code")]
pub struct MalformedErrorCode;

/// A value that names one wire error code.
///
/// Implemented by [`ErrorCode`] and by each mechanism's own code enum.
pub trait AsErrorCode {
    /// The code as written on the wire.
    fn error_code(&self) -> &'static str;
}

impl AsErrorCode for ErrorCode {
    fn error_code(&self) -> &'static str {
        self.as_str()
    }
}

/// A business refusal: the payment is invalid or cannot settle.
///
/// The message is a diagnostic for operators and must never contain RPC
/// URLs, keys or upstream response bodies.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rejection {
    code: Cow<'static, str>,
    message: Option<String>,
    payer: Option<String>,
}

impl Rejection {
    /// A rejection with the given code and no message or payer.
    #[must_use]
    pub fn new(code: &impl AsErrorCode) -> Self {
        Self {
            code: Cow::Borrowed(code.error_code()),
            message: None,
            payer: None,
        }
    }

    /// Rebuilds a rejection from a code string read back from storage, e.g.
    /// a ledger backend restoring a stored outcome. Codes for new
    /// rejections come from [`Rejection::new`]; this constructor exists so
    /// a stored rejection round-trips through [`Rejection::code`] without
    /// loss, whichever mechanism's code table it came from.
    ///
    /// # Errors
    ///
    /// [`MalformedErrorCode`] when `code` is empty, longer than
    /// [`MAX_ID_BYTES`] or not made of `a`–`z`, `0`–`9` and `_`.
    pub fn from_code(code: &str) -> Result<Self, MalformedErrorCode> {
        let well_formed = !code.is_empty()
            && code.len() <= MAX_ID_BYTES
            && code
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
        if !well_formed {
            return Err(MalformedErrorCode);
        }
        Ok(Self {
            code: Cow::Owned(code.to_owned()),
            message: None,
            payer: None,
        })
    }

    /// Adds a human-readable diagnostic.
    #[must_use]
    pub fn with_message(mut self, message: impl Into<String>) -> Self {
        self.message = Some(message.into());
        self
    }

    /// Adds the payer address.
    #[must_use]
    pub fn with_payer(mut self, payer: impl Into<String>) -> Self {
        self.payer = Some(payer.into());
        self
    }

    /// The wire code.
    #[must_use]
    pub fn code(&self) -> &str {
        &self.code
    }

    /// Whether the code is `code`.
    #[must_use]
    pub fn is(&self, code: &impl AsErrorCode) -> bool {
        self.code == code.error_code()
    }

    /// The diagnostic, if any.
    #[must_use]
    pub fn message(&self) -> Option<&str> {
        self.message.as_deref()
    }

    /// The payer, if known.
    #[must_use]
    pub fn payer(&self) -> Option<&str> {
        self.payer.as_deref()
    }
}

/// What kind of infrastructure failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FaultKind {
    /// A chain node or remote service could not be reached or answered
    /// unusably.
    Network,
    /// The settlement ledger was unavailable.
    Ledger,
    /// The settlement ledger is at capacity and refuses new payments
    /// until reservations expire; retrying sooner fails the same way.
    LedgerFull,
    /// An operation did not finish within its bound.
    Timeout,
    /// A spawned task ended without producing its result.
    Task,
    /// The randomness source a claimant key is drawn from failed.
    Randomness,
    /// An RPC endpoint serves a different chain than the network it was
    /// configured for.
    ChainIdentity,
}

impl fmt::Display for FaultKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Network => "network fault",
            Self::Ledger => "ledger fault",
            Self::LedgerFull => "ledger full: no new settlement until reservations expire",
            Self::Timeout => "timeout fault",
            Self::Task => "task fault",
            Self::Randomness => "randomness fault",
            Self::ChainIdentity => "chain identity fault",
        })
    }
}

/// An infrastructure failure. Its `Display` names only the kind, so
/// printing it can never leak the source's URLs or response bodies; the
/// source stays available to logs through [`std::error::Error::source`].
#[derive(Debug, thiserror::Error)]
#[error("{kind}")]
pub struct Fault {
    kind: FaultKind,
    #[source]
    source: Option<Box<dyn std::error::Error + Send + Sync>>,
}

impl Fault {
    /// A fault of `kind` caused by `source`.
    #[must_use]
    pub fn new(
        kind: FaultKind,
        source: impl Into<Box<dyn std::error::Error + Send + Sync>>,
    ) -> Self {
        Self {
            kind,
            source: Some(source.into()),
        }
    }

    /// A fault of `kind` without a source.
    #[must_use]
    pub const fn bare(kind: FaultKind) -> Self {
        Self { kind, source: None }
    }

    /// What failed.
    #[must_use]
    pub const fn kind(&self) -> FaultKind {
        self.kind
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use super::{ErrorCode, Fault, FaultKind, MalformedErrorCode, Rejection};

    #[test]
    fn table_round_trips_and_is_unique() {
        let mut seen = std::collections::BTreeSet::new();
        for code in ErrorCode::ALL {
            assert_eq!(ErrorCode::from_str(code.as_str()), Ok(*code));
            assert!(seen.insert(code.as_str()), "{code} appears twice");
            assert!(
                code.as_str()
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
                "{code}"
            );
        }
        assert!(ErrorCode::from_str("PERMIT2_ALLOWANCE_REQUIRED").is_err());
    }

    #[test]
    fn rejection_carries_code_message_and_payer() {
        let rejection = Rejection::new(&ErrorCode::InsufficientFunds)
            .with_message("balance 0")
            .with_payer("0xabc");
        assert!(rejection.is(&ErrorCode::InsufficientFunds));
        assert_eq!(rejection.code(), "insufficient_funds");
        assert_eq!(rejection.message(), Some("balance 0"));
        assert_eq!(rejection.payer(), Some("0xabc"));
    }

    #[test]
    fn a_stored_code_round_trips() {
        let original = Rejection::new(&ErrorCode::InvalidTransactionState)
            .with_message("reverted")
            .with_payer("0xabc");
        let restored = Rejection::from_code(original.code())
            .map(|r| r.with_message("reverted").with_payer("0xabc"));
        assert_eq!(restored, Ok(original));
        assert!(
            Rejection::from_code("invalid_exact_svm_payload_transaction")
                .is_ok_and(|r| r.code() == "invalid_exact_svm_payload_transaction")
        );
        for bad in ["", "Invalid", "a-b", "a b", "\u{e9}"] {
            assert_eq!(
                Rejection::from_code(bad),
                Err(MalformedErrorCode),
                "{bad:?}"
            );
        }
        assert!(Rejection::from_code(&"a".repeat(512)).is_ok());
        assert_eq!(
            Rejection::from_code(&"a".repeat(513)),
            Err(MalformedErrorCode)
        );
    }

    #[test]
    fn fault_display_hides_the_source() {
        let fault = Fault::new(
            FaultKind::Network,
            "error sending request for url (https://rpc.example/v2/SECRET)",
        );
        assert_eq!(fault.to_string(), "network fault");
        assert!(!fault.to_string().contains("SECRET"));
        assert!(std::error::Error::source(&fault).is_some());
    }
}

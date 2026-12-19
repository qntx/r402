//! Exact-EVM wire error codes.

use std::fmt;
use std::str::FromStr;

use r402_core::error::AsErrorCode;

/// Why key bytes are not a secp256k1 private key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("invalid account key")]
pub struct AccountKeyError;

macro_rules! exact_evm_errors {
    ($($(#[$doc:meta])* $variant:ident = $code:literal,)+) => {
        /// A wire error code emitted by the exact EVM mechanism.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum ExactEvmError {
            $($(#[$doc])* $variant,)+
        }

        impl ExactEvmError {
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
    };
}

exact_evm_errors! {
    /// The authorization is not valid yet.
    AuthorizationValidAfter = "invalid_exact_evm_payload_authorization_valid_after",
    /// The authorization has expired.
    AuthorizationValidBefore = "invalid_exact_evm_payload_authorization_valid_before",
    /// The authorization value differs from the required amount.
    AuthorizationValueMismatch = "invalid_exact_evm_payload_authorization_value_mismatch",
    /// The EIP-3009 payload signature is invalid.
    PayloadSignature = "invalid_exact_evm_payload_signature",
    /// The recipient differs from `payTo`.
    PayloadRecipientMismatch = "invalid_exact_evm_payload_recipient_mismatch",
    /// The EIP-712 domain name or version is absent for EIP-3009.
    MissingEip712Domain = "invalid_exact_evm_missing_eip712_domain",
    /// A plain EOA signature uses a high-s value.
    NonCanonicalSignature = "invalid_exact_evm_non_canonical_signature",
    /// The EIP-3009 nonce is already used.
    NonceAlreadyUsed = "invalid_exact_evm_nonce_already_used",
    /// The exact settlement call reverts in simulation.
    TransactionSimulationFailed = "invalid_exact_evm_transaction_simulation_failed",
    /// The receipt lacks the expected ERC-20 transfer event.
    TransferEventMismatch = "invalid_exact_evm_transfer_event_mismatch",
    /// The facilitator's own native balance cannot cover the gas for the
    /// settlement transaction.
    FacilitatorInsufficientBalance = "invalid_exact_evm_facilitator_insufficient_balance",
    /// The counterfactual wallet cannot be deployed because Multicall3 is absent.
    PayloadUndeployedSmartWallet = "invalid_exact_evm_payload_undeployed_smart_wallet",
    /// The ERC-6492 factory is not facilitator-allowlisted.
    Eip6492FactoryNotAllowed = "eip6492_factory_not_allowed",
    /// The asset contract has no code.
    AssetNotDeployedContract = "asset_not_deployed_contract",
    /// The Permit2 spender is not the exact proxy.
    InvalidPermit2Spender = "invalid_permit2_spender",
    /// The Permit2 witness recipient differs from `payTo`.
    InvalidPermit2RecipientMismatch = "invalid_permit2_recipient_mismatch",
    /// The Permit2 deadline has expired.
    Permit2DeadlineExpired = "permit2_deadline_expired",
    /// The Permit2 witness is not valid yet.
    Permit2NotYetValid = "permit2_not_yet_valid",
    /// The Permit2 amount differs from the required amount.
    Permit2AmountMismatch = "permit2_amount_mismatch",
    /// The Permit2 token differs from the required asset.
    Permit2TokenMismatch = "permit2_token_mismatch",
    /// The Permit2 signature is invalid.
    InvalidPermit2Signature = "invalid_permit2_signature",
    /// The Permit2 settlement call reverts in simulation.
    Permit2SimulationFailed = "permit2_simulation_failed",
    /// The exact Permit2 proxy has no code.
    Permit2ProxyNotDeployed = "permit2_proxy_not_deployed",
    /// The Permit2 nonce is already used.
    Permit2InvalidNonce = "permit2_invalid_nonce",
}

impl ExactEvmError {
    /// Parses a wire code.
    ///
    /// # Errors
    ///
    /// [`UnknownExactEvmError`] when the code is not in this table.
    pub fn parse(code: &str) -> Result<Self, UnknownExactEvmError> {
        Self::ALL
            .iter()
            .copied()
            .find(|variant| variant.as_str() == code)
            .ok_or(UnknownExactEvmError)
    }
}

impl AsErrorCode for ExactEvmError {
    fn error_code(&self) -> &'static str {
        self.as_str()
    }
}

impl fmt::Display for ExactEvmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

macro_rules! upto_evm_errors {
    ($($(#[$doc:meta])* $variant:ident = $code:literal,)+) => {
        /// A wire error code emitted by the upto EVM mechanism.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum UptoEvmError {
            $($(#[$doc])* $variant,)+
        }

        impl UptoEvmError {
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
    };
}

upto_evm_errors! {
    /// The upto asset transfer method is unknown or unimplemented.
    UnsupportedAssetTransferMethod = "invalid_upto_evm_unsupported_asset_transfer_method",
    /// An upto EIP-3009 authorization facilitator differs from the bound facilitator.
    Eip3009FacilitatorMismatch = "invalid_upto_evm_eip3009_facilitator_mismatch",
    /// An upto EIP-3009 payload nonce differs from the server-issued nonce.
    Eip3009NonceMismatch = "invalid_upto_evm_eip3009_nonce_mismatch",
    /// The settle-time amount exceeds the signed maximum.
    SettlementExceedsAmount = "invalid_upto_evm_payload_settlement_exceeds_amount",
    /// The Permit2 witness facilitator is not one of the facilitator's accounts.
    FacilitatorMismatch = "upto_facilitator_mismatch",
    /// Upto EIP-3009 does not support ERC-6492 envelopes.
    Eip3009Erc6492Unsupported = "invalid_upto_evm_eip3009_erc6492_unsupported",
    /// Upto EIP-3009 does not support EIP-2098 compact signatures.
    Eip3009CompactSignatureUnsupported = "invalid_upto_evm_eip3009_compact_signature_unsupported",
    /// Broadcasting or executing the upto settlement certainly failed.
    TransactionFailed = "invalid_upto_evm_transaction_failed",
}

impl UptoEvmError {
    /// Parses a wire code.
    ///
    /// # Errors
    ///
    /// [`UnknownUptoEvmError`] when the code is not in this table.
    pub fn parse(code: &str) -> Result<Self, UnknownUptoEvmError> {
        Self::ALL
            .iter()
            .copied()
            .find(|variant| variant.as_str() == code)
            .ok_or(UnknownUptoEvmError)
    }
}

impl AsErrorCode for UptoEvmError {
    fn error_code(&self) -> &'static str {
        self.as_str()
    }
}

impl fmt::Display for UptoEvmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The string is not an upto-EVM error code of this crate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("not an upto EVM error code")]
pub struct UnknownUptoEvmError;

impl FromStr for UptoEvmError {
    type Err = UnknownUptoEvmError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// The string is not an exact-EVM error code of this crate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("not an exact EVM error code")]
pub struct UnknownExactEvmError;

impl FromStr for ExactEvmError {
    type Err = UnknownExactEvmError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::ExactEvmError;

    #[test]
    fn all_codes_are_unique_and_round_trip() {
        let mut seen = BTreeSet::new();
        for code in ExactEvmError::ALL {
            assert!(seen.insert(code.as_str()), "{code} duplicated");
            assert_eq!(code.as_str().parse(), Ok(*code));
        }
    }

    #[test]
    fn table_matches_vendored_spec_and_reference_codes() {
        #[derive(serde::Deserialize)]
        struct Code {
            code: String,
        }
        #[derive(serde::Deserialize)]
        struct Codes {
            spec_codes: Vec<Code>,
            reference_codes: Vec<Code>,
        }
        let vendored: Codes =
            serde_json::from_str(include_str!("../tests/data/evm-codes.json")).unwrap();
        let ours: BTreeSet<_> = ExactEvmError::ALL.iter().map(|c| c.as_str()).collect();
        for spec in &vendored.spec_codes {
            assert!(
                ours.contains(spec.code.as_str()),
                "missing spec {}",
                spec.code
            );
        }
        let upstream: BTreeSet<_> = vendored
            .spec_codes
            .iter()
            .chain(vendored.reference_codes.iter())
            .map(|c| c.code.as_str())
            .collect();
        for code in &ours {
            assert!(upstream.contains(code), "{code} is not vendored");
        }
        assert!(
            !ours.contains("invalid_exact_evm_signature"),
            "the TypeScript spelling is a recorded divergence; the spec spelling wins"
        );
    }

    #[test]
    fn upto_codes_are_unique_round_trip_and_vendored() {
        use super::UptoEvmError;

        #[derive(serde::Deserialize)]
        struct Code {
            code: String,
        }
        #[derive(serde::Deserialize)]
        struct Codes {
            spec_codes: Vec<Code>,
            reference_codes: Vec<Code>,
        }

        let mut seen = BTreeSet::new();
        for code in UptoEvmError::ALL {
            assert!(seen.insert(code.as_str()), "{code} duplicated");
            assert_eq!(code.as_str().parse(), Ok(*code));
        }

        let vendored: Codes =
            serde_json::from_str(include_str!("../tests/data/upto-evm-codes.json")).unwrap();
        let ours: BTreeSet<_> = UptoEvmError::ALL.iter().map(|c| c.as_str()).collect();
        for spec in &vendored.spec_codes {
            assert!(
                ours.contains(spec.code.as_str()),
                "missing spec {}",
                spec.code
            );
        }
        let upstream: BTreeSet<_> = vendored
            .spec_codes
            .iter()
            .chain(vendored.reference_codes.iter())
            .map(|c| c.code.as_str())
            .collect();
        for code in &ours {
            assert!(upstream.contains(code), "{code} is not vendored");
        }
    }
}

//! Solana `exact` mechanism wire error codes.

use std::fmt;
use std::str::FromStr;

use r402_core::error::AsErrorCode;

macro_rules! svm_error_codes {
    ($($spec:literal $variant:ident = $code:literal,)+) => {
        /// A wire error code emitted by the Solana `exact` mechanism.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum SvmErrorCode {
            $(#[doc = concat!("`", $code, "`.")] $variant,)+
        }

        impl SvmErrorCode {
            /// Every code in the table, in table order.
            pub const ALL: &'static [Self] = &[$(Self::$variant,)+];

            /// The code as written on the wire.
            #[must_use]
            pub const fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $code,)+ }
            }

            /// Whether the code is named by the SVM scheme specification.
            #[must_use]
            pub const fn is_spec(self) -> bool {
                match self { $(Self::$variant => $spec,)+ }
            }
        }

        impl FromStr for SvmErrorCode {
            type Err = UnknownSvmErrorCode;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                match s {
                    $($code => Ok(Self::$variant),)+
                    _ => Err(UnknownSvmErrorCode),
                }
            }
        }
    };
}

svm_error_codes! {
    true InvalidLighthouseInstruction = "invalid_exact_svm_payload_invalid_lighthouse_instruction",
    true MemoCount = "invalid_exact_svm_payload_memo_count",
    true NoTransferInstruction = "invalid_exact_svm_payload_no_transfer_instruction",
    true SplitAuthorityMismatch = "invalid_exact_svm_payload_split_authority_mismatch",
    true InstructionsOrder = "invalid_exact_svm_payload_transaction_instructions_order",
    true UnknownInstruction = "invalid_exact_svm_payload_unknown_instruction",
    true PreflightPostflightFeePayerNotIsolated = "invalid_exact_svm_preflight_postflight_fee_payer_not_isolated",
    true PreflightPostflightTransferNotAllowed = "invalid_exact_svm_preflight_postflight_transfer_not_allowed",
    true SplitsInvalid = "invalid_exact_svm_splits_invalid",
    true SmartWalletAltResolutionNotAvailable = "invalid_exact_svm_smart_wallet_alt_resolution_not_available",
    // TypeScript: typescript/packages/mechanisms/svm/src/exact/facilitator/errors.ts:130.
    false SmartWalletAltResolutionFailed = "invalid_exact_svm_smart_wallet_alt_resolution_failed",
    // TypeScript: typescript/packages/mechanisms/svm/src/exact/facilitator/errors.ts:113.
    false SmartWalletFeePayerNotIsolated = "invalid_exact_svm_smart_wallet_fee_payer_not_isolated",
    // TypeScript: typescript/packages/mechanisms/svm/src/exact/facilitator/errors.ts:115.
    false SmartWalletMalformedComputeBudget = "invalid_exact_svm_smart_wallet_malformed_compute_budget",
    // TypeScript: typescript/packages/mechanisms/svm/src/exact/facilitator/errors.ts:117.
    false SmartWalletMalformedComputeLimit = "invalid_exact_svm_smart_wallet_malformed_compute_limit",
    // TypeScript: typescript/packages/mechanisms/svm/src/exact/facilitator/errors.ts:119.
    false SmartWalletMalformedComputePrice = "invalid_exact_svm_smart_wallet_malformed_compute_price",
    // TypeScript: typescript/packages/mechanisms/svm/src/exact/facilitator/errors.ts:121.
    false SmartWalletComputeUnitsTooHigh = "invalid_exact_svm_smart_wallet_compute_units_too_high",
    // TypeScript: typescript/packages/mechanisms/svm/src/exact/facilitator/errors.ts:123.
    false SmartWalletPriorityFeeTooHigh = "invalid_exact_svm_smart_wallet_priority_fee_too_high",
    // TypeScript: typescript/packages/mechanisms/svm/src/exact/facilitator/errors.ts:125.
    false SmartWalletUnsupportedComputeBudgetInstruction = "invalid_exact_svm_smart_wallet_unsupported_compute_budget_instruction",
    // TypeScript: typescript/packages/mechanisms/svm/src/exact/facilitator/errors.ts:131.
    false SmartWalletVerificationUnavailable = "invalid_exact_svm_smart_wallet_verification_not_available",
    // TypeScript: typescript/packages/mechanisms/svm/src/exact/facilitator/errors.ts:135.
    false SmartWalletSimulationFailed = "invalid_exact_svm_smart_wallet_simulation_failed",
    // TypeScript: typescript/packages/mechanisms/svm/src/exact/facilitator/errors.ts:136.
    false SmartWalletCannotDeriveDestinationAta = "invalid_exact_svm_smart_wallet_cannot_derive_destination_ata",
    // TypeScript: typescript/packages/mechanisms/svm/src/exact/facilitator/errors.ts:138.
    false SmartWalletNoTransferInSimulation = "invalid_exact_svm_smart_wallet_no_transfer_in_simulation",
    // TypeScript: typescript/packages/mechanisms/svm/src/exact/facilitator/errors.ts:140.
    false SmartWalletTransferMismatch = "invalid_exact_svm_smart_wallet_transfer_mismatch",
    // TypeScript: typescript/packages/mechanisms/svm/src/exact/facilitator/errors.ts:141.
    false SmartWalletMultipleMatchingTransfers = "invalid_exact_svm_smart_wallet_multiple_matching_transfers",
    // TypeScript: typescript/packages/mechanisms/svm/src/exact/facilitator/errors.ts:143.
    true SmartWalletProgramNotAllowed = "invalid_exact_svm_smart_wallet_program_not_allowed",
    // TypeScript: typescript/packages/mechanisms/svm/src/exact/facilitator/errors.ts:110.
    false PostSettlementTransferNotConfirmed = "post_settlement_transfer_not_confirmed",
    true SplitAtaCreationNotAuthorized = "split_ata_creation_not_authorized",
    true SplitCountExceeded = "split_count_exceeded",
    true SplitLegUnmatched = "split_leg_unmatched",
    true SplitRemainderNotPositive = "split_remainder_not_positive",
    true SplitUnexpectedTransfer = "split_unexpected_transfer",
    true UnsupportedTransactionVersion = "unsupported_transaction_version",
    false MissingFeePayer = "invalid_exact_svm_payload_missing_fee_payer",
    false FeePayerNotManagedByFacilitator = "invalid_exact_svm_fee_payer_not_managed_by_facilitator",
    false FeePayerMismatch = "invalid_exact_svm_fee_payer_mismatch",
    false TransactionCouldNotBeDecoded = "invalid_exact_svm_payload_transaction_could_not_be_decoded",
    false TransactionSizeExceeded = "invalid_exact_svm_payload_transaction_size_exceeded",
    false ExcessiveSigners = "invalid_exact_svm_payload_excessive_signers",
    false SignatureInvalid = "invalid_exact_svm_payload_signature_invalid",
    false ComputeLimitInstruction = "invalid_exact_svm_payload_transaction_instructions_compute_limit_instruction",
    false ComputeLimitInstructionTooHigh = "invalid_exact_svm_payload_transaction_instructions_compute_limit_instruction_too_high",
    false ComputePriceInstruction = "invalid_exact_svm_payload_transaction_instructions_compute_price_instruction",
    false ComputePriceInstructionTooHigh = "invalid_exact_svm_payload_transaction_instructions_compute_price_instruction_too_high",
    false FeePayerTransferringFunds = "invalid_exact_svm_payload_transaction_fee_payer_transferring_funds",
    false MintMismatch = "invalid_exact_svm_payload_mint_mismatch",
    false RecipientMismatch = "invalid_exact_svm_payload_recipient_mismatch",
    false AmountMismatch = "invalid_exact_svm_payload_amount_mismatch",
    false MemoMismatch = "invalid_exact_svm_payload_memo_mismatch",
    false TransactionSimulationFailed = "invalid_exact_svm_transaction_simulation_failed",
    false RecipientAtaMissing = "invalid_exact_svm_recipient_ata_missing",
    false RecipientAtaWrongProgramOwner = "invalid_exact_svm_recipient_ata_wrong_program_owner",
    false TransactionFailed = "invalid_exact_svm_transaction_failed",
}

impl SvmErrorCode {
    /// A rejection carrying this code.
    #[must_use]
    pub fn rejection(self) -> r402_core::error::Rejection {
        r402_core::error::Rejection::new(&self)
    }
}

impl AsErrorCode for SvmErrorCode {
    fn error_code(&self) -> &'static str {
        self.as_str()
    }
}

impl fmt::Display for SvmErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The string is not a code of the [`SvmErrorCode`] table.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("not an SVM error code")]
pub struct UnknownSvmErrorCode;

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use super::SvmErrorCode;

    #[test]
    fn table_round_trips_and_is_unique() {
        let mut seen = std::collections::BTreeSet::new();
        for code in SvmErrorCode::ALL {
            assert_eq!(SvmErrorCode::from_str(code.as_str()), Ok(*code));
            assert!(seen.insert(code.as_str()));
        }
        assert_eq!(SvmErrorCode::ALL.len(), 52);
    }
}

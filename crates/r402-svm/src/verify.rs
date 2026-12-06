#![allow(
    clippy::excessive_nesting,
    clippy::too_many_lines,
    reason = "verification is one ordered fail-fast pipeline"
)]

//! Read-only payment verification.

use std::str::FromStr;
use std::sync::Arc;

use r402_core::error::{ErrorCode, Fault, Rejection};
use r402_core::flow::check_accepted;
use r402_core::network::Network;
use r402_core::wire::PaymentRequest;
use solana_address::Address;

use crate::error::SvmErrorCode;
use crate::inspect::{Inspection, InstructionTuple, Terms, inspect};
use crate::programs::parse_mint;
use crate::provider::{ChainError, Provider};
use crate::transaction::{DecodedTransaction, decode};
use crate::wire::{ExactSvmExtra, ExactSvmPayload, legs};

/// Static sponsor policy applied by verification and settlement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Policy {
    /// Maximum compute units.
    pub max_compute_units: u32,
    /// Maximum micro-lamports per compute unit.
    pub max_compute_unit_price: u64,
    /// Maximum required signatures.
    pub max_signers: u8,
    /// Maximum split count.
    pub max_splits: u8,
    /// Whether recipient ATA creation is sponsor-funded.
    pub ata_creation_sponsored: bool,
    /// Optional preflight tuples.
    pub preflight: Vec<InstructionTuple>,
    /// Optional postflight tuples.
    pub postflight: Vec<InstructionTuple>,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            max_compute_units: 400_000,
            max_compute_unit_price: 5_000_000,
            max_signers: 2,
            max_splits: 0,
            ata_creation_sponsored: false,
            preflight: Vec::new(),
            postflight: Vec::new(),
        }
    }
}

/// The result of successful read-only verification.
#[derive(Clone, Debug)]
pub struct Checked {
    /// Buyer transfer authority.
    pub payer: Address,
    /// Static inspection facts.
    pub inspection: Inspection,
    /// Canonical decoded transaction.
    pub decoded: DecodedTransaction,
}

/// Read-only verifier. It has no signing or sending object by construction.
pub struct Verifier {
    /// Network this verifier serves.
    pub(crate) network: Network,
    /// Chain provider.
    pub(crate) provider: Arc<dyn Provider>,
    /// Facilitator fee-payer addresses.
    pub(crate) fee_payers: Vec<Address>,
    /// Static policy.
    pub(crate) policy: Policy,
}

impl Verifier {
    /// Creates a verifier.
    #[must_use]
    pub fn new(
        network: Network,
        provider: Arc<dyn Provider>,
        fee_payers: Vec<Address>,
        policy: Policy,
    ) -> Self {
        Self {
            network,
            provider,
            fee_payers,
            policy,
        }
    }

    /// Builds static inspection terms from authoritative requirements only.
    ///
    /// # Errors
    /// Returns the first requirement rejection.
    pub fn terms(
        &self,
        requirements: &r402_core::wire::PaymentRequirements,
    ) -> Result<(Terms, ExactSvmExtra), Rejection> {
        let extra = ExactSvmExtra::parse(requirements.extra.as_ref())?;
        if extra.splits.len() > usize::from(self.policy.max_splits) {
            return Err(SvmErrorCode::SplitCountExceeded.rejection());
        }
        if !self.policy.ata_creation_sponsored
            && (extra.ata_creation_required
                || extra.splits.iter().any(|split| split.ata_creation_required))
        {
            return Err(SvmErrorCode::SplitAtaCreationNotAuthorized.rejection());
        }
        let asset = Address::from_str(&requirements.asset)
            .map_err(|_| Rejection::new(&ErrorCode::InvalidPaymentRequirements))?;
        let pay_to = Address::from_str(&requirements.pay_to)
            .map_err(|_| Rejection::new(&ErrorCode::InvalidPaymentRequirements))?;
        let amount = requirements
            .amount
            .as_str()
            .parse::<u64>()
            .map_err(|_| Rejection::new(&ErrorCode::InvalidPaymentRequirements))?;
        let fee_payer = Address::from_str(&extra.fee_payer)
            .map_err(|_| Rejection::new(&ErrorCode::InvalidPaymentRequirements))?;
        let legs = legs(&pay_to, amount, &extra)?;
        Ok((
            Terms {
                amount,
                legs,
                asset,
                memo: extra.memo.as_deref().map(|text| text.as_bytes().to_vec()),
                fee_payer,
                signers: self.fee_payers.clone(),
                max_priority_fee_micro_lamports: self.policy.max_compute_unit_price,
                max_compute_units: self.policy.max_compute_units,
                max_required_signatures: self.policy.max_signers,
                max_splits: self.policy.max_splits,
                ata_creation_sponsored: self.policy.ata_creation_sponsored,
                preflight: self.policy.preflight.clone(),
                postflight: self.policy.postflight.clone(),
            },
            extra,
        ))
    }

    /// Verifies one payment without signing, sending or writing state.
    ///
    /// # Errors
    /// Returns a fault only for chain/provider infrastructure failures.
    pub async fn check(
        &self,
        request: &PaymentRequest,
    ) -> Result<Result<Checked, Rejection>, Fault> {
        let payload = &request.payment_payload;
        let requirements = &request.payment_requirements;
        if let Err(mismatch) = check_accepted(&payload.accepted, requirements) {
            return Ok(Err(Rejection::new(&mismatch)));
        }
        if requirements.network != self.network {
            return Ok(Err(Rejection::new(&ErrorCode::InvalidNetwork)));
        }
        if requirements.scheme.as_str() != "exact" {
            return Ok(Err(Rejection::new(&ErrorCode::UnsupportedScheme)));
        }
        let extra = match ExactSvmExtra::parse(requirements.extra.as_ref()) {
            Ok(extra) => extra,
            Err(rejection) => return Ok(Err(rejection)),
        };
        if !self
            .fee_payers
            .iter()
            .any(|fee_payer| fee_payer.to_string() == extra.fee_payer)
        {
            return Ok(Err(
                SvmErrorCode::FeePayerNotManagedByFacilitator.rejection()
            ));
        }
        let (terms, _extra) = match self.terms(requirements) {
            Ok(terms) => terms,
            Err(rejection) => return Ok(Err(rejection)),
        };
        let wire_payload = match ExactSvmPayload::from_object(&payload.payload) {
            Ok(payload) => payload,
            Err(rejection) => return Ok(Err(rejection)),
        };
        let decoded = match decode(&wire_payload.transaction) {
            Ok(decoded) => decoded,
            Err(rejection) => return Ok(Err(rejection)),
        };
        let inspection = match inspect(&decoded, &terms) {
            Ok(inspection) => inspection,
            Err(rejection) => return Ok(Err(rejection)),
        };
        let payer = inspection.payer.to_string();
        let payered = |mut rejection: Rejection| {
            rejection = rejection.with_payer(payer.clone());
            rejection
        };
        let mint = self.provider.account(&terms.asset).await?;
        let mint_error = match mint {
            None => Some("mint account is missing"),
            Some(account) if account.owner != inspection.token_program => {
                Some("mint is owned by the wrong token program")
            }
            Some(account) => parse_mint(&account.data)
                .filter(|parsed| parsed.decimals == inspection.decimals)
                .map_or(Some("mint decimals differ"), |_| None),
        };
        if let Some(message) = mint_error {
            return Ok(Err(payered(
                SvmErrorCode::MintMismatch.rejection().with_message(message),
            )));
        }
        let simulation = self.provider.simulate(decoded.wire(), false).await?;
        if let Some(error) = simulation.error {
            if error
                == (ChainError::InstructionError {
                    index: inspection.transfer_index,
                    custom: Some(1),
                })
            {
                return Ok(Err(payered(Rejection::new(&ErrorCode::InsufficientFunds))));
            }
            for destination in &inspection.destination_atas {
                if inspection.created_atas.contains(destination) {
                    continue;
                }
                match self.provider.account(destination).await? {
                    None => {
                        return Ok(Err(payered(SvmErrorCode::RecipientAtaMissing.rejection())));
                    }
                    Some(account) if account.owner != inspection.token_program => {
                        return Ok(Err(payered(
                            SvmErrorCode::RecipientAtaWrongProgramOwner.rejection(),
                        )));
                    }
                    Some(_) => {}
                }
            }
            return Ok(Err(payered(
                SvmErrorCode::TransactionSimulationFailed
                    .rejection()
                    .with_message(chain_error_name(error)),
            )));
        }
        for destination in &inspection.destination_atas {
            if inspection.created_atas.contains(destination) {
                continue;
            }
            match self.provider.account(destination).await? {
                None => return Ok(Err(payered(SvmErrorCode::RecipientAtaMissing.rejection()))),
                Some(account) if account.owner != inspection.token_program => {
                    return Ok(Err(payered(
                        SvmErrorCode::RecipientAtaWrongProgramOwner.rejection(),
                    )));
                }
                Some(_) => {}
            }
        }
        Ok(Ok(Checked {
            payer: inspection.payer,
            inspection,
            decoded,
        }))
    }
}

/// The safe, fixed text naming a chain-error kind.
#[must_use]
pub const fn chain_error_name(error: ChainError) -> &'static str {
    match error {
        ChainError::InstructionError { .. } => "instruction error",
        ChainError::BlockhashNotFound => "blockhash not found",
        ChainError::AlreadyProcessed => "already processed",
        ChainError::InsufficientFundsForFee => "insufficient funds for fee",
        ChainError::Other => "chain error",
    }
}

impl std::fmt::Debug for Verifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Verifier")
            .field("network", &self.network)
            .field("fee_payers", &self.fee_payers)
            .field("policy", &self.policy)
            .finish_non_exhaustive()
    }
}

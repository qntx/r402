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
use crate::lookup::resolve_account_keys;
use crate::programs::parse_mint;
use crate::provider::{ChainError, Provider};
use crate::transaction::{DecodedTransaction, decode};
use crate::wire::{ExactSvmExtra, ExactSvmPayload, legs};

/// The implicit static compute-unit ceiling.
pub const DEFAULT_MAX_COMPUTE_UNITS: u32 = 400_000;
/// The default Path 2 compute-unit ceiling.
pub const DEFAULT_SMART_WALLET_MAX_COMPUTE_UNITS: u32 = 400_000;
/// The default Path 2 priority-fee ceiling in micro-lamports per compute unit.
pub const DEFAULT_SMART_WALLET_MAX_PRIORITY_FEE_MICRO_LAMPORTS: u64 = 50_000;

/// Simulation-based smart-wallet verification policy.
///
/// Path 2 requires RPC endpoints that serve `getTransaction` with
/// transaction history; without that history settlement observation cannot
/// obtain the confirmed execution evidence it needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SmartWalletPolicy {
    /// Compute-unit ceiling for Path 2.
    pub max_compute_units: u32,
    /// Priority-fee ceiling in micro-lamports per compute unit.
    pub max_priority_fee_micro_lamports: u64,
    /// Programs allowed to wrap payment execution. The default is the
    /// seven-program specification allowlist; assigning another vector,
    /// including an empty one, is an explicit override.
    pub allowed_programs: Vec<Address>,
}

impl Default for SmartWalletPolicy {
    fn default() -> Self {
        Self {
            max_compute_units: DEFAULT_SMART_WALLET_MAX_COMPUTE_UNITS,
            max_priority_fee_micro_lamports: DEFAULT_SMART_WALLET_MAX_PRIORITY_FEE_MICRO_LAMPORTS,
            allowed_programs: vec![
                Address::from_str_const("SQDS4ep65T869zMMBKyuUq6aD6EgTu8psMjkvj52pCf"),
                Address::from_str_const("SMRTzfY6DfH5ik3TKiyLFfXexV8uSG3d2UksSCYdunG"),
                Address::from_str_const("SWiGmQedKzMz1tiTqoJCWeGDnGXfNBp2PkXLkpCAtQo"),
                Address::from_str_const("swigypWHEksbC64pWKwah1WTeh9JXwx8H1rJHLdbQMB"),
                Address::from_str_const("GovER5Lthms3bLBqWub97yVrMmEogzX7xNjdXpPPCVZw"),
                Address::from_str_const("CoREENxT6tW1HoK8ypY1SxRMZTcVPm7R94rH4PZNhX7d"),
                crate::programs::LIGHTHOUSE_PROGRAM,
            ],
        }
    }
}

/// Static sponsor policy applied by verification and settlement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Policy {
    /// Maximum compute units. `None` is the implicit default, not an explicit
    /// hard ceiling for path selection.
    pub max_compute_units: Option<u32>,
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
    /// Path 2 smart-wallet verification. `None` disables it.
    pub smart_wallet: Option<SmartWalletPolicy>,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            max_compute_units: None,
            max_compute_unit_price: crate::MAX_SPONSORED_COMPUTE_UNIT_PRICE,
            max_signers: 2,
            max_splits: 0,
            ata_creation_sponsored: false,
            preflight: Vec::new(),
            postflight: Vec::new(),
            smart_wallet: None,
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
        extra: &ExactSvmExtra,
    ) -> Result<Terms, Rejection> {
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
        let legs = legs(&pay_to, amount, extra)?;
        Ok(Terms {
            amount,
            legs,
            asset,
            memo: extra.memo.as_deref().map(|text| text.as_bytes().to_vec()),
            fee_payer,
            signers: self.fee_payers.clone(),
            max_priority_fee_micro_lamports: self.policy.max_compute_unit_price,
            max_compute_units: self
                .policy
                .max_compute_units
                .unwrap_or(DEFAULT_MAX_COMPUTE_UNITS),
            max_required_signatures: self.policy.max_signers,
            max_splits: self.policy.max_splits,
            ata_creation_sponsored: self.policy.ata_creation_sponsored,
            preflight: self.policy.preflight.clone(),
            postflight: self.policy.postflight.clone(),
        })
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
        let terms = match self.terms(requirements, &extra) {
            Ok(terms) => terms,
            Err(rejection) => return Ok(Err(rejection)),
        };
        let decoded = match decode_request(payload) {
            Ok(decoded) => decoded,
            Err(rejection) => return Ok(Err(rejection)),
        };
        let account_keys = match resolve_account_keys(&decoded, &*self.provider).await? {
            Ok(account_keys) => account_keys,
            Err(rejection) => return Ok(Err(rejection)),
        };
        let inspection = match inspect(&decoded, &account_keys, &terms) {
            Ok(inspection) => inspection,
            Err(failure) => return Ok(Err(failure.into_rejection())),
        };
        self.chain_check(decoded, inspection, terms.asset).await
    }

    async fn chain_check(
        &self,
        decoded: DecodedTransaction,
        inspection: Inspection,
        asset: Address,
    ) -> Result<Result<Checked, Rejection>, Fault> {
        let payer = inspection.payer.to_string();
        let payered = |rejection: Rejection| rejection.with_payer(payer.clone());
        let mint = self.provider.account(&asset).await?;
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
        let simulation = self.provider.simulate(decoded.wire(), false, false).await?;
        if let Some(error) = simulation.error {
            let base = simulation_rejection(error, inspection.transfer_index);
            if base.is(&ErrorCode::InsufficientFunds) {
                return Ok(Err(payered(base)));
            }
            if let Some(rejection) = self
                .destination_error(&inspection, inspection.token_program)
                .await?
            {
                return Ok(Err(payered(rejection)));
            }
            return Ok(Err(payered(base)));
        }
        Ok(Ok(Checked {
            payer: inspection.payer,
            inspection,
            decoded,
        }))
    }

    async fn destination_error(
        &self,
        inspection: &Inspection,
        token_program: Address,
    ) -> Result<Option<Rejection>, Fault> {
        for destination in &inspection.destination_atas {
            if inspection.created_atas.contains(destination) {
                continue;
            }
            let account = self.provider.account(destination).await?;
            if account.is_none() {
                return Ok(Some(SvmErrorCode::RecipientAtaMissing.rejection()));
            }
            if account.is_some_and(|account| account.owner != token_program) {
                return Ok(Some(
                    SvmErrorCode::RecipientAtaWrongProgramOwner.rejection(),
                ));
            }
        }
        Ok(None)
    }
}

fn decode_request(
    payload: &r402_core::wire::PaymentPayload,
) -> Result<DecodedTransaction, Rejection> {
    let wire_payload = ExactSvmPayload::from_object(&payload.payload)?;
    decode(&wire_payload.transaction)
}

/// Maps one simulation failure to the fixed verify/prepare rejection.
#[must_use]
pub fn simulation_rejection(error: ChainError, transfer_index: u8) -> Rejection {
    if error
        == (ChainError::InstructionError {
            index: transfer_index,
            custom: Some(1),
        })
    {
        Rejection::new(&ErrorCode::InsufficientFunds)
    } else {
        SvmErrorCode::TransactionSimulationFailed
            .rejection()
            .with_message(chain_error_name(error))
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

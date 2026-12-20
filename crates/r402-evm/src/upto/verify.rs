//! Read-only upto-EVM Permit2 verification.
//!
//! Verification performs pure payload binding before chain access, verifies
//! the signature over the signed maximum even at settle time, and simulates
//! the exact proxy call that settlement will send. A zero settle-time amount
//! is validated without time-window, allowance, balance, nonce-bitmap or
//! simulation checks because it sends no transaction and consumes nothing.

use std::sync::Arc;

use alloy_primitives::{Address, U256};
use r402_core::BoxFuture;
use r402_core::error::{ErrorCode, Fault, Rejection};
use r402_core::flow::{AcceptedMismatch, check_accepted};
use r402_core::mechanism::{Verified, VerifyContext};
use r402_core::network::Network;
use r402_core::wire::PaymentRequest;

use crate::eip712::TypedData;
use crate::error::{ExactEvmError, UptoEvmError};
use crate::networks::{PERMIT2, UPTO_ERC3009_PROXY, UPTO_PERMIT2_PROXY};
use crate::provider::{CallOutcome, CallRequest};
use crate::signature::{ClassifiedSignature, EcdsaSignature, has_erc6492_suffix};
use crate::verify::{
    ChainConfig, InvalidChainConfig, payer_rejection, settlement_signature, signature_valid,
};
use crate::wire::{
    UptoEip3009Payload, UptoEvmExtra, UptoEvmPayload, UptoMethod, UptoPermit2Payload,
    requirements_address, requirements_uint256, upto_eip3009_nonce_commitment,
};

fn classify_permit2_signature(bytes: &alloy_primitives::Bytes) -> ClassifiedSignature {
    if bytes.len() == 65
        && let Ok(signature) = EcdsaSignature::parse(bytes)
    {
        return ClassifiedSignature::Ecdsa(signature);
    }
    ClassifiedSignature::Contract(bytes.clone())
}

/// Upto-EVM facilitator state for one network.
pub struct UptoEvmFacilitator {
    pub(crate) network: Network,
    pub(crate) chain: ChainConfig,
    pub(crate) submitter: Arc<dyn crate::submitter::Submitter>,
    pub(crate) scheme: r402_core::scheme::Scheme,
    pub(crate) family: r402_core::network::NetworkPattern,
}

impl std::fmt::Debug for UptoEvmFacilitator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UptoEvmFacilitator")
            .field("network", &self.network)
            .field("chain", &self.chain)
            .field("signers", &self.signers())
            .finish_non_exhaustive()
    }
}

impl UptoEvmFacilitator {
    /// Creates a facilitator for exactly one network.
    ///
    /// # Errors
    ///
    /// [`InvalidChainConfig`] when the network is not canonical `eip155` or
    /// the submitter signs for another chain id.
    pub fn new(
        network: Network,
        chain: ChainConfig,
        submitter: Arc<dyn crate::submitter::Submitter>,
    ) -> Result<Self, InvalidChainConfig> {
        let Some(chain_id) = crate::networks::chain_id(&network) else {
            return Err(InvalidChainConfig::InvalidNetwork(network));
        };
        if submitter.chain_id() != chain_id {
            return Err(InvalidChainConfig::SubmitterChainMismatch {
                chain_id,
                submitter_chain_id: submitter.chain_id(),
            });
        }
        let scheme = "upto"
            .parse()
            .map_err(|_| InvalidChainConfig::InvalidNetwork(network.clone()))?;
        let family = "eip155:*"
            .parse()
            .map_err(|_| InvalidChainConfig::InvalidNetwork(network.clone()))?;
        Ok(Self {
            network,
            chain,
            submitter,
            scheme,
            family,
        })
    }

    /// Facilitator signer addresses in EIP-55 form.
    #[must_use]
    pub fn signers(&self) -> Vec<String> {
        self.submitter
            .accounts()
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    pub(crate) fn verify_payment<'a>(
        &'a self,
        request: &'a PaymentRequest,
        ctx: &'a VerifyContext,
        phase: UptoVerifyPhase,
    ) -> BoxFuture<'a, Result<Result<UptoVerification, Rejection>, Fault>> {
        Box::pin(async move {
            if request.payment_requirements.scheme.as_str() != "upto" {
                return Ok(Err(Rejection::new(&ErrorCode::UnsupportedScheme)));
            }
            let network = &request.payment_requirements.network;
            if network != &self.network {
                return Ok(Err(Rejection::new(&ErrorCode::InvalidNetwork)));
            }
            let Some(chain_id) = crate::networks::chain_id(network) else {
                return Ok(Err(Rejection::new(&ErrorCode::InvalidNetwork)));
            };
            let decoded = match decode_pure(request, chain_id) {
                Ok(decoded) => decoded,
                Err(rejection) => return Ok(Err(rejection)),
            };
            let accepted_amount = match phase {
                UptoVerifyPhase::Settle => {
                    match requirements_uint256(request.payment_payload.accepted.amount.as_str()) {
                        Ok(amount) => Some(amount),
                        Err(rejection) => return Ok(Err(rejection)),
                    }
                }
                UptoVerifyPhase::Verify => None,
            };
            if accepted_amount.is_some_and(|amount| amount != decoded.maximum()) {
                let mismatch = AcceptedMismatch::Amount;
                return Ok(Err(
                    Rejection::new(&mismatch).with_message(mismatch.to_string())
                ));
            }
            let mut authoritative = request.payment_requirements.clone();
            if phase == UptoVerifyPhase::Settle {
                authoritative.amount = request.payment_payload.accepted.amount.clone();
            }
            if let Err(mismatch) = check_accepted(&request.payment_payload.accepted, &authoritative)
            {
                return Ok(Err(
                    Rejection::new(&mismatch).with_message(mismatch.to_string())
                ));
            }
            verify_decoded(&self.chain, self.submitter.accounts(), decoded, ctx, phase).await
        })
    }

    /// Verifies a payment without signing, broadcasting or writing state.
    pub fn verify<'a>(
        &'a self,
        request: &'a PaymentRequest,
        ctx: &'a VerifyContext,
    ) -> BoxFuture<'a, Result<Result<Verified, Rejection>, Fault>> {
        Box::pin(async move {
            self.verify_payment(request, ctx, UptoVerifyPhase::Verify)
                .await
                .map(|outcome| {
                    outcome.map(|verification| Verified {
                        payer: Some(verification.payer.to_string()),
                    })
                })
        })
    }
}

/// Whether verification is serving `/verify` or the chain half of `/settle`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UptoVerifyPhase {
    /// The requirements amount is the signed maximum.
    Verify,
    /// The requirements amount is the actual charge, at most the signed maximum.
    Settle,
}

pub(crate) struct UptoVerification {
    pub(crate) payer: Address,
    pub(crate) decoded: UptoDecoded,
    pub(crate) settlement: crate::settle::SettlementCall,
}

pub(crate) struct UptoDecoded {
    pub(crate) typed_data: TypedData,
    pub(crate) chain_id: u64,
    pub(crate) asset: Address,
    pub(crate) pay_to: Address,
    pub(crate) amount: U256,
    pub(crate) facilitator: Address,
    pub(crate) payload: UptoEvmPayload,
    /// Complete `eip2612GasSponsoring` client data, when the payload carries
    /// it. Extraction is shape-level only; validation happens in the permit2
    /// verification branch.
    pub(crate) eip2612: Option<r402_extensions::eip2612_gas::Eip2612GasSponsoringInfo>,
}

impl UptoDecoded {
    /// The signed maximum the authorization covers.
    pub(crate) const fn maximum(&self) -> U256 {
        match &self.payload {
            UptoEvmPayload::Permit2(payload) => payload.permit2_authorization.permitted.amount,
            UptoEvmPayload::Eip3009(payload) => payload.authorization.value,
        }
    }
}

pub(crate) fn decode_pure(
    request: &PaymentRequest,
    chain_id: u64,
) -> Result<UptoDecoded, Rejection> {
    let requirements = &request.payment_requirements;
    let extra = UptoEvmExtra::decode(requirements.extra.as_ref())?;
    if extra.method() == UptoMethod::Unknown {
        return Err(Rejection::new(
            &UptoEvmError::UnsupportedAssetTransferMethod,
        ));
    }
    let Some(facilitator) = extra.facilitator_address else {
        return Err(Rejection::new(&ErrorCode::InvalidPaymentRequirements)
            .with_message("facilitatorAddress is required"));
    };
    let asset = requirements_address(&requirements.asset)?;
    let pay_to = requirements_address(&requirements.pay_to)?;
    let amount = requirements_uint256(requirements.amount.as_str())?;
    let payload = UptoEvmPayload::decode(&request.payment_payload.payload, extra.method())?;
    let typed_data = match &payload {
        UptoEvmPayload::Permit2(payload) => {
            TypedData::upto_permit2(chain_id, &payload.permit2_authorization)
        }
        UptoEvmPayload::Eip3009(payload) => {
            let (Some(name), Some(version)) = (extra.name, extra.version) else {
                return Err(crate::wire::missing_domain());
            };
            TypedData::upto_eip3009(name, version, chain_id, asset, &payload.authorization)
        }
    };
    let eip2612 = request
        .payment_payload
        .extensions
        .as_ref()
        .and_then(r402_extensions::eip2612_gas::extract);
    Ok(UptoDecoded {
        typed_data,
        chain_id,
        asset,
        pay_to,
        amount,
        facilitator,
        payload,
        eip2612,
    })
}

fn window_checks(
    payload: &UptoPermit2Payload,
    now: u64,
    settle_margin: bool,
) -> Result<(), Rejection> {
    let now = U256::from(now);
    let auth = &payload.permit2_authorization;
    // `/verify` answers the specification window (`validAfter <= now <=
    // deadline`, scheme_upto_evm.md:439 at pin b2028c6a). Settle-time
    // verification of a charge that sends a transaction additionally refuses
    // inside the propagation margin, as exact verification does (ruling U5).
    let margin = if settle_margin {
        U256::from(crate::verify::PROPAGATION_MARGIN_SECS)
    } else {
        U256::ZERO
    };
    if auth.deadline < now + margin {
        return Err(Rejection::new(&ExactEvmError::Permit2DeadlineExpired));
    }
    if auth.witness.valid_after > now {
        return Err(Rejection::new(&ExactEvmError::Permit2NotYetValid));
    }
    Ok(())
}

async fn verify_decoded(
    chain: &ChainConfig,
    accounts: Vec<Address>,
    decoded: UptoDecoded,
    ctx: &VerifyContext,
    phase: UptoVerifyPhase,
) -> Result<Result<UptoVerification, Rejection>, Fault> {
    match decoded.payload.clone() {
        UptoEvmPayload::Permit2(payload) => {
            verify_permit2(chain, accounts, decoded, payload, ctx, phase).await
        }
        UptoEvmPayload::Eip3009(payload) => {
            verify_eip3009(chain, accounts, decoded, payload, ctx, phase).await
        }
    }
}

fn eip3009_window_checks(
    payload: &UptoEip3009Payload,
    now: u64,
    settle_margin: bool,
) -> Result<(), Rejection> {
    let now = U256::from(now);
    let auth = &payload.authorization;
    // Both ERC-3009 bounds are exclusive: the token rejects
    // `block.timestamp <= validAfter` as not yet valid and
    // `block.timestamp >= validBefore` as expired
    // (`MockValidatingERC3009Token.sol:147-148` at pin b2028c6a).
    if auth.valid_after >= now {
        return Err(Rejection::new(&ExactEvmError::AuthorizationValidAfter));
    }
    // `/verify` answers the specification window (`validAfter < now <
    // validBefore`, scheme_upto_evm.md:188 at pin b2028c6a). Settle-time
    // verification of a charge that sends a transaction additionally refuses
    // inside the propagation margin, as exact verification does (ruling U5).
    let expired = if settle_margin {
        auth.valid_before < now + U256::from(crate::verify::PROPAGATION_MARGIN_SECS)
    } else {
        auth.valid_before <= now
    };
    if expired {
        return Err(Rejection::new(&ExactEvmError::AuthorizationValidBefore));
    }
    Ok(())
}

#[allow(
    clippy::too_many_lines,
    reason = "the mandated verification order is kept linear and auditable in one function"
)]
async fn verify_eip3009(
    chain: &ChainConfig,
    accounts: Vec<Address>,
    decoded: UptoDecoded,
    payload: UptoEip3009Payload,
    ctx: &VerifyContext,
    phase: UptoVerifyPhase,
) -> Result<Result<UptoVerification, Rejection>, Fault> {
    let provider = chain.provider.as_ref();
    let payer = payload.authorization.from;
    let auth = &payload.authorization;
    let maximum = auth.value;
    let zero_charge = phase == UptoVerifyPhase::Settle && decoded.amount == U256::ZERO;

    // Step 1: payload shape was validated at decode; the signature-shape
    // rejections come before every other check. An ERC-6492 envelope is
    // never unwrapped and an undeployed payer may only present a 65-byte
    // `r || s || v` signature; the 64-byte EIP-2098 form is distinct.
    let signature = &payload.signature;
    if has_erc6492_suffix(signature) {
        return Ok(Err(payer_rejection(
            &UptoEvmError::Eip3009Erc6492Unsupported,
            payer,
        )));
    }
    let classification = classify_permit2_signature(signature);
    let payer_code = provider.code(payer).await?;
    let payer_deployed = !payer_code.is_empty();
    if !payer_deployed {
        if signature.len() == 64 {
            return Ok(Err(payer_rejection(
                &UptoEvmError::Eip3009CompactSignatureUnsupported,
                payer,
            )));
        }
        if !matches!(classification, ClassifiedSignature::Ecdsa(_)) {
            return Ok(Err(payer_rejection(
                &ExactEvmError::PayloadSignature,
                payer,
            )));
        }
    }

    // Step 2: the facilitator address committed through the nonce must be
    // one of this facilitator's own submitter accounts.
    if !accounts.contains(&decoded.facilitator) {
        return Ok(Err(payer_rejection(
            &UptoEvmError::Eip3009FacilitatorMismatch,
            payer,
        )));
    }

    // Step 3: network agreement was established before decode; the
    // authorization recipient is always the canonical proxy, and the
    // signed value covers the maximum (at settle time, at least the
    // requested charge).
    if auth.to != UPTO_ERC3009_PROXY {
        return Ok(Err(payer_rejection(
            &ExactEvmError::PayloadRecipientMismatch,
            payer,
        )));
    }
    match phase {
        UptoVerifyPhase::Verify if maximum != decoded.amount => {
            return Ok(Err(payer_rejection(
                &ExactEvmError::AuthorizationValueMismatch,
                payer,
            )));
        }
        UptoVerifyPhase::Settle if decoded.amount > maximum => {
            return Ok(Err(payer_rejection(
                &UptoEvmError::SettlementExceedsAmount,
                payer,
            )));
        }
        _ => {}
    }

    // Step 4: the nonce is the commitment to the chain, token, recipient,
    // facilitator and salt of this payment and no other.
    let expected_nonce = upto_eip3009_nonce_commitment(
        decoded.chain_id,
        decoded.asset,
        decoded.pay_to,
        decoded.facilitator,
        payload.salt,
    );
    if auth.nonce != expected_nonce {
        return Ok(Err(payer_rejection(
            &UptoEvmError::Eip3009NonceMismatch,
            payer,
        )));
    }

    // Step 5: the ReceiveWithAuthorization signature over the signed
    // maximum in the token domain.
    let digest = decoded.typed_data.signing_hash();
    match signature_valid(
        provider,
        payer,
        payer_deployed,
        digest,
        signature,
        &classification,
        true,
    )
    .await?
    {
        crate::verify::SignatureVerdict::Valid => {}
        crate::verify::SignatureVerdict::Invalid => {
            return Ok(Err(payer_rejection(
                &ExactEvmError::PayloadSignature,
                payer,
            )));
        }
        crate::verify::SignatureVerdict::NonCanonical => {
            return Ok(Err(payer_rejection(
                &ExactEvmError::NonCanonicalSignature,
                payer,
            )));
        }
    }

    let settlement_signature = settlement_signature(&classification, payer_deployed, signature);
    let settlement_amount = match phase {
        UptoVerifyPhase::Verify => maximum,
        UptoVerifyPhase::Settle => decoded.amount,
    };
    let settlement = crate::upto::settle::upto_eip3009_settlement_call(
        decoded.asset,
        auth,
        decoded.pay_to,
        decoded.facilitator,
        payload.salt,
        settlement_amount,
        settlement_signature,
    );

    // A zero charge sends no transaction: steps 1–5 above validated the
    // payload, facilitator binding, nonce commitment and signature, and
    // the time-window, unused-authorization, balance and simulation
    // checks are skipped because no funds move.
    if zero_charge {
        return Ok(Ok(UptoVerification {
            payer,
            decoded,
            settlement,
        }));
    }

    // Step 6: exclusive time bounds and the unused-authorization state.
    let settle_margin = phase == UptoVerifyPhase::Settle && decoded.amount != U256::ZERO;
    if let Err(rejection) = eip3009_window_checks(&payload, ctx.now.as_secs(), settle_margin) {
        return Ok(Err(rejection.with_payer(payer.to_string())));
    }
    if provider.code(decoded.asset).await?.is_empty() {
        return Ok(Err(payer_rejection(
            &ExactEvmError::AssetNotDeployedContract,
            payer,
        )));
    }
    if provider.code(UPTO_ERC3009_PROXY).await?.is_empty() {
        return Ok(Err(payer_rejection(
            &ExactEvmError::Permit2ProxyNotDeployed,
            payer,
        )));
    }
    let caller = Some(decoded.facilitator);
    let used = crate::verify::call_u256(
        provider,
        decoded.asset,
        crate::settle::authorization_state(payer, auth.nonce),
        caller,
    )
    .await?;
    if used != U256::ZERO {
        return Ok(Err(payer_rejection(
            &ExactEvmError::NonceAlreadyUsed,
            payer,
        )));
    }

    // Step 7: the client must hold the entire signed maximum, since every
    // settlement pulls it before paying and refunding.
    let balance = crate::verify::call_u256(
        provider,
        decoded.asset,
        crate::settle::balance_of(payer),
        caller,
    )
    .await?;
    if balance < maximum {
        return Ok(Err(payer_rejection(&ErrorCode::InsufficientFunds, payer)));
    }

    // Step 8: simulate exactly the call settlement will broadcast — the
    // full maximum at verify time, the metered charge at settle time.
    let outcome = provider
        .call(&CallRequest {
            from: caller,
            to: settlement.to,
            data: settlement.data.clone(),
        })
        .await?;
    if matches!(outcome, CallOutcome::Reverted(_)) {
        return Ok(Err(payer_rejection(
            &ExactEvmError::TransactionSimulationFailed,
            payer,
        )));
    }

    Ok(Ok(UptoVerification {
        payer,
        decoded,
        settlement,
    }))
}

#[allow(
    clippy::too_many_lines,
    reason = "the mandated verification order is kept linear and auditable in one function"
)]
async fn verify_permit2(
    chain: &ChainConfig,
    accounts: Vec<Address>,
    decoded: UptoDecoded,
    permit2_payload: UptoPermit2Payload,
    ctx: &VerifyContext,
    phase: UptoVerifyPhase,
) -> Result<Result<UptoVerification, Rejection>, Fault> {
    let provider = chain.provider.as_ref();
    let payer = permit2_payload.permit2_authorization.from;
    let zero_charge = phase == UptoVerifyPhase::Settle && decoded.amount == U256::ZERO;

    // Phase 3's first three checks bind the proxy, recipient and witness
    // facilitator before any chain access.
    let auth = &permit2_payload.permit2_authorization;
    if auth.spender != UPTO_PERMIT2_PROXY {
        return Ok(Err(payer_rejection(
            &ExactEvmError::InvalidPermit2Spender,
            payer,
        )));
    }
    if auth.witness.to != decoded.pay_to {
        return Ok(Err(payer_rejection(
            &ExactEvmError::InvalidPermit2RecipientMismatch,
            payer,
        )));
    }
    if auth.witness.facilitator != decoded.facilitator
        || !accounts.contains(&auth.witness.facilitator)
    {
        return Ok(Err(payer_rejection(
            &UptoEvmError::FacilitatorMismatch,
            payer,
        )));
    }

    // Step 4 is the signature over the signed Permit2 maximum. In particular
    // settle-time verification never substitutes the metered amount into the
    // typed data: `decoded.typed_data` is built only from the signed payload.
    let signature = &permit2_payload.signature;
    let classification = classify_permit2_signature(signature);
    let payer_code = provider.code(payer).await?;
    let payer_deployed = !payer_code.is_empty();
    let digest = decoded.typed_data.signing_hash();
    match signature_valid(
        provider,
        payer,
        payer_deployed,
        digest,
        signature,
        &classification,
        false,
    )
    .await?
    {
        crate::verify::SignatureVerdict::Valid => {}
        crate::verify::SignatureVerdict::Invalid
        | crate::verify::SignatureVerdict::NonCanonical => {
            return Ok(Err(payer_rejection(
                &ExactEvmError::InvalidPermit2Signature,
                payer,
            )));
        }
    }

    let maximum = permit2_payload.permit2_authorization.permitted.amount;
    let simulation_amount = match phase {
        UptoVerifyPhase::Verify => maximum,
        UptoVerifyPhase::Settle => decoded.amount,
    };
    let settlement_signature = settlement_signature(&classification, payer_deployed, signature);

    // A zero charge sends no transaction and consumes neither allowance nor
    // the unordered nonce. It still must be a correctly bound, signed payload.
    if zero_charge {
        if permit2_payload.permit2_authorization.permitted.token != decoded.asset {
            return Ok(Err(payer_rejection(
                &ExactEvmError::Permit2TokenMismatch,
                payer,
            )));
        }
        return Ok(Ok(UptoVerification {
            payer,
            decoded,
            settlement: crate::upto::settle::upto_permit2_settlement_call(
                &permit2_payload.permit2_authorization,
                simulation_amount,
                settlement_signature,
            ),
        }));
    }

    // Deployment is a precondition of the allowance, balance and simulation
    // reads. Phase 3 checks the phase-dependent amount: the signed maximum at
    // /verify and the actual charge at /settle.
    if provider.code(decoded.asset).await?.is_empty() {
        return Ok(Err(payer_rejection(
            &ExactEvmError::AssetNotDeployedContract,
            payer,
        )));
    }
    if provider.code(UPTO_PERMIT2_PROXY).await?.is_empty() {
        return Ok(Err(payer_rejection(
            &ExactEvmError::Permit2ProxyNotDeployed,
            payer,
        )));
    }

    let caller = Some(permit2_payload.permit2_authorization.witness.facilitator);
    // The permit replaces the allowance step only: the balance and
    // nonce-bitmap checks below apply to every Permit2 payload. The extension
    // amount binds the signed maximum because the proxy enforces
    // `permit2612.value == permit.permitted.amount`.
    let eip2612_permit = match decoded.eip2612.as_ref() {
        Some(info) => {
            let not_before = ctx.now.as_secs() + crate::verify::PROPAGATION_MARGIN_SECS;
            match crate::gas_sponsoring::verify_extension(
                provider,
                info,
                payer,
                decoded.asset,
                maximum,
                not_before,
                caller,
            )
            .await?
            {
                Ok(permit) => Some(permit),
                Err(rejection) => return Ok(Err(rejection)),
            }
        }
        None => None,
    };
    let funds_amount = simulation_amount;
    if eip2612_permit.is_none() {
        let allowance = crate::verify::call_u256(
            provider,
            decoded.asset,
            crate::settle::allowance(payer, PERMIT2),
            caller,
        )
        .await?;
        if allowance < funds_amount {
            return Ok(Err(payer_rejection(
                &ErrorCode::Permit2AllowanceRequired,
                payer,
            )));
        }
    }
    let balance = crate::verify::call_u256(
        provider,
        decoded.asset,
        crate::settle::balance_of(payer),
        caller,
    )
    .await?;
    if balance < funds_amount {
        return Ok(Err(payer_rejection(&ErrorCode::InsufficientFunds, payer)));
    }

    // The equality form is verify-time only. Settlement uses the ceiling as a
    // maximum and rejects only amounts above it.
    match phase {
        UptoVerifyPhase::Verify if maximum != decoded.amount => {
            return Ok(Err(payer_rejection(
                &ExactEvmError::Permit2AmountMismatch,
                payer,
            )));
        }
        UptoVerifyPhase::Settle if decoded.amount > maximum => {
            return Ok(Err(payer_rejection(
                &UptoEvmError::SettlementExceedsAmount,
                payer,
            )));
        }
        _ => {}
    }
    let settle_margin = phase == UptoVerifyPhase::Settle && decoded.amount != U256::ZERO;
    if let Err(rejection) = window_checks(&permit2_payload, ctx.now.as_secs(), settle_margin) {
        return Ok(Err(rejection.with_payer(payer.to_string())));
    }
    if permit2_payload.permit2_authorization.permitted.token != decoded.asset {
        return Ok(Err(payer_rejection(
            &ExactEvmError::Permit2TokenMismatch,
            payer,
        )));
    }

    let word = auth.nonce >> 8;
    let bitmap = crate::verify::call_u256(
        provider,
        PERMIT2,
        crate::settle::nonce_bitmap(payer, word),
        caller,
    )
    .await?;
    let bit_index = auth.nonce & U256::from(255);
    let bit = (bitmap >> bit_index) & U256::from(1);
    if bit != U256::ZERO {
        return Ok(Err(payer_rejection(
            &ExactEvmError::Permit2InvalidNonce,
            payer,
        )));
    }

    let settlement = match eip2612_permit {
        Some(permit) => crate::upto::settle::upto_permit2_settle_with_permit_call(
            permit,
            &permit2_payload.permit2_authorization,
            simulation_amount,
            settlement_signature,
        ),
        None => crate::upto::settle::upto_permit2_settlement_call(
            &permit2_payload.permit2_authorization,
            simulation_amount,
            settlement_signature,
        ),
    };
    let outcome = provider
        .call(&CallRequest {
            from: caller,
            to: settlement.to,
            data: settlement.data.clone(),
        })
        .await?;
    if matches!(outcome, CallOutcome::Reverted(_)) {
        return Ok(Err(payer_rejection(
            &ExactEvmError::Permit2SimulationFailed,
            payer,
        )));
    }

    Ok(Ok(UptoVerification {
        payer,
        decoded,
        settlement,
    }))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use alloy_sol_types::SolValue;
    use futures_executor::block_on;
    use r402_core::error::ErrorCode;
    use r402_core::mechanism::Verified;

    use super::*;
    use crate::upto::testutil::{
        ASSET, FACILITATOR, NOW, TestProvider, UPTO_SETTLE_SIGNATURE, make_facilitator, payload,
        request, settle_request, signed_payload, verify_ctx,
    };

    fn verify_outcome(
        facilitator: &UptoEvmFacilitator,
        request: &PaymentRequest,
        now: u64,
    ) -> Result<Verified, Rejection> {
        block_on(facilitator.verify(request, &verify_ctx(now))).unwrap()
    }

    fn rejection_for(request: &PaymentRequest) -> Rejection {
        let provider = Arc::new(TestProvider::default());
        let (facilitator, _) = make_facilitator(provider);
        verify_outcome(&facilitator, request, NOW).unwrap_err()
    }

    fn settle_rejection_for(request: &PaymentRequest, now: u64) -> Rejection {
        let provider = Arc::new(TestProvider::default());
        let (facilitator, _) = make_facilitator(provider);
        match block_on(facilitator.verify_payment(
            request,
            &verify_ctx(now),
            UptoVerifyPhase::Settle,
        ))
        .unwrap()
        {
            Ok(_) => panic!("settle verification accepted"),
            Err(rejection) => rejection,
        }
    }

    fn valid_authorization_payload() -> UptoPermit2Payload {
        payload()
    }

    /// req: SCHEME-UPTO-EVM-066, SCHEME-UPTO-EVM-074
    #[test]
    fn valid_permit2_payment_verifies() {
        let provider = Arc::new(TestProvider::default());
        let (facilitator, _) = make_facilitator(provider);
        let verified = verify_outcome(&facilitator, &request(valid_authorization_payload()), NOW)
            .unwrap_or_else(|e| panic!("valid payment rejected: {e:?}"));
        assert_eq!(verified.payer.as_deref(), Some(PAYER.to_string().as_str()));
    }

    /// req: SCHEME-UPTO-EVM-066, SCHEME-UPTO-EVM-086
    #[test]
    fn verification_reads_and_simulation_follow_the_specified_order_and_amount() {
        let provider = Arc::new(TestProvider::default());
        let (facilitator, _) = make_facilitator(provider.clone());
        verify_outcome(&facilitator, &request(valid_authorization_payload()), NOW)
            .unwrap_or_else(|e| panic!("valid payment rejected: {e:?}"));
        let calls = provider.state().calls;
        let position = |signature: &str| {
            let selector = crate::settle::selector(signature);
            calls
                .iter()
                .position(|(_, _, found, _)| *found == selector)
                .unwrap_or_else(|| panic!("missing {signature} call"))
        };
        let allowance = position("allowance(address,address)");
        let balance = position("balanceOf(address)");
        let nonce = position("nonceBitmap(address,uint256)");
        let simulation = position(UPTO_SETTLE_SIGNATURE);
        assert!(allowance < balance);
        assert!(balance < nonce);
        assert!(nonce < simulation);
        let (to, from, _, data) = &calls[simulation];
        assert_eq!(*from, Some(FACILITATOR));
        let expectation = crate::upto::settle::decode_upto_transfer_expectation(*to, data)
            .expect("simulation calldata must decode");
        assert_eq!(expectation.amount, U256::from(10_000_u64));
        assert_eq!(expectation.facilitator, FACILITATOR);
    }

    /// req: SCHEME-UPTO-EVM-085
    #[test]
    fn wrong_network_is_rejected_before_payload_checks() {
        let mut request = request(valid_authorization_payload());
        for requirements in [
            &mut request.payment_requirements,
            &mut request.payment_payload.accepted,
        ] {
            requirements.network = "eip155:1".parse().unwrap();
        }
        let rejection = rejection_for(&request);
        assert_eq!(rejection.code(), ErrorCode::InvalidNetwork.as_str());
    }

    /// req: SCHEME-UPTO-EVM-002, SCHEME-UPTO-EVM-003, SCHEME-UPTO-EVM-123
    #[test]
    fn unknown_methods_are_scheme_rejections() {
        for method in ["erc7710", "erc20"] {
            let request = crate::upto::testutil::request_with_amounts(
                valid_authorization_payload(),
                "10000",
                "10000",
                Some(method),
            );
            let rejection = rejection_for(&request);
            assert_eq!(
                rejection.code(),
                UptoEvmError::UnsupportedAssetTransferMethod.as_str(),
                "{method}"
            );
        }
    }

    #[test]
    fn erc20_gas_sponsoring_extension_data_is_ignored() {
        // r402 never implements the erc20ApprovalGasSponsoring extension:
        // its data neither rejects nor alters the plain permit2 path.
        let mut request = request(valid_authorization_payload());
        let mut extensions = r402_core::wire::Object::new();
        extensions.insert(
            "erc20ApprovalGasSponsoring".to_owned(),
            serde_json::json!({"info": {"signedTransaction": "0xdeadbeef"}}),
        );
        request.payment_payload.extensions = Some(r402_core::wire::Extensions(extensions));

        // With a sufficient allowance the payment verifies as a plain settle.
        let provider = Arc::new(TestProvider::default());
        provider.set_word(
            "allowance(address,address)",
            U256::from(crate::upto::testutil::MAX_AMOUNT),
        );
        provider.set_word(
            "balanceOf(address)",
            U256::from(crate::upto::testutil::MAX_AMOUNT),
        );
        let (facilitator, _) = make_facilitator(provider.clone());
        let verified = verify_outcome(&facilitator, &request, NOW);
        assert!(verified.is_ok(), "erc20 data with allowance: {verified:?}");
        let allowance_selector = crate::settle::selector("allowance(address,address)");
        let state = provider.state();
        assert!(
            state
                .calls
                .iter()
                .any(|(_, _, selector, _)| *selector == allowance_selector),
            "the plain path reads the allowance"
        );

        // Without an allowance the answer is the plain-path rejection, never
        // a gas-sponsoring verdict.
        let provider = Arc::new(TestProvider::default());
        provider.set_word("allowance(address,address)", U256::ZERO);
        let (facilitator, _) = make_facilitator(provider);
        let rejection = verify_outcome(&facilitator, &request, NOW).unwrap_err();
        assert_eq!(
            rejection.code(),
            ErrorCode::Permit2AllowanceRequired.as_str()
        );
    }

    /// req: SCHEME-UPTO-EVM-110
    #[test]
    fn malformed_requirements_and_missing_facilitator_are_invalid_requirements() {
        let mut request = request(valid_authorization_payload());
        request.payment_requirements.extra = None;
        request.payment_payload.accepted.extra = None;
        let rejection = rejection_for(&request);
        assert_eq!(
            rejection.code(),
            ErrorCode::InvalidPaymentRequirements.as_str()
        );
    }

    /// req: SCHEME-UPTO-EVM-067, SCHEME-UPTO-EVM-068
    #[test]
    fn wrong_spender_is_rejected() {
        let mut auth = crate::upto::testutil::authorization();
        auth.spender = crate::networks::EXACT_PERMIT2_PROXY;
        let rejection = rejection_for(&request(signed_payload(auth)));
        assert_eq!(
            rejection.code(),
            ExactEvmError::InvalidPermit2Spender.as_str()
        );
    }

    /// req: SCHEME-UPTO-009, SCHEME-UPTO-010, SCHEME-UPTO-EVM-069, SCHEME-UPTO-EVM-070
    #[test]
    fn wrong_witness_recipient_is_rejected() {
        let mut auth = crate::upto::testutil::authorization();
        auth.witness.to = PAYER;
        let rejection = rejection_for(&request(signed_payload(auth)));
        assert_eq!(
            rejection.code(),
            ExactEvmError::InvalidPermit2RecipientMismatch.as_str()
        );
    }

    /// req: SCHEME-UPTO-EVM-071, SCHEME-UPTO-EVM-072, SCHEME-UPTO-EVM-073
    #[test]
    fn witness_facilitator_outside_the_pool_is_rejected() {
        let mut auth = crate::upto::testutil::authorization();
        auth.witness.facilitator = PAYER;
        let rejection = rejection_for(&request(signed_payload(auth)));
        assert_eq!(rejection.code(), UptoEvmError::FacilitatorMismatch.as_str());
    }

    #[test]
    fn witness_facilitator_must_equal_the_requirements_facilitator() {
        let mut request = request(valid_authorization_payload());
        for requirements in [
            &mut request.payment_requirements,
            &mut request.payment_payload.accepted,
        ] {
            requirements.extra.as_mut().unwrap().insert(
                "facilitatorAddress".to_owned(),
                serde_json::Value::String(OTHER_ACCOUNT.to_string()),
            );
        }
        let rejection = rejection_for(&request);
        assert_eq!(
            rejection.code(),
            UptoEvmError::FacilitatorMismatch.as_str(),
            "another pooled account is still not the account the requirements name"
        );
    }

    /// req: SCHEME-UPTO-015, SCHEME-UPTO-EVM-082, SCHEME-UPTO-EVM-085
    #[test]
    fn token_and_verify_amount_mismatches_are_rejected() {
        let mut auth = crate::upto::testutil::authorization();
        auth.permitted.token = FACILITATOR;
        let rejection = rejection_for(&request(signed_payload(auth)));
        assert_eq!(
            rejection.code(),
            ExactEvmError::Permit2TokenMismatch.as_str()
        );

        let request = crate::upto::testutil::request_with_amounts(
            valid_authorization_payload(),
            "9000",
            "9000",
            Some("permit2"),
        );
        let rejection = rejection_for(&request);
        assert_eq!(
            rejection.code(),
            ExactEvmError::Permit2AmountMismatch.as_str()
        );
    }

    /// req: SCHEME-UPTO-007, SCHEME-UPTO-EVM-083, SCHEME-UPTO-EVM-084, SCHEME-UPTO-EVM-134
    #[test]
    fn expired_deadline_and_future_valid_after_are_rejected() {
        let mut auth = crate::upto::testutil::authorization();
        auth.deadline = U256::from(99);
        let rejection = rejection_for(&request(signed_payload(auth)));
        assert_eq!(
            rejection.code(),
            ExactEvmError::Permit2DeadlineExpired.as_str()
        );

        let mut auth = crate::upto::testutil::authorization();
        auth.deadline = U256::from(NOW);
        let provider = Arc::new(TestProvider::default());
        let (facilitator, _) = make_facilitator(provider);
        assert!(
            verify_outcome(&facilitator, &request(signed_payload(auth)), NOW).is_ok(),
            "the inclusive upper bound accepts deadline == now"
        );

        let mut auth = crate::upto::testutil::authorization();
        auth.witness.valid_after = U256::from(NOW);
        let provider = Arc::new(TestProvider::default());
        let (facilitator, _) = make_facilitator(provider);
        assert!(
            verify_outcome(&facilitator, &request(signed_payload(auth)), NOW).is_ok(),
            "the inclusive lower bound accepts validAfter == now"
        );

        let mut auth = crate::upto::testutil::authorization();
        auth.witness.valid_after = U256::from(101);
        let rejection = rejection_for(&request(signed_payload(auth)));
        assert_eq!(rejection.code(), ExactEvmError::Permit2NotYetValid.as_str());
    }

    /// req: SCHEME-UPTO-EVM-074, SCHEME-UPTO-EVM-153, SCHEME-UPTO-EVM-154
    #[test]
    fn erc6492_envelopes_are_never_unwrapped() {
        let valid = valid_authorization_payload();
        let mut encoded = (
            crate::networks::MULTICALL3,
            alloy_primitives::Bytes::new(),
            valid.signature.clone(),
        )
            .abi_encode_params();
        encoded.extend_from_slice(crate::networks::ERC6492_MAGIC.as_slice());
        let mut wrapped = valid.clone();
        wrapped.signature = alloy_primitives::Bytes::from(encoded);

        let rejection = rejection_for(&request(wrapped.clone()));
        assert_eq!(
            rejection.code(),
            ExactEvmError::InvalidPermit2Signature.as_str(),
            "an undeployed payer cannot use an ERC-6492 preparation envelope"
        );

        let provider = Arc::new(TestProvider::default());
        provider.set_code(PAYER, alloy_primitives::Bytes::from_static(&[1]));
        let digest = TypedData::upto_permit2(84_532, &valid.permit2_authorization).signing_hash();
        let mut magic = vec![0_u8; 32];
        magic[..4].copy_from_slice(&crate::networks::ERC1271_MAGIC);
        provider.set_exact_response(
            crate::settle::erc1271_is_valid_signature(digest, valid.signature),
            alloy_primitives::Bytes::from(magic),
        );
        let rejection = rejection_with_provider(provider, &request(wrapped));
        assert_eq!(
            rejection.code(),
            ExactEvmError::InvalidPermit2Signature.as_str(),
            "the verifier must pass the envelope as opaque ERC-1271 bytes, never strip it to the valid inner signature"
        );
    }

    /// req: SCHEME-UPTO-EVM-154
    #[test]
    fn compact_eip2098_eoa_signatures_are_rejected() {
        let valid = valid_authorization_payload();
        let bytes = valid.signature.to_vec();
        let r_bytes: [u8; 32] = bytes[..32].try_into().unwrap();
        let s_bytes: [u8; 32] = bytes[32..64].try_into().unwrap();
        let r = U256::from_be_bytes(r_bytes);
        let s_value = U256::from_be_bytes(s_bytes);
        let digest = TypedData::upto_permit2(84_532, &valid.permit2_authorization).signing_hash();
        assert_eq!(
            alloy_primitives::Signature::new(r, s_value, bytes[64] == 28)
                .recover_address_from_prehash(&digest)
                .ok(),
            Some(PAYER),
            "test construction must start from the valid 65-byte signature"
        );
        let mut vs = s_value;
        if bytes[64] == 28 {
            vs |= U256::from(1) << U256::from(255);
        }
        let mut compact = Vec::with_capacity(64);
        compact.extend_from_slice(&r.to_be_bytes::<32>());
        compact.extend_from_slice(&vs.to_be_bytes::<32>());
        let mut compact_payload = valid;
        compact_payload.signature = alloy_primitives::Bytes::from(compact);
        let rejection = rejection_for(&request(compact_payload));
        assert_eq!(
            rejection.code(),
            ExactEvmError::InvalidPermit2Signature.as_str(),
            "the compact EIP-2098 wire length is unsupported even for the same low-s signature"
        );
    }

    /// req: SCHEME-UPTO-EVM-155
    #[test]
    fn deployed_contract_wallets_may_use_arbitrary_erc1271_signature_bytes() {
        let mut contract_signed = valid_authorization_payload();
        contract_signed.signature = alloy_primitives::Bytes::from_static(&[1, 2, 3]);
        let provider = Arc::new(TestProvider::default());
        provider.set_code(PAYER, alloy_primitives::Bytes::from_static(&[1]));
        let mut magic = vec![0_u8; 32];
        magic[..4].copy_from_slice(&crate::networks::ERC1271_MAGIC);
        let digest =
            TypedData::upto_permit2(84_532, &contract_signed.permit2_authorization).signing_hash();
        provider.set_exact_response(
            crate::settle::erc1271_is_valid_signature(digest, contract_signed.signature.clone()),
            alloy_primitives::Bytes::from(magic),
        );
        let (facilitator, _) = make_facilitator(provider);
        assert!(
            verify_outcome(&facilitator, &request(contract_signed), NOW).is_ok(),
            "an ERC-1271 wallet, not the facilitator, defines the contract signature encoding"
        );
    }

    /// req: SCHEME-UPTO-EVM-074
    #[test]
    fn high_s_eoa_signatures_are_valid_permit2_signatures() {
        let mut high_s_payload = valid_authorization_payload();
        let mut bytes = high_s_payload.signature.to_vec();
        let s_bytes: [u8; 32] = bytes[32..64].try_into().unwrap();
        let s_value = U256::from_be_bytes(s_bytes);
        let n = alloy_primitives::uint!(
            0xFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFEBAAEDCE6AF48A03BBFD25E8CD0364141_U256
        );
        bytes[32..64].copy_from_slice(&(n - s_value).to_be_bytes::<32>());
        bytes[64] = if bytes[64] == 27 { 28 } else { 27 };
        high_s_payload.signature = alloy_primitives::Bytes::from(bytes);

        let provider = Arc::new(TestProvider::default());
        let (facilitator, _) = make_facilitator(provider);
        assert!(
            verify_outcome(&facilitator, &request(high_s_payload), NOW).is_ok(),
            "canonical Permit2 ecrecover accepts the high-s counterpart; upto does not impose exact-EIP-3009 canonicalization"
        );
    }

    /// req: SCHEME-UPTO-EVM-074
    #[test]
    fn malformed_and_wrong_signatures_are_rejected() {
        let mut malformed = valid_authorization_payload();
        malformed.signature = alloy_primitives::Bytes::from_static(&[1, 2, 3]);
        let rejection = rejection_for(&request(malformed));
        assert_eq!(
            rejection.code(),
            ExactEvmError::InvalidPermit2Signature.as_str()
        );

        let mut wrong = valid_authorization_payload();
        let mut bytes = wrong.signature.to_vec();
        bytes[10] ^= 1;
        wrong.signature = alloy_primitives::Bytes::from(bytes);
        let rejection = rejection_for(&request(wrong));
        assert_eq!(
            rejection.code(),
            ExactEvmError::InvalidPermit2Signature.as_str()
        );
    }
    fn rejection_with_provider(provider: Arc<TestProvider>, request: &PaymentRequest) -> Rejection {
        let (facilitator, _) = make_facilitator(provider);
        verify_outcome(&facilitator, request, NOW).unwrap_err()
    }

    /// req: SCHEME-UPTO-EVM-076, SCHEME-UPTO-EVM-079, SCHEME-UPTO-EVM-080, SCHEME-UPTO-EVM-081, SCHEME-UPTO-EVM-086
    #[test]
    fn chain_state_failures_have_their_fixed_error_codes() {
        let valid = request(valid_authorization_payload());

        let provider = Arc::new(TestProvider::default());
        provider.set_code(ASSET, alloy_primitives::Bytes::new());
        assert_eq!(
            rejection_with_provider(provider, &valid).code(),
            ExactEvmError::AssetNotDeployedContract.as_str()
        );

        let provider = Arc::new(TestProvider::default());
        provider.set_code(UPTO_PERMIT2_PROXY, alloy_primitives::Bytes::new());
        assert_eq!(
            rejection_with_provider(provider, &valid).code(),
            ExactEvmError::Permit2ProxyNotDeployed.as_str()
        );

        let provider = Arc::new(TestProvider::default());
        provider.set_word("allowance(address,address)", U256::from(9_999_u64));
        assert_eq!(
            rejection_with_provider(provider, &valid).code(),
            ErrorCode::Permit2AllowanceRequired.as_str()
        );

        let provider = Arc::new(TestProvider::default());
        provider.set_word("balanceOf(address)", U256::from(9_999_u64));
        assert_eq!(
            rejection_with_provider(provider, &valid).code(),
            ErrorCode::InsufficientFunds.as_str()
        );

        let provider = Arc::new(TestProvider::default());
        provider.set_word("nonceBitmap(address,uint256)", U256::from(1_u64 << 7));
        assert_eq!(
            rejection_with_provider(provider, &valid).code(),
            ExactEvmError::Permit2InvalidNonce.as_str()
        );

        let provider = Arc::new(TestProvider::default());
        provider.revert_selector(UPTO_SETTLE_SIGNATURE);
        assert_eq!(
            rejection_with_provider(provider, &valid).code(),
            ExactEvmError::Permit2SimulationFailed.as_str()
        );
    }

    fn settle_outcome(
        facilitator: &UptoEvmFacilitator,
        request: &PaymentRequest,
        now: u64,
    ) -> Result<UptoVerification, Rejection> {
        block_on(facilitator.verify_payment(request, &verify_ctx(now), UptoVerifyPhase::Settle))
            .unwrap()
    }

    /// req: SCHEME-UPTO-021, SCHEME-UPTO-EVM-092, SCHEME-UPTO-EVM-093, SCHEME-UPTO-EVM-094, SCHEME-UPTO-EVM-095, SCHEME-UPTO-EVM-096, SCHEME-UPTO-EVM-097
    #[test]
    fn settle_time_reverifies_the_signed_maximum_and_builds_the_actual_amount() {
        let provider = Arc::new(TestProvider::default());
        let (facilitator, _) = make_facilitator(provider);
        let verification = settle_outcome(
            &facilitator,
            &settle_request(valid_authorization_payload(), "7000"),
            NOW,
        )
        .unwrap_or_else(|e| panic!("partial settlement rejected: {e:?}"));
        let expectation = crate::upto::settle::decode_upto_transfer_expectation(
            verification.settlement.to,
            &verification.settlement.data,
        )
        .expect("settlement calldata must decode");
        assert_eq!(expectation.amount, U256::from(7_000_u64));
        assert_eq!(
            verification.decoded.maximum(),
            U256::from(10_000_u64),
            "the signed ceiling remains in the payload"
        );
    }

    /// req: SCHEME-UPTO-012, SCHEME-UPTO-013, SCHEME-UPTO-016, SCHEME-UPTO-020, SCHEME-UPTO-EVM-089, SCHEME-UPTO-EVM-096, SCHEME-UPTO-EVM-122
    #[test]
    fn settle_amount_above_the_signed_maximum_is_rejected_before_preparation() {
        let rejection =
            settle_rejection_for(&settle_request(valid_authorization_payload(), "10001"), NOW);
        assert_eq!(
            rejection.code(),
            UptoEvmError::SettlementExceedsAmount.as_str()
        );
    }

    #[test]
    fn settle_time_accepted_amount_must_equal_the_signed_maximum() {
        let mut request = settle_request(valid_authorization_payload(), "7000");
        request.payment_payload.accepted.amount = "9000".parse().unwrap();
        let rejection = settle_rejection_for(&request, NOW);
        assert_eq!(
            rejection.code(),
            ErrorCode::InvalidPaymentRequirements.as_str()
        );
    }

    /// req: SCHEME-UPTO-EVM-090, SCHEME-UPTO-EVM-101, SCHEME-UPTO-EVM-102
    #[test]
    fn zero_charge_validates_signature_but_skips_time_and_chain_state() {
        let provider = Arc::new(TestProvider::default());
        provider.set_code(ASSET, alloy_primitives::Bytes::new());
        provider.set_code(UPTO_PERMIT2_PROXY, alloy_primitives::Bytes::new());
        provider.set_word("allowance(address,address)", U256::ZERO);
        provider.set_word("balanceOf(address)", U256::ZERO);
        let (facilitator, _) = make_facilitator(provider.clone());
        assert!(
            settle_outcome(
                &facilitator,
                &settle_request(valid_authorization_payload(), "0"),
                1_000,
            )
            .is_ok(),
            "zero charge must not be rejected for expiry, missing contracts or missing funds"
        );
        assert!(
            provider.state().calls.is_empty(),
            "zero-charge verification must not perform allowance, balance, nonce or simulation calls"
        );
    }

    /// req: SCHEME-UPTO-EVM-092
    #[test]
    fn zero_charge_with_an_invalid_signature_is_still_rejected() {
        let mut invalid = valid_authorization_payload();
        invalid.signature = alloy_primitives::Bytes::from_static(&[1, 2, 3]);
        let rejection = settle_rejection_for(&settle_request(invalid, "0"), 1_000);
        assert_eq!(
            rejection.code(),
            ExactEvmError::InvalidPermit2Signature.as_str()
        );
    }

    /// req: SCHEME-UPTO-016, SCHEME-UPTO-EVM-081, SCHEME-UPTO-EVM-096, SCHEME-UPTO-EVM-097
    #[test]
    fn settle_time_funds_checks_are_for_the_actual_partial_amount() {
        let provider = Arc::new(TestProvider::default());
        provider.set_word("allowance(address,address)", U256::from(7_000_u64));
        provider.set_word("balanceOf(address)", U256::from(7_000_u64));
        let (facilitator, _) = make_facilitator(provider.clone());
        assert!(
            settle_outcome(
                &facilitator,
                &settle_request(valid_authorization_payload(), "7000"),
                NOW,
            )
            .is_ok(),
            "a partial charge needs only the phase-dependent actual amount"
        );
    }
    use crate::upto::testutil::{
        OTHER_ACCOUNT, PAY_TO, PAYER, eip3009_authorization, eip3009_payload, eip3009_request,
        eip3009_request_with_amounts, eip3009_settle_request, signed_eip3009_payload,
    };
    use crate::wire::UptoEip3009Payload;

    fn valid_eip3009_payload() -> UptoEip3009Payload {
        eip3009_payload()
    }

    /// req: SCHEME-UPTO-EVM-018, SCHEME-UPTO-EVM-019, SCHEME-UPTO-EVM-026, SCHEME-UPTO-EVM-029
    #[test]
    fn valid_eip3009_payment_verifies() {
        let provider = Arc::new(TestProvider::default());
        let (facilitator, _) = make_facilitator(provider);
        let verified = verify_outcome(&facilitator, &eip3009_request(valid_eip3009_payload()), NOW)
            .unwrap_or_else(|e| panic!("valid eip3009 payment rejected: {e:?}"));
        assert_eq!(verified.payer, Some(PAYER.to_string()));
    }

    /// req: SCHEME-UPTO-EVM-032, SCHEME-UPTO-EVM-033, SCHEME-UPTO-EVM-030
    #[test]
    fn eip3009_verification_reads_follow_the_specified_order_and_amount() {
        let provider = Arc::new(TestProvider::default());
        let (facilitator, _) = make_facilitator(provider.clone());
        verify_outcome(&facilitator, &eip3009_request(valid_eip3009_payload()), NOW)
            .unwrap_or_else(|e| panic!("valid payment rejected: {e:?}"));
        let calls = provider.state().calls;
        let position = |signature: &str| {
            let selector = crate::settle::selector(signature);
            calls
                .iter()
                .position(|(_, _, found, _)| *found == selector)
                .unwrap_or_else(|| panic!("missing {signature} call"))
        };
        let used = position("authorizationState(address,bytes32)");
        let balance = position("balanceOf(address)");
        let simulation = position(crate::upto::settle::UPTO_EIP3009_SETTLE_SIGNATURE);
        assert!(
            used < balance,
            "the unused-authorization read precedes balance"
        );
        assert!(
            balance < simulation,
            "the simulation is the last chain read"
        );
        let (to, from, _, data) = &calls[simulation];
        assert_eq!(
            *from,
            Some(FACILITATOR),
            "simulated from the bound facilitator"
        );
        assert_eq!(*to, UPTO_ERC3009_PROXY);
        let expectation = crate::upto::settle::decode_upto_eip3009_expectation(*to, data)
            .expect("simulation calldata must decode");
        assert_eq!(
            expectation.amount,
            U256::from(10_000_u64),
            "verify simulates the full signed maximum"
        );
        assert_eq!(expectation.value, U256::from(10_000_u64));
        assert_eq!(expectation.facilitator, FACILITATOR);
        assert_eq!(expectation.pay_to, PAY_TO);
    }

    /// req: SCHEME-UPTO-EVM-035, SCHEME-UPTO-EVM-043, SCHEME-UPTO-EVM-044, SCHEME-UPTO-EVM-045, SCHEME-UPTO-EVM-046
    #[test]
    fn eip3009_settle_simulates_the_actual_charge_not_the_maximum() {
        let provider = Arc::new(TestProvider::default());
        let (facilitator, _) = make_facilitator(provider.clone());
        let verification = block_on(facilitator.verify_payment(
            &eip3009_settle_request(valid_eip3009_payload(), "7000"),
            &verify_ctx(NOW),
            UptoVerifyPhase::Settle,
        ))
        .unwrap()
        .unwrap_or_else(|e| panic!("partial settlement rejected: {e:?}"));
        let expectation = crate::upto::settle::decode_upto_eip3009_expectation(
            verification.settlement.to,
            &verification.settlement.data,
        )
        .expect("settlement calldata must decode");
        assert_eq!(expectation.amount, U256::from(7_000_u64));
        assert_eq!(
            verification.decoded.maximum(),
            U256::from(10_000_u64),
            "the signed ceiling remains in the payload"
        );
    }

    /// req: SCHEME-UPTO-EVM-010, SCHEME-UPTO-EVM-020, SCHEME-UPTO-EVM-051, SCHEME-UPTO-EVM-052, SCHEME-UPTO-EVM-126
    #[test]
    fn eip3009_erc6492_envelopes_are_rejected_with_the_distinct_code() {
        let mut envelope = valid_eip3009_payload();
        let mut bytes = envelope.signature.to_vec();
        bytes.extend_from_slice(crate::networks::ERC6492_MAGIC.as_slice());
        envelope.signature = alloy_primitives::Bytes::from(bytes);
        let rejection = rejection_for(&eip3009_request(envelope));
        assert_eq!(
            rejection.code(),
            UptoEvmError::Eip3009Erc6492Unsupported.as_str()
        );
    }

    /// req: SCHEME-UPTO-EVM-010, SCHEME-UPTO-EVM-021, SCHEME-UPTO-EVM-127
    #[test]
    fn eip3009_compact_eip2098_signatures_are_rejected_with_the_distinct_code() {
        let mut compact = valid_eip3009_payload();
        compact.signature = alloy_primitives::Bytes::from(vec![7; 64]);
        let rejection = rejection_for(&eip3009_request(compact));
        assert_eq!(
            rejection.code(),
            UptoEvmError::Eip3009CompactSignatureUnsupported.as_str()
        );
    }

    /// req: SCHEME-UPTO-EVM-010, SCHEME-UPTO-EVM-021
    #[test]
    fn eip3009_undeployed_payer_with_nonstandard_signature_bytes_is_rejected() {
        for length in [2, 100] {
            let mut malformed = valid_eip3009_payload();
            malformed.signature = alloy_primitives::Bytes::from(vec![7; length]);
            let rejection = rejection_for(&eip3009_request(malformed));
            assert_eq!(
                rejection.code(),
                ExactEvmError::PayloadSignature.as_str(),
                "length {length}"
            );
        }
    }

    /// req: SCHEME-UPTO-EVM-009, SCHEME-UPTO-EVM-022
    #[test]
    fn eip3009_deployed_contract_wallets_use_arbitrary_erc1271_signature_bytes() {
        let provider = Arc::new(TestProvider::default());
        provider.set_code(PAYER, alloy_primitives::Bytes::from_static(&[1]));
        let erc1271 = crate::settle::selector("isValidSignature(bytes32,bytes)");
        provider.state.lock().unwrap().responses.insert(
            erc1271,
            alloy_primitives::Bytes::from(crate::networks::ERC1271_MAGIC.as_slice().to_vec()),
        );
        let (facilitator, _) = make_facilitator(provider);
        let mut contract_signed = valid_eip3009_payload();
        contract_signed.signature = alloy_primitives::Bytes::from(vec![9; 100]);
        let verified = verify_outcome(&facilitator, &eip3009_request(contract_signed), NOW);
        assert!(
            verified.is_ok(),
            "deployed contract wallet bytes rejected: {verified:?}"
        );
    }

    /// req: SCHEME-UPTO-EVM-023, SCHEME-UPTO-EVM-025, SCHEME-UPTO-EVM-125
    #[test]
    fn eip3009_facilitator_outside_the_pool_is_rejected() {
        let mut request = eip3009_request(valid_eip3009_payload());
        for requirements in [
            &mut request.payment_payload.accepted,
            &mut request.payment_requirements,
        ] {
            requirements.extra.as_mut().unwrap().insert(
                "facilitatorAddress".to_owned(),
                serde_json::Value::String(PAYER.to_string()),
            );
        }
        let rejection = rejection_for(&request);
        assert_eq!(
            rejection.code(),
            UptoEvmError::Eip3009FacilitatorMismatch.as_str()
        );
    }

    /// req: SCHEME-UPTO-EVM-013, SCHEME-UPTO-EVM-026
    #[test]
    fn eip3009_authorization_to_must_be_the_canonical_proxy() {
        let mut authorization = eip3009_authorization();
        authorization.to = PAY_TO;
        let rejection = rejection_for(&eip3009_request(signed_eip3009_payload(authorization)));
        assert_eq!(
            rejection.code(),
            ExactEvmError::PayloadRecipientMismatch.as_str()
        );
    }

    /// req: SCHEME-UPTO-EVM-014, SCHEME-UPTO-EVM-026
    #[test]
    fn eip3009_verify_requires_value_equal_to_the_requirements_amount() {
        let rejection = rejection_for(&eip3009_request_with_amounts(
            valid_eip3009_payload(),
            "9999",
            "9999",
        ));
        assert_eq!(
            rejection.code(),
            ExactEvmError::AuthorizationValueMismatch.as_str()
        );
    }

    /// req: SCHEME-UPTO-EVM-017, SCHEME-UPTO-EVM-027, SCHEME-UPTO-EVM-028, SCHEME-UPTO-EVM-124
    #[test]
    fn eip3009_nonce_mismatch_is_rejected_for_every_commitment_input() {
        let mut authorization = eip3009_authorization();
        authorization.nonce = alloy_primitives::B256::ZERO;
        let rejection = rejection_for(&eip3009_request(signed_eip3009_payload(authorization)));
        assert_eq!(
            rejection.code(),
            UptoEvmError::Eip3009NonceMismatch.as_str()
        );

        let mut foreign_salt = valid_eip3009_payload();
        foreign_salt.salt = alloy_primitives::B256::ZERO;
        let rejection = rejection_for(&eip3009_request(foreign_salt));
        assert_eq!(
            rejection.code(),
            UptoEvmError::Eip3009NonceMismatch.as_str(),
            "a salt other than the committed one must mismatch"
        );

        let mut request = eip3009_request(valid_eip3009_payload());
        for requirements in [
            &mut request.payment_payload.accepted,
            &mut request.payment_requirements,
        ] {
            requirements.pay_to = OTHER_ACCOUNT.to_string();
        }
        let rejection = rejection_for(&request);
        assert_eq!(
            rejection.code(),
            UptoEvmError::Eip3009NonceMismatch.as_str(),
            "a recipient other than the committed one must mismatch"
        );
    }

    /// req: SCHEME-UPTO-EVM-029
    #[test]
    fn eip3009_invalid_signature_is_rejected() {
        let mut invalid = valid_eip3009_payload();
        let mut bytes = invalid.signature.to_vec();
        bytes[0] ^= 0xff;
        invalid.signature = alloy_primitives::Bytes::from(bytes);
        let rejection = rejection_for(&eip3009_request(invalid));
        assert_eq!(rejection.code(), ExactEvmError::PayloadSignature.as_str());
    }

    /// req: SCHEME-UPTO-EVM-030, SCHEME-UPTO-EVM-031
    #[test]
    fn eip3009_bounds_are_exclusive() {
        let provider = Arc::new(TestProvider::default());
        let (facilitator, _) = make_facilitator(provider);
        for (now, expected) in [
            (90, Some(ExactEvmError::AuthorizationValidAfter.as_str())),
            (200, Some(ExactEvmError::AuthorizationValidBefore.as_str())),
            (91, None),
            (199, None),
        ] {
            let outcome =
                verify_outcome(&facilitator, &eip3009_request(valid_eip3009_payload()), now);
            match expected {
                Some(code) => assert_eq!(
                    outcome.unwrap_err().code(),
                    code,
                    "instant {now} must reject"
                ),
                None => assert!(outcome.is_ok(), "instant {now} must verify: {outcome:?}"),
            }
        }
    }

    /// req: SCHEME-UPTO-EVM-030
    #[test]
    fn eip3009_used_authorization_is_rejected() {
        let provider = Arc::new(TestProvider::default());
        provider.set_word("authorizationState(address,bytes32)", U256::from(1));
        let (facilitator, _) = make_facilitator(provider);
        let outcome = verify_outcome(&facilitator, &eip3009_request(valid_eip3009_payload()), NOW);
        assert_eq!(
            outcome.unwrap_err().code(),
            ExactEvmError::NonceAlreadyUsed.as_str()
        );
    }

    /// req: SCHEME-UPTO-EVM-032, SCHEME-UPTO-EVM-034, SCHEME-UPTO-EVM-137, SCHEME-UPTO-EVM-139
    #[test]
    fn eip3009_balance_must_cover_the_full_signed_maximum() {
        let provider = Arc::new(TestProvider::default());
        provider.set_word("balanceOf(address)", U256::from(9_999_u64));
        let (facilitator, _) = make_facilitator(provider);
        let outcome = verify_outcome(&facilitator, &eip3009_request(valid_eip3009_payload()), NOW);
        assert_eq!(
            outcome.unwrap_err().code(),
            ErrorCode::InsufficientFunds.as_str()
        );

        let outcome = block_on(facilitator.verify_payment(
            &eip3009_settle_request(valid_eip3009_payload(), "1"),
            &verify_ctx(NOW),
            UptoVerifyPhase::Settle,
        ))
        .unwrap()
        .map(|_| ());
        assert_eq!(
            outcome.unwrap_err().code(),
            ErrorCode::InsufficientFunds.as_str(),
            "a charge of 1 still requires the full 10000 maximum as balance"
        );
    }

    /// req: SCHEME-UPTO-EVM-033
    #[test]
    fn eip3009_simulation_revert_is_rejected() {
        let provider = Arc::new(TestProvider::default());
        provider.revert_selector(crate::upto::settle::UPTO_EIP3009_SETTLE_SIGNATURE);
        let (facilitator, _) = make_facilitator(provider);
        let outcome = verify_outcome(&facilitator, &eip3009_request(valid_eip3009_payload()), NOW);
        assert_eq!(
            outcome.unwrap_err().code(),
            ExactEvmError::TransactionSimulationFailed.as_str()
        );
    }

    /// req: SCHEME-UPTO-EVM-039, SCHEME-UPTO-EVM-040
    #[test]
    fn eip3009_settle_amount_above_the_signed_maximum_is_rejected() {
        let rejection = settle_rejection_for(
            &eip3009_settle_request(valid_eip3009_payload(), "10001"),
            NOW,
        );
        assert_eq!(
            rejection.code(),
            UptoEvmError::SettlementExceedsAmount.as_str()
        );
    }

    /// req: SCHEME-UPTO-EVM-041, SCHEME-UPTO-EVM-135
    #[test]
    fn eip3009_zero_charge_validates_but_skips_chain_state_checks() {
        let provider = Arc::new(TestProvider::default());
        provider.set_word("authorizationState(address,bytes32)", U256::from(1));
        provider.set_word("balanceOf(address)", U256::ZERO);
        provider.revert_selector(crate::upto::settle::UPTO_EIP3009_SETTLE_SIGNATURE);
        let (facilitator, _) = make_facilitator(provider.clone());
        let outcome = block_on(facilitator.verify_payment(
            &eip3009_settle_request(valid_eip3009_payload(), "0"),
            &verify_ctx(201),
            UptoVerifyPhase::Settle,
        ))
        .unwrap();
        assert!(
            outcome.is_ok(),
            "zero charge must skip window, unused, balance and simulation checks"
        );
        let calls = provider.state().calls;
        assert!(
            !calls.iter().any(|(_, _, selector, _)| *selector
                == crate::settle::selector(crate::upto::settle::UPTO_EIP3009_SETTLE_SIGNATURE)),
            "no settlement simulation runs for a zero charge"
        );

        let mut invalid = valid_eip3009_payload();
        let mut bytes = invalid.signature.to_vec();
        bytes[0] ^= 0xff;
        invalid.signature = alloy_primitives::Bytes::from(bytes);
        let outcome = block_on(facilitator.verify_payment(
            &eip3009_settle_request(invalid, "0"),
            &verify_ctx(NOW),
            UptoVerifyPhase::Settle,
        ))
        .unwrap()
        .map(|_| ());
        assert_eq!(
            outcome.unwrap_err().code(),
            ExactEvmError::PayloadSignature.as_str(),
            "zero charge still validates the signature"
        );
    }
    // -- eip2612GasSponsoring extension verification --

    use alloy_signer::SignerSync as _;
    use alloy_signer_local::PrivateKeySigner;

    const EXT_WRONG_KEY: &str = "5de4111afa1a4b94908f83103eb1f1706367c2e68ca870fc3fb9a804cdab365a";

    fn permit_domain_separator() -> alloy_primitives::B256 {
        alloy_primitives::B256::from([17_u8; 32])
    }

    fn sign_permit(key: &str, value: U256, nonce: U256, deadline: U256) -> [u8; 65] {
        let digest = crate::gas_sponsoring::permit_digest(
            &permit_domain_separator(),
            PAYER,
            value,
            nonce,
            deadline,
        );
        let key_bytes = alloy_primitives::hex::decode_to_array::<_, 32>(key).unwrap();
        let signer = PrivateKeySigner::from_slice(&key_bytes).unwrap();
        signer.sign_hash_sync(&digest).unwrap().as_bytes()
    }

    fn extension_info(signature: [u8; 65], deadline: u64) -> serde_json::Value {
        serde_json::json!({
            "from": PAYER.to_string(),
            "asset": ASSET.to_string(),
            "spender": PERMIT2.to_string(),
            "amount": crate::upto::testutil::MAX_AMOUNT.to_string(),
            "nonce": "0",
            "deadline": deadline.to_string(),
            "signature": format!("0x{}", alloy_primitives::hex::encode(signature)),
            "version": "1"
        })
    }

    fn extensions_value(info: serde_json::Value) -> r402_core::wire::Extensions {
        let mut entry = serde_json::Map::new();
        entry.insert("info".to_owned(), info);
        let mut outer = serde_json::Map::new();
        outer.insert(
            "eip2612GasSponsoring".to_owned(),
            serde_json::Value::Object(entry),
        );
        r402_core::wire::Extensions(outer)
    }

    fn extension_request(info: serde_json::Value) -> PaymentRequest {
        let mut request = request(valid_authorization_payload());
        request.payment_payload.extensions = Some(extensions_value(info));
        request
    }

    fn valid_extension_request() -> PaymentRequest {
        let signature = sign_permit(
            crate::upto::testutil::PAYER_KEY,
            U256::from(crate::upto::testutil::MAX_AMOUNT),
            U256::ZERO,
            U256::from(200_u64),
        );
        extension_request(extension_info(signature, 200))
    }

    fn multicall_response(
        domain_separator: alloy_primitives::B256,
        nonce: U256,
    ) -> alloy_primitives::Bytes {
        let results = vec![
            (
                true,
                alloy_primitives::Bytes::from(domain_separator.to_vec()),
            ),
            (
                true,
                alloy_primitives::Bytes::from(nonce.to_be_bytes::<32>().to_vec()),
            ),
        ];
        alloy_primitives::Bytes::from((results,).abi_encode_params())
    }

    fn extension_provider() -> Arc<TestProvider> {
        let provider = Arc::new(TestProvider::default());
        provider.set_bytes(
            "aggregate3((address,bool,bytes)[])",
            multicall_response(permit_domain_separator(), U256::ZERO),
        );
        provider
    }

    /// req: SCHEME-UPTO-EVM-078, SCHEME-UPTO-EVM-088, EXT-EIP2612GAS-006
    #[test]
    fn upto_extension_data_simulates_settle_with_permit_and_skips_allowance() {
        let provider = extension_provider();
        let (facilitator, _) = make_facilitator(provider.clone());
        let verified = verify_outcome(&facilitator, &valid_extension_request(), NOW).unwrap();
        assert_eq!(verified.payer.as_deref(), Some(PAYER.to_string().as_str()));
        let with_permit =
            crate::settle::selector(crate::upto::settle::UPTO_PERMIT2_SETTLE_WITH_PERMIT_SIGNATURE);
        let plain = crate::settle::selector(
            "settle(((address,uint256),uint256,uint256),uint256,address,(address,address,uint256),bytes)",
        );
        let allowance = crate::settle::selector("allowance(address,address)");
        let balance = crate::settle::selector("balanceOf(address)");
        let bitmap = crate::settle::selector("nonceBitmap(address,uint256)");
        let state = provider.state();
        let mut saw_with_permit = false;
        let mut saw_balance = false;
        let mut saw_bitmap = false;
        for (_, _, selector, _) in &state.calls {
            assert_ne!(*selector, plain, "plain settle never simulated");
            assert_ne!(*selector, allowance, "allowance never read");
            if *selector == with_permit {
                saw_with_permit = true;
            }
            if *selector == balance {
                saw_balance = true;
            }
            if *selector == bitmap {
                saw_bitmap = true;
            }
        }
        assert!(saw_with_permit, "settleWithPermit simulated");
        assert!(
            saw_balance,
            "the balance read still happens: the permit replaces the allowance step only"
        );
        assert!(saw_bitmap, "the nonce-bitmap read still happens");
    }

    /// req: SCHEME-UPTO-EVM-081
    #[test]
    fn upto_extension_data_with_insufficient_balance_rejects_before_simulation() {
        let provider = extension_provider();
        provider.set_word(
            "balanceOf(address)",
            U256::from(crate::upto::testutil::MAX_AMOUNT - 1),
        );
        let (facilitator, _) = make_facilitator(provider.clone());
        let err = verify_outcome(&facilitator, &valid_extension_request(), NOW).unwrap_err();
        assert_eq!(err.code(), ErrorCode::InsufficientFunds.as_str());
        let with_permit =
            crate::settle::selector(crate::upto::settle::UPTO_PERMIT2_SETTLE_WITH_PERMIT_SIGNATURE);
        for (_, _, selector, _) in &provider.state().calls {
            assert_ne!(
                *selector, with_permit,
                "no simulation call once the balance check fails"
            );
        }
    }

    /// The permit replaces the allowance step only: a used Permit2 nonce bit
    /// rejects exactly as on the plain path.
    #[test]
    fn upto_extension_data_with_used_nonce_bit_rejects_before_simulation() {
        let provider = extension_provider();
        // The authorization nonce is 7: word 0, bit 7.
        provider.set_word("nonceBitmap(address,uint256)", U256::from(1 << 7));
        let (facilitator, _) = make_facilitator(provider.clone());
        let err = verify_outcome(&facilitator, &valid_extension_request(), NOW).unwrap_err();
        assert_eq!(err.code(), ExactEvmError::Permit2InvalidNonce.as_str());
        let with_permit =
            crate::settle::selector(crate::upto::settle::UPTO_PERMIT2_SETTLE_WITH_PERMIT_SIGNATURE);
        for (_, _, selector, _) in &provider.state().calls {
            assert_ne!(
                *selector, with_permit,
                "no simulation call once the nonce-bitmap check fails"
            );
        }
    }

    /// req: SCHEME-UPTO-EVM-078
    #[test]
    fn upto_bare_echo_falls_through_to_plain_path() {
        let info = serde_json::json!({"description": "echo", "version": "1"});
        let request = extension_request(info);
        let provider = extension_provider();
        let (facilitator, _) = make_facilitator(provider);
        assert!(verify_outcome(&facilitator, &request, NOW).is_ok());

        let provider = extension_provider();
        provider.set_word("allowance(address,address)", U256::ZERO);
        let (facilitator, _) = make_facilitator(provider);
        let err = verify_outcome(&facilitator, &request, NOW).unwrap_err();
        assert_eq!(err.code(), ErrorCode::Permit2AllowanceRequired.as_str());
    }

    /// req: EXT-EIP2612GAS-003
    #[test]
    fn upto_asset_without_permit_surface_is_rejected() {
        let provider = extension_provider();
        provider.revert_selector("aggregate3((address,bool,bytes)[])");
        let (facilitator, _) = make_facilitator(provider);
        let err = verify_outcome(&facilitator, &valid_extension_request(), NOW).unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidPayload.as_str());
        assert_eq!(err.message(), Some("asset does not implement IERC20Permit"));
    }

    /// req: EXT-EIP2612GAS-004
    #[test]
    fn upto_wrong_signer_permit_is_rejected_piecewise() {
        let signature = sign_permit(
            EXT_WRONG_KEY,
            U256::from(crate::upto::testutil::MAX_AMOUNT),
            U256::ZERO,
            U256::from(200_u64),
        );
        let request = extension_request(extension_info(signature, 200));
        let provider = extension_provider();
        let (facilitator, _) = make_facilitator(provider);
        let err = verify_outcome(&facilitator, &request, NOW).unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidPayload.as_str());
        assert_eq!(
            err.message(),
            Some("eip2612 permit signature does not recover to from")
        );
    }

    /// req: EXT-EIP2612GAS-006
    #[test]
    fn upto_settle_with_permit_simulation_revert_is_simulation_failed() {
        let provider = extension_provider();
        provider.revert_selector(crate::upto::settle::UPTO_PERMIT2_SETTLE_WITH_PERMIT_SIGNATURE);
        let (facilitator, _) = make_facilitator(provider);
        let err = verify_outcome(&facilitator, &valid_extension_request(), NOW).unwrap_err();
        assert_eq!(err.code(), ExactEvmError::Permit2SimulationFailed.as_str());
    }
}

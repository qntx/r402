//! Read-only exact-EVM verification.
//!
//! Verification performs every pure check before the first network call and
//! then checks signatures, contract deployment, allowances, balances, nonce
//! reuse and exact settlement simulation in a fixed order. It never signs,
//! broadcasts or writes state. RPC failures are infrastructure [`Fault`]s,
//! never business rejections carrying node text.

use std::collections::BTreeSet;
use std::sync::Arc;

use alloy_primitives::{Address, Bytes, U256};
use r402_core::BoxFuture;
use r402_core::error::{ErrorCode, Fault, Rejection};
use r402_core::flow::check_accepted;
use r402_core::mechanism::{Verified, VerifyContext};
use r402_core::network::Network;
use r402_core::wire::PaymentRequest;

use crate::eip712::TypedData;
use crate::error::ExactEvmError;
use crate::networks::{ERC1271_MAGIC, EXACT_PERMIT2_PROXY, MULTICALL3, PERMIT2};
use crate::provider::{CallOutcome, CallRequest, Provider};
use crate::signature::{ClassifiedSignature, SignatureShapeError, classify};
use crate::wire::{
    AssetTransferMethod, ExactEvmExtra, ExactEvmPayload, missing_domain, requirements_address,
    requirements_uint256,
};

/// Seconds before an authorization's expiry inside which settlement refuses
/// to prepare a new transaction: a transaction submitted this close to expiry
/// can land after it and revert, costing the settling facilitator gas for
/// nothing — the propagation margin the reference SDKs apply
/// (`typescript/packages/mechanisms/evm/src/exact/facilitator/permit2.ts:141`
/// and `upto/facilitator/permit2.ts:167` at pin `b2028c6a`, Go
/// `Permit2DeadlineBuffer`). Verification policy, not the chain's expiry rule.
pub(crate) const PROPAGATION_MARGIN_SECS: u64 = 6;

/// One configured EVM chain.
pub struct ChainConfig {
    /// Chain access.
    pub provider: Arc<dyn Provider>,
    /// Confirmations required by settlement observation.
    pub confirmations: u64,
    /// Whether the chain uses legacy gas pricing.
    pub legacy: bool,
    /// Maximum total fee the facilitator may sign, in wei per gas.
    pub max_fee_per_gas: u128,
    /// Maximum priority fee the facilitator may sign, in wei per gas.
    pub max_priority_fee_per_gas: u128,
    /// Maximum gas limit the facilitator may sign for one settlement.
    pub gas_cap: u64,
}

impl std::fmt::Debug for ChainConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChainConfig")
            .field("confirmations", &self.confirmations)
            .field("legacy", &self.legacy)
            .field("max_fee_per_gas", &self.max_fee_per_gas)
            .field("max_priority_fee_per_gas", &self.max_priority_fee_per_gas)
            .field("gas_cap", &self.gas_cap)
            .finish_non_exhaustive()
    }
}

/// Why facilitator chain configuration is invalid.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum InvalidChainConfig {
    /// The configured network is not canonical `eip155:<decimal>`.
    #[error("configured network {0} is not a canonical eip155 chain")]
    InvalidNetwork(Network),
    /// The submitter signs for another chain id.
    #[error("submitter chain id {submitter_chain_id} does not match network chain id {chain_id}")]
    SubmitterChainMismatch {
        /// Chain id derived from the configured network.
        chain_id: u64,
        /// Chain id used by the submitter.
        submitter_chain_id: u64,
    },
}

/// Exact-EVM facilitator state for one network.
///
/// Later settlement wraps this same verification logic with a `Submitter`.
/// `submitter_accounts` is already part of verification because the exact
/// settlement simulation is performed from the first facilitator account.
pub struct ExactEvmFacilitator {
    pub(crate) network: Network,
    pub(crate) chain: ChainConfig,
    pub(crate) submitter: Arc<dyn crate::submitter::Submitter>,
    pub(crate) scheme: r402_core::scheme::Scheme,
    pub(crate) family: r402_core::network::NetworkPattern,
    eip6492_allowed_factories: BTreeSet<Address>,
}

impl std::fmt::Debug for ExactEvmFacilitator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExactEvmFacilitator")
            .field("network", &self.network)
            .field("chain", &self.chain)
            .field("signers", &self.signers())
            .field("eip6492_allowed_factories", &self.eip6492_allowed_factories)
            .finish_non_exhaustive()
    }
}

impl ExactEvmFacilitator {
    /// Creates a facilitator for exactly one network.
    ///
    /// One instance serves one network because settlement observation receives
    /// only a transaction hash and could not choose among several configured
    /// chains. Engines register one instance per network.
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
        let scheme = "exact"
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
            eip6492_allowed_factories: BTreeSet::new(),
        })
    }

    /// Adds one ERC-6492 factory to the allowlist. The default list is empty,
    /// so counterfactual wallets are denied unless explicitly enabled.
    #[must_use]
    pub fn with_eip6492_factory(mut self, factory: Address) -> Self {
        self.eip6492_allowed_factories.insert(factory);
        self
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
    ) -> BoxFuture<'a, Result<Result<Verification, Rejection>, Fault>> {
        Box::pin(async move {
            if request.payment_requirements.scheme.as_str() != "exact" {
                return Ok(Err(Rejection::new(&ErrorCode::UnsupportedScheme)));
            }
            let network = &request.payment_requirements.network;
            if network != &self.network {
                return Ok(Err(Rejection::new(&ErrorCode::InvalidNetwork)));
            }
            let chain = &self.chain;
            if let Err(mismatch) = check_accepted(
                &request.payment_payload.accepted,
                &request.payment_requirements,
            ) {
                return Ok(Err(
                    Rejection::new(&mismatch).with_message(mismatch.to_string())
                ));
            }
            let Some(chain_id) = crate::networks::chain_id(network) else {
                return Ok(Err(Rejection::new(&ErrorCode::InvalidNetwork)));
            };
            let decoded = match decode_pure(request, chain_id) {
                Ok(decoded) => decoded,
                Err(rejection) => return Ok(Err(rejection)),
            };
            verify_decoded(
                chain,
                self.submitter.accounts().first().copied(),
                &self.eip6492_allowed_factories,
                decoded,
                ctx,
            )
            .await
        })
    }

    /// Verifies a payment without signing, broadcasting or writing state.
    pub fn verify<'a>(
        &'a self,
        request: &'a PaymentRequest,
        ctx: &'a VerifyContext,
    ) -> BoxFuture<'a, Result<Result<Verified, Rejection>, Fault>> {
        Box::pin(async move {
            self.verify_payment(request, ctx).await.map(|outcome| {
                outcome.map(|verification| Verified {
                    payer: Some(verification.payer.to_string()),
                })
            })
        })
    }
}

pub(crate) struct Verification {
    pub(crate) payer: Address,
    pub(crate) decoded: Decoded,
    pub(crate) settlement: crate::settle::SettlementCall,
}

pub(crate) struct Decoded {
    pub(crate) typed_data: TypedData,
    pub(crate) asset: Address,
    pub(crate) pay_to: Address,
    pub(crate) amount: U256,
    pub(crate) payload: ExactEvmPayload,
    /// Complete `eip2612GasSponsoring` client data, when the payload carries
    /// it. Extraction is shape-level only; validation happens in the permit2
    /// verification branch.
    pub(crate) eip2612: Option<r402_extensions::eip2612_gas::Eip2612GasSponsoringInfo>,
}

pub(crate) fn decode_pure(request: &PaymentRequest, chain_id: u64) -> Result<Decoded, Rejection> {
    let requirements = &request.payment_requirements;
    let extra = ExactEvmExtra::decode(requirements.extra.as_ref())?;
    let method = extra.method();
    if method == AssetTransferMethod::Eip3009 && !extra.has_eip712_domain() {
        return Err(missing_domain());
    }
    let asset = requirements_address(&requirements.asset)?;
    let pay_to = requirements_address(&requirements.pay_to)?;
    let amount = requirements_uint256(requirements.amount.as_str())?;
    let payload = ExactEvmPayload::decode(&request.payment_payload.payload, method)?;
    let typed_data = match &payload {
        ExactEvmPayload::Eip3009(payload) => {
            let (Some(name), Some(version)) = (extra.name.clone(), extra.version) else {
                return Err(missing_domain());
            };
            TypedData::eip3009(name, version, chain_id, asset, &payload.authorization)
        }
        ExactEvmPayload::Permit2(payload) => {
            TypedData::permit2(chain_id, &payload.permit2_authorization)
        }
    };
    let eip2612 = request
        .payment_payload
        .extensions
        .as_ref()
        .and_then(r402_extensions::eip2612_gas::extract);
    Ok(Decoded {
        typed_data,
        asset,
        pay_to,
        amount,
        payload,
        eip2612,
    })
}

pub(crate) fn payer_rejection(
    code: &impl r402_core::error::AsErrorCode,
    payer: Address,
) -> Rejection {
    Rejection::new(code).with_payer(payer.to_string())
}

#[allow(
    clippy::too_many_lines,
    clippy::cognitive_complexity,
    reason = "the mandated verification order is kept linear and auditable in one function"
)]
async fn verify_decoded(
    chain: &ChainConfig,
    simulation_from: Option<Address>,
    factories: &BTreeSet<Address>,
    decoded: Decoded,
    ctx: &VerifyContext,
) -> Result<Result<Verification, Rejection>, Fault> {
    let provider = chain.provider.as_ref();
    let payer = decoded.payload.payer();

    if let Err(rejection) = pure_payload_checks(&decoded) {
        return Ok(Err(rejection.with_payer(payer.to_string())));
    }
    if let Err(rejection) = window_checks(&decoded.payload, ctx.now.as_secs()) {
        return Ok(Err(rejection.with_payer(payer.to_string())));
    }

    let signature = match &decoded.payload {
        ExactEvmPayload::Eip3009(payload) => &payload.signature,
        ExactEvmPayload::Permit2(payload) => &payload.signature,
    };
    let classification = match classify(signature) {
        Ok(classification) => classification,
        Err(
            SignatureShapeError::MalformedErc6492
            | SignatureShapeError::InvalidV
            | SignatureShapeError::InvalidLength,
        ) => {
            let code = match decoded.payload {
                ExactEvmPayload::Eip3009(_) => ExactEvmError::PayloadSignature,
                ExactEvmPayload::Permit2(_) => ExactEvmError::InvalidPermit2Signature,
            };
            return Ok(Err(payer_rejection(&code, payer)));
        }
    };

    let payer_code = provider.code(payer).await?;
    let payer_deployed = !payer_code.is_empty();
    let digest = decoded.typed_data.signing_hash();

    let counterfactual =
        matches!(classification, ClassifiedSignature::Erc6492(_)) && !payer_deployed;
    if counterfactual {
        let ClassifiedSignature::Erc6492(wrapper) = &classification else {
            return Ok(Err(payer_rejection(
                &signature_error(&decoded.payload),
                payer,
            )));
        };
        if !factories.contains(&wrapper.factory) {
            return Ok(Err(payer_rejection(
                &ExactEvmError::Eip6492FactoryNotAllowed,
                payer,
            )));
        }
        if provider.code(MULTICALL3).await?.is_empty() {
            return Ok(Err(payer_rejection(
                &ExactEvmError::PayloadUndeployedSmartWallet,
                payer,
            )));
        }
    } else {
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
            SignatureVerdict::Valid => {}
            SignatureVerdict::Invalid => {
                return Ok(Err(payer_rejection(
                    &signature_error(&decoded.payload),
                    payer,
                )));
            }
            SignatureVerdict::NonCanonical => {
                let code = match decoded.payload {
                    ExactEvmPayload::Eip3009(_) => ExactEvmError::NonCanonicalSignature,
                    ExactEvmPayload::Permit2(_) => ExactEvmError::InvalidPermit2Signature,
                };
                return Ok(Err(payer_rejection(&code, payer)));
            }
        }
    }

    if provider.code(decoded.asset).await?.is_empty() {
        return Ok(Err(payer_rejection(
            &ExactEvmError::AssetNotDeployedContract,
            payer,
        )));
    }

    let mut eip2612_permit: Option<crate::gas_sponsoring::Eip2612Permit> = None;
    match &decoded.payload {
        ExactEvmPayload::Eip3009(payload) => {
            let balance = call_u256(
                provider,
                decoded.asset,
                crate::settle::balance_of(payer),
                simulation_from,
            )
            .await?;
            if balance < payload.authorization.value {
                return Ok(Err(payer_rejection(&ErrorCode::InsufficientFunds, payer)));
            }
            let used = call_u256(
                provider,
                decoded.asset,
                crate::settle::authorization_state(payer, payload.authorization.nonce),
                simulation_from,
            )
            .await?;
            if used != U256::ZERO {
                return Ok(Err(payer_rejection(
                    &ExactEvmError::NonceAlreadyUsed,
                    payer,
                )));
            }
        }
        ExactEvmPayload::Permit2(payload) => {
            if provider.code(EXACT_PERMIT2_PROXY).await?.is_empty() {
                return Ok(Err(payer_rejection(
                    &ExactEvmError::Permit2ProxyNotDeployed,
                    payer,
                )));
            }
            if counterfactual {
                return Ok(Err(payer_rejection(
                    &ErrorCode::Permit2AllowanceRequired,
                    payer,
                )));
            }
            if let Some(info) = decoded.eip2612.as_ref() {
                // The permit replaces the allowance step only: the balance and
                // nonce-bitmap checks below apply to every Permit2 payload.
                let not_before = ctx.now.as_secs() + PROPAGATION_MARGIN_SECS;
                eip2612_permit = match crate::gas_sponsoring::verify_extension(
                    provider,
                    info,
                    payer,
                    decoded.asset,
                    payload.permit2_authorization.permitted.amount,
                    not_before,
                    simulation_from,
                )
                .await?
                {
                    Ok(permit) => Some(permit),
                    Err(rejection) => return Ok(Err(rejection)),
                };
            }
            if eip2612_permit.is_none() {
                let allowance = call_u256(
                    provider,
                    decoded.asset,
                    crate::settle::allowance(payer, PERMIT2),
                    simulation_from,
                )
                .await?;
                if allowance < payload.permit2_authorization.permitted.amount {
                    return Ok(Err(payer_rejection(
                        &ErrorCode::Permit2AllowanceRequired,
                        payer,
                    )));
                }
            }
            let balance = call_u256(
                provider,
                decoded.asset,
                crate::settle::balance_of(payer),
                simulation_from,
            )
            .await?;
            if balance < payload.permit2_authorization.permitted.amount {
                return Ok(Err(payer_rejection(&ErrorCode::InsufficientFunds, payer)));
            }
            let auth = &payload.permit2_authorization;
            let word = auth.nonce >> 8;
            let bitmap = call_u256(
                provider,
                PERMIT2,
                crate::settle::nonce_bitmap(payer, word),
                simulation_from,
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
        }
    }

    let settlement = match (&decoded.payload, eip2612_permit) {
        (ExactEvmPayload::Permit2(payload), Some(permit)) => {
            let settle_signature =
                settlement_signature(&classification, payer_deployed, &payload.signature);
            crate::settle::SettlementCall {
                to: EXACT_PERMIT2_PROXY,
                data: crate::settle::permit2_settle_with_permit(
                    permit,
                    &payload.permit2_authorization,
                    settle_signature,
                ),
            }
        }
        _ => settlement_call(
            decoded.asset,
            &decoded.payload,
            &classification,
            payer_deployed,
        ),
    };
    let outcome = provider
        .call(&CallRequest {
            from: simulation_from,
            to: settlement.to,
            data: settlement.data.clone(),
        })
        .await?;
    if matches!(outcome, CallOutcome::Reverted(_)) {
        let code = match decoded.payload {
            ExactEvmPayload::Eip3009(_) => ExactEvmError::TransactionSimulationFailed,
            ExactEvmPayload::Permit2(_) => ExactEvmError::Permit2SimulationFailed,
        };
        return Ok(Err(payer_rejection(&code, payer)));
    }

    Ok(Ok(Verification {
        payer,
        decoded,
        settlement,
    }))
}

const fn signature_error(payload: &ExactEvmPayload) -> ExactEvmError {
    match payload {
        ExactEvmPayload::Eip3009(_) => ExactEvmError::PayloadSignature,
        ExactEvmPayload::Permit2(_) => ExactEvmError::InvalidPermit2Signature,
    }
}

fn pure_payload_checks(decoded: &Decoded) -> Result<(), Rejection> {
    match &decoded.payload {
        ExactEvmPayload::Eip3009(payload) => {
            if payload.authorization.to != decoded.pay_to {
                return Err(Rejection::new(&ExactEvmError::PayloadRecipientMismatch));
            }
            if payload.authorization.value != decoded.amount {
                return Err(Rejection::new(&ExactEvmError::AuthorizationValueMismatch));
            }
        }
        ExactEvmPayload::Permit2(payload) => {
            let auth = &payload.permit2_authorization;
            if auth.spender != EXACT_PERMIT2_PROXY {
                return Err(Rejection::new(&ExactEvmError::InvalidPermit2Spender));
            }
            if auth.witness.to != decoded.pay_to {
                return Err(Rejection::new(
                    &ExactEvmError::InvalidPermit2RecipientMismatch,
                ));
            }
            if auth.permitted.token != decoded.asset {
                return Err(Rejection::new(&ExactEvmError::Permit2TokenMismatch));
            }
            if auth.permitted.amount != decoded.amount {
                return Err(Rejection::new(&ExactEvmError::Permit2AmountMismatch));
            }
        }
    }
    Ok(())
}

fn window_checks(payload: &ExactEvmPayload, now: u64) -> Result<(), Rejection> {
    let now = U256::from(now);
    let propagation = U256::from(PROPAGATION_MARGIN_SECS);
    match payload {
        ExactEvmPayload::Eip3009(payload) => {
            let auth = &payload.authorization;
            if auth.valid_before < now + propagation {
                return Err(Rejection::new(&ExactEvmError::AuthorizationValidBefore));
            }
            if auth.valid_after > now {
                return Err(Rejection::new(&ExactEvmError::AuthorizationValidAfter));
            }
        }
        ExactEvmPayload::Permit2(payload) => {
            let auth = &payload.permit2_authorization;
            if auth.deadline < now + propagation {
                return Err(Rejection::new(&ExactEvmError::Permit2DeadlineExpired));
            }
            if auth.witness.valid_after > now {
                return Err(Rejection::new(&ExactEvmError::Permit2NotYetValid));
            }
        }
    }
    Ok(())
}

pub(crate) async fn signature_valid(
    provider: &dyn Provider,
    payer: Address,
    payer_deployed: bool,
    digest: alloy_primitives::B256,
    original: &Bytes,
    classification: &ClassifiedSignature,
    reject_high_s: bool,
) -> Result<SignatureVerdict, Fault> {
    if payer_deployed {
        let signature = match classification {
            ClassifiedSignature::Erc6492(wrapper) => wrapper.inner.clone(),
            _ => original.clone(),
        };
        let outcome = provider
            .call(&CallRequest {
                from: None,
                to: payer,
                data: crate::settle::erc1271_is_valid_signature(digest, signature),
            })
            .await?;
        return Ok(match outcome {
            CallOutcome::Success(bytes) if bytes.get(..4) == Some(ERC1271_MAGIC.as_slice()) => {
                SignatureVerdict::Valid
            }
            _ => SignatureVerdict::Invalid,
        });
    }
    if reject_high_s && crate::signature::has_high_s_ecdsa_shape(original) {
        return Ok(SignatureVerdict::NonCanonical);
    }
    let ClassifiedSignature::Ecdsa(signature) = classification else {
        return Ok(SignatureVerdict::Invalid);
    };
    if signature.recover_address(&digest) == Some(payer) {
        Ok(SignatureVerdict::Valid)
    } else {
        Ok(SignatureVerdict::Invalid)
    }
}

pub(crate) enum SignatureVerdict {
    Valid,
    Invalid,
    NonCanonical,
}

pub(crate) async fn call_u256(
    provider: &dyn Provider,
    to: Address,
    data: Bytes,
    from: Option<Address>,
) -> Result<U256, Fault> {
    let outcome = provider.call(&CallRequest { from, to, data }).await?;
    let CallOutcome::Success(bytes) = outcome else {
        return Err(Fault::bare(r402_core::error::FaultKind::Network));
    };
    let Some(word) = bytes
        .get(..32)
        .and_then(|part| <[u8; 32]>::try_from(part).ok())
    else {
        return Err(Fault::bare(r402_core::error::FaultKind::Network));
    };
    Ok(U256::from_be_bytes(word))
}

pub(crate) fn settlement_call(
    asset: Address,
    payload: &ExactEvmPayload,
    classification: &ClassifiedSignature,
    payer_deployed: bool,
) -> crate::settle::SettlementCall {
    match payload {
        ExactEvmPayload::Eip3009(payload) => {
            let classification = match classification.clone() {
                ClassifiedSignature::Erc6492(wrapper) if payer_deployed => {
                    ClassifiedSignature::Contract(wrapper.inner)
                }
                ClassifiedSignature::Ecdsa(_) if payer_deployed => {
                    ClassifiedSignature::Contract(payload.signature.clone())
                }
                other => other,
            };
            crate::settle::eip3009_settlement_call(asset, &payload.authorization, classification)
        }
        ExactEvmPayload::Permit2(payload) => {
            let signature =
                settlement_signature(classification, payer_deployed, &payload.signature);
            crate::settle::permit2_settlement_call(&payload.permit2_authorization, signature)
        }
    }
}

pub(crate) fn settlement_signature(
    classification: &ClassifiedSignature,
    payer_deployed: bool,
    original: &Bytes,
) -> Bytes {
    match classification {
        ClassifiedSignature::Erc6492(wrapper) => wrapper.inner.clone(),
        ClassifiedSignature::Ecdsa(signature) if !payer_deployed => signature.normalised_bytes(),
        _ => original.clone(),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    use alloy_primitives::{Address, B256, Bytes, U256, address, b256};
    use alloy_sol_types::SolValue;
    use futures_executor::block_on;
    use r402_core::mechanism::VerifyContext;
    use r402_core::time::UnixTime;
    use r402_core::wire::{PaymentPayload, PaymentRequest, PaymentRequirements};

    use super::*;
    use crate::provider::{CallOutcome, FeeData, Receipt, SendOutcome, SendRejection};
    use crate::wire::{
        Eip3009Authorization, Eip3009Payload, Permit2Authorization, Permit2Payload, Permit2Witness,
        TokenPermissions,
    };

    const PAYER: Address = address!("f39Fd6e51aad88F6F4ce6aB8827279cffFb92266");
    const ASSET: Address = address!("036CbD53842c5426634e7929541eC2318f3dCF7e");
    const PAY_TO: Address = address!("209693Bc6afc0C5328bA36FaF03C514EF312287C");
    const FACILITATOR: Address = address!("70997970C51812dc3A010C7d01b50e0d17dc79C8");
    const SIG: &str = "0x608386f624d709dbef9605b946269f99c5e6d8b8feaa76a22159373ca33d85d956ecd7585354362f393e91d3f69ed83ffebe7c553a58e1f39ccd47d5781b145b1c";
    const WRONG_SIG: &str = "0x608386f624d709dbef9605b946269f99c5e6d8b8feaa76a22159373ca33d85da56ecd7585354362f393e91d3f69ed83ffebe7c553a58e1f39ccd47d5781b145b1c";
    const INVALID_V_SIG: &str = "0x608386f624d709dbef9605b946269f99c5e6d8b8feaa76a22159373ca33d85d956ecd7585354362f393e91d3f69ed83ffebe7c553a58e1f39ccd47d5781b145b02";
    const HIGH_S_SIG: &str = "0x608386f624d709dbef9605b946269f99c5e6d8b8feaa76a22159373ca33d85d9a91328a7acabc9d0c6c16e2c096127bebbf0609174efbe48230516b7581b2ce61c";
    const PERMIT2_SIG: &str = "0xa72154a7d2b540da1e8608db67e094c75bddc8022a2f4a0963aaf9e6bf3e41fe7f2bb658d1838718be758906061f2787d06fdabd8e4d7a77877081ac4c039fe31c";

    #[derive(Default)]
    struct FakeProvider {
        calls: Mutex<Vec<String>>,
        data_calls: Mutex<Vec<(Address, Bytes)>>,
        codes: Mutex<BTreeMap<Address, Bytes>>,
        responses: Mutex<BTreeMap<[u8; 4], Bytes>>,
        revert_prefixes: Mutex<BTreeMap<[u8; 4], bool>>,
    }

    impl FakeProvider {
        fn record(&self, name: impl Into<String>) {
            self.calls.lock().unwrap().push(name.into());
        }
        fn call_names(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
        fn recorded_calls(&self) -> Vec<(Address, Bytes)> {
            self.data_calls.lock().unwrap().clone()
        }
        fn set_code(&self, address: Address, code: Bytes) {
            self.codes.lock().unwrap().insert(address, code);
        }
        fn set_word(&self, signature: &str, word: U256) {
            self.responses.lock().unwrap().insert(
                crate::settle::selector(signature),
                Bytes::from(word.to_be_bytes::<32>().to_vec()),
            );
        }
        fn set_bytes(&self, signature: &str, bytes: Bytes) {
            self.responses
                .lock()
                .unwrap()
                .insert(crate::settle::selector(signature), bytes);
        }
        fn revert_selector(&self, signature: &str) {
            self.revert_prefixes
                .lock()
                .unwrap()
                .insert(crate::settle::selector(signature), true);
        }
    }

    impl Provider for FakeProvider {
        fn chain_id(&self) -> BoxFuture<'_, Result<u64, Fault>> {
            Box::pin(async { Ok(1) })
        }
        fn balance(&self, _: Address) -> BoxFuture<'_, Result<U256, Fault>> {
            Box::pin(async { Ok(U256::ZERO) })
        }
        fn code(&self, address: Address) -> BoxFuture<'_, Result<Bytes, Fault>> {
            self.record(format!("code:{address:?}"));
            let value = self
                .codes
                .lock()
                .unwrap()
                .get(&address)
                .cloned()
                .unwrap_or_default();
            Box::pin(std::future::ready(Ok(value)))
        }
        fn call<'a>(
            &'a self,
            request: &'a CallRequest,
        ) -> BoxFuture<'a, Result<CallOutcome, Fault>> {
            self.record(format!("call:{:?}:{}", request.to, request.data.len()));
            self.data_calls
                .lock()
                .unwrap()
                .push((request.to, request.data.clone()));
            let selector = request
                .data
                .get(..4)
                .and_then(|part| <[u8; 4]>::try_from(part).ok());
            if selector.is_some_and(|sel| self.revert_prefixes.lock().unwrap().contains_key(&sel)) {
                return Box::pin(std::future::ready(Ok(CallOutcome::Reverted(Bytes::new()))));
            }
            let answer = selector
                .and_then(|sel| self.responses.lock().unwrap().get(&sel).cloned())
                .unwrap_or_else(|| Bytes::from(U256::ZERO.to_be_bytes::<32>().to_vec()));
            Box::pin(std::future::ready(Ok(CallOutcome::Success(answer))))
        }
        fn estimate_gas<'a>(
            &'a self,
            _request: &'a CallRequest,
        ) -> BoxFuture<'a, Result<Result<u64, Bytes>, Fault>> {
            Box::pin(std::future::ready(Ok(Ok(1))))
        }
        fn fees(&self) -> BoxFuture<'_, Result<FeeData, Fault>> {
            Box::pin(std::future::ready(Err(Fault::bare(
                r402_core::error::FaultKind::Network,
            ))))
        }
        fn nonce(&self, _account: Address, _pending: bool) -> BoxFuture<'_, Result<u64, Fault>> {
            Box::pin(std::future::ready(Ok(0)))
        }
        fn send_raw<'a>(&'a self, _raw: &'a Bytes) -> BoxFuture<'a, Result<SendOutcome, Fault>> {
            Box::pin(std::future::ready(Ok(SendOutcome::Accepted)))
        }
        fn transaction_input(
            &self,
            _hash: B256,
        ) -> BoxFuture<'_, Result<Option<(Address, Bytes)>, Fault>> {
            Box::pin(std::future::ready(Ok(None)))
        }
        fn receipt(&self, _hash: B256) -> BoxFuture<'_, Result<Option<Receipt>, Fault>> {
            Box::pin(std::future::ready(Ok(None)))
        }
        fn block_number(&self) -> BoxFuture<'_, Result<u64, Fault>> {
            Box::pin(std::future::ready(Ok(0)))
        }
    }

    fn eip3009_payload(signature: &str) -> ExactEvmPayload {
        ExactEvmPayload::Eip3009(Eip3009Payload {
            signature: crate::wire::signature_bytes(signature).unwrap(),
            authorization: Eip3009Authorization {
                from: PAYER,
                to: PAY_TO,
                value: U256::from(10000),
                valid_after: U256::from(90),
                valid_before: U256::from(200),
                nonce: b256!("f3746613c2d920b5fdabc0856f2aeb2d4f88ee6037b8cc5d04a71a4462f13480"),
            },
        })
    }

    fn permit2_payload() -> ExactEvmPayload {
        ExactEvmPayload::Permit2(Permit2Payload {
            signature: Bytes::from(vec![7_u8; 64]),
            permit2_authorization: Permit2Authorization {
                permitted: TokenPermissions {
                    token: ASSET,
                    amount: U256::from(10000),
                },
                from: PAYER,
                spender: EXACT_PERMIT2_PROXY,
                nonce: U256::from(7),
                deadline: U256::from(200),
                witness: Permit2Witness {
                    to: PAY_TO,
                    valid_after: U256::from(90),
                },
            },
        })
    }

    fn requirements(method: Option<&str>) -> PaymentRequirements {
        let mut extra = serde_json::Map::new();
        if let Some(method) = method {
            extra.insert(
                "assetTransferMethod".to_owned(),
                serde_json::Value::String(method.to_owned()),
            );
        }
        extra.insert(
            "name".to_owned(),
            serde_json::Value::String("USDC".to_owned()),
        );
        extra.insert(
            "version".to_owned(),
            serde_json::Value::String("2".to_owned()),
        );
        PaymentRequirements {
            scheme: "exact".parse().unwrap(),
            network: "eip155:84532".parse().unwrap(),
            amount: "10000".parse().unwrap(),
            asset: ASSET.to_string(),
            pay_to: PAY_TO.to_string(),
            max_timeout_seconds: 60,
            extra: Some(extra),
        }
    }

    fn make_request(payload: ExactEvmPayload, method: Option<&str>) -> PaymentRequest {
        let requirements = requirements(method);
        PaymentRequest {
            x402_version: Default::default(),
            payment_payload: PaymentPayload {
                x402_version: Default::default(),
                resource: None,
                accepted: requirements.clone(),
                payload: payload.to_object(),
                extensions: None,
            },
            payment_requirements: requirements,
        }
    }

    struct VerifyOnlySubmitter;

    impl crate::submitter::Submitter for VerifyOnlySubmitter {
        fn accounts(&self) -> Vec<Address> {
            vec![FACILITATOR]
        }

        fn chain_id(&self) -> u64 {
            84532
        }

        fn sign<'a>(
            &'a self,
            _: &'a crate::submitter::TxRequest,
            _: &'a r402_core::settlement::SettleContext,
        ) -> BoxFuture<'a, Result<crate::submitter::SignedTx, Fault>> {
            Box::pin(async { Err(Fault::bare(r402_core::error::FaultKind::Task)) })
        }

        fn send<'a>(
            &'a self,
            _: &'a crate::submitter::SignedTx,
            _: &'a r402_core::settlement::SettleContext,
        ) -> BoxFuture<'a, Result<Result<(), SendRejection>, Fault>> {
            Box::pin(async { Err(Fault::bare(r402_core::error::FaultKind::Task)) })
        }
    }

    fn make_facilitator(provider: Arc<FakeProvider>) -> ExactEvmFacilitator {
        ExactEvmFacilitator::new(
            "eip155:84532".parse().unwrap(),
            ChainConfig {
                provider,
                confirmations: 1,
                legacy: false,
                max_fee_per_gas: 1,
                max_priority_fee_per_gas: 1,
                gas_cap: 1_000_000,
            },
            Arc::new(VerifyOnlySubmitter),
        )
        .unwrap()
    }

    fn verify_outcome_at(
        facilitator: &ExactEvmFacilitator,
        request: &PaymentRequest,
        now: u64,
    ) -> Result<Verified, Rejection> {
        block_on(facilitator.verify(
            request,
            &VerifyContext {
                now: UnixTime::from_secs(now),
            },
        ))
        .unwrap()
    }

    fn verify_outcome(
        facilitator: &ExactEvmFacilitator,
        request: &PaymentRequest,
    ) -> Result<Verified, Rejection> {
        verify_outcome_at(facilitator, request, 100)
    }

    fn code(err: &Rejection) -> String {
        err.code().to_owned()
    }

    fn deployed_provider() -> Arc<FakeProvider> {
        let provider = Arc::new(FakeProvider::default());
        provider.set_code(ASSET, Bytes::from(vec![1_u8]));
        provider.set_word("balanceOf(address)", U256::from(10000));
        provider
    }

    /// req: SCHEME-EXACT-EVM-012, SCHEME-EXACT-EVM-013, SCHEME-EXACT-EVM-016, CORE-128
    #[test]
    fn valid_eip3009_payment_verifies_after_ordered_network_checks() {
        let provider = deployed_provider();
        let facilitator = make_facilitator(provider.clone());
        let verified =
            verify_outcome(&facilitator, &make_request(eip3009_payload(SIG), None)).unwrap();
        assert_eq!(verified.payer.as_deref(), Some(PAYER.to_string().as_str()));
        let calls = provider.call_names();
        assert!(calls[0].starts_with("code:"));
        assert!(calls[1].starts_with("code:"));
        assert!(calls.iter().skip(2).all(|name| name.starts_with("call:")));
    }

    /// req: SCHEME-EXACT-EVM-003, SCHEME-EXACT-EVM-014
    #[test]
    fn cheap_requirements_failures_make_no_network_calls() {
        let provider = Arc::new(FakeProvider::default());
        let facilitator = make_facilitator(provider.clone());
        let mut request = make_request(eip3009_payload(SIG), None);
        request.payment_payload.accepted.amount = "10001".parse().unwrap();
        let err = verify_outcome(&facilitator, &request).unwrap_err();
        assert_eq!(err.code(), "invalid_payment_requirements");
        assert!(provider.call_names().is_empty());
    }

    #[test]
    fn unsupported_scheme_and_network_are_rejected_before_payload_decode() {
        let provider = Arc::new(FakeProvider::default());
        let facilitator = make_facilitator(provider.clone());
        let mut request = make_request(eip3009_payload(SIG), None);
        request.payment_requirements.scheme = "other".parse().unwrap();
        request.payment_payload.accepted.scheme = "other".parse().unwrap();
        assert_eq!(
            code(&verify_outcome(&facilitator, &request).unwrap_err()),
            "unsupported_scheme"
        );

        let mut request = make_request(eip3009_payload(SIG), None);
        request.payment_requirements.network = "eip155:1".parse().unwrap();
        request.payment_payload.accepted.network = "eip155:1".parse().unwrap();
        assert_eq!(
            code(&verify_outcome(&facilitator, &request).unwrap_err()),
            "invalid_network"
        );
        assert!(provider.call_names().is_empty());
    }

    /// req: SCHEME-EXACT-EVM-008, SCHEME-EXACT-EVM-010
    #[test]
    fn missing_eip3009_domain_is_rejected_before_network_calls() {
        let provider = Arc::new(FakeProvider::default());
        let facilitator = make_facilitator(provider.clone());
        let mut request = make_request(eip3009_payload(SIG), None);
        for object in [
            &mut request.payment_requirements.extra,
            &mut request.payment_payload.accepted.extra,
        ] {
            object.as_mut().unwrap().remove("name");
        }
        let err = verify_outcome(&facilitator, &request).unwrap_err();
        assert_eq!(code(&err), ExactEvmError::MissingEip712Domain.as_str());
        assert!(provider.call_names().is_empty());
    }

    /// req: SCHEME-EXACT-EVM-003, SCHEME-EXACT-EVM-014, CORE-055, CORE-056
    #[test]
    fn recipient_and_amount_mismatches_are_pure_and_carry_payer() {
        let provider = Arc::new(FakeProvider::default());
        let facilitator = make_facilitator(provider.clone());
        let mut payload = eip3009_payload(SIG);
        let ExactEvmPayload::Eip3009(inner) = &mut payload else {
            panic!("wrong payload")
        };
        inner.authorization.to = Address::ZERO;
        let err = verify_outcome(&facilitator, &make_request(payload, None)).unwrap_err();
        assert_eq!(code(&err), ExactEvmError::PayloadRecipientMismatch.as_str());
        assert_eq!(err.payer(), Some(PAYER.to_string().as_str()));

        let mut payload = eip3009_payload(SIG);
        let ExactEvmPayload::Eip3009(inner) = &mut payload else {
            panic!("wrong payload")
        };
        inner.authorization.value = U256::from(9999);
        let err = verify_outcome(&facilitator, &make_request(payload, None)).unwrap_err();
        assert_eq!(
            code(&err),
            ExactEvmError::AuthorizationValueMismatch.as_str()
        );
        assert!(provider.call_names().is_empty());
    }

    /// req: SCHEME-EXACT-EVM-014, CORE-057, CORE-058
    #[test]
    fn eip3009_validity_window_is_enforced_before_network_calls() {
        let provider = Arc::new(FakeProvider::default());
        let facilitator = make_facilitator(provider.clone());
        for (field, expected) in [
            ("before", ExactEvmError::AuthorizationValidBefore.as_str()),
            ("after", ExactEvmError::AuthorizationValidAfter.as_str()),
        ] {
            let mut payload = eip3009_payload(SIG);
            let ExactEvmPayload::Eip3009(inner) = &mut payload else {
                panic!("wrong payload")
            };
            if field == "before" {
                inner.authorization.valid_before = U256::from(105);
            } else {
                inner.authorization.valid_after = U256::from(101);
            }
            let err = verify_outcome(&facilitator, &make_request(payload, None)).unwrap_err();
            assert_eq!(code(&err), expected);
        }
        assert!(provider.call_names().is_empty());
    }

    /// req: SCHEME-EXACT-EVM-005, SCHEME-EXACT-EVM-012, CORE-052, CORE-128
    #[test]
    fn malformed_wrong_and_noncanonical_eip3009_signatures_are_distinct() {
        let provider = deployed_provider();
        let facilitator = make_facilitator(provider.clone());
        let err = verify_outcome(
            &facilitator,
            &make_request(eip3009_payload(INVALID_V_SIG), None),
        )
        .unwrap_err();
        assert_eq!(code(&err), ExactEvmError::PayloadSignature.as_str());

        let err = verify_outcome(
            &facilitator,
            &make_request(eip3009_payload(WRONG_SIG), None),
        )
        .unwrap_err();
        assert_eq!(code(&err), ExactEvmError::PayloadSignature.as_str());

        let provider = deployed_provider();
        let facilitator = make_facilitator(provider.clone());
        let err = verify_outcome(
            &facilitator,
            &make_request(eip3009_payload(HIGH_S_SIG), None),
        )
        .unwrap_err();
        assert_eq!(code(&err), ExactEvmError::NonCanonicalSignature.as_str());
    }

    /// req: SCHEME-EXACT-EVM-013
    #[test]
    fn missing_asset_contract_and_insufficient_balance_are_ordered() {
        let provider = Arc::new(FakeProvider::default());
        let facilitator = make_facilitator(provider.clone());
        let err =
            verify_outcome(&facilitator, &make_request(eip3009_payload(SIG), None)).unwrap_err();
        assert_eq!(code(&err), ExactEvmError::AssetNotDeployedContract.as_str());

        let provider = deployed_provider();
        provider.set_word("balanceOf(address)", U256::from(9999));
        let facilitator = make_facilitator(provider.clone());
        let err =
            verify_outcome(&facilitator, &make_request(eip3009_payload(SIG), None)).unwrap_err();
        assert_eq!(code(&err), ErrorCode::InsufficientFunds.as_str());
    }

    /// req: SCHEME-EXACT-EVM-016, CORE-125
    #[test]
    fn nonce_reuse_and_simulation_revert_are_business_rejections() {
        let provider = deployed_provider();
        provider.set_word("authorizationState(address,bytes32)", U256::from(1));
        let facilitator = make_facilitator(provider.clone());
        let err =
            verify_outcome(&facilitator, &make_request(eip3009_payload(SIG), None)).unwrap_err();
        assert_eq!(code(&err), ExactEvmError::NonceAlreadyUsed.as_str());

        let provider = deployed_provider();
        provider.revert_selector("transferWithAuthorization(address,address,uint256,uint256,uint256,bytes32,uint8,bytes32,bytes32)");
        let facilitator = make_facilitator(provider.clone());
        let err =
            verify_outcome(&facilitator, &make_request(eip3009_payload(SIG), None)).unwrap_err();
        assert_eq!(
            code(&err),
            ExactEvmError::TransactionSimulationFailed.as_str()
        );
    }

    /// req: SCHEME-EXACT-EVM-026, SCHEME-EXACT-EVM-040
    #[test]
    fn permit2_pure_field_and_window_checks_make_no_network_calls() {
        let cases: Vec<(fn(&mut Permit2Authorization), &str)> = vec![
            (
                |auth| auth.spender = Address::ZERO,
                ExactEvmError::InvalidPermit2Spender.as_str(),
            ),
            (
                |auth| auth.witness.to = Address::ZERO,
                ExactEvmError::InvalidPermit2RecipientMismatch.as_str(),
            ),
            (
                |auth| auth.permitted.token = Address::ZERO,
                ExactEvmError::Permit2TokenMismatch.as_str(),
            ),
            (
                |auth| auth.permitted.amount = U256::from(9999),
                ExactEvmError::Permit2AmountMismatch.as_str(),
            ),
            (
                |auth| auth.deadline = U256::from(105),
                ExactEvmError::Permit2DeadlineExpired.as_str(),
            ),
            (
                |auth| auth.witness.valid_after = U256::from(101),
                ExactEvmError::Permit2NotYetValid.as_str(),
            ),
        ];
        for (mutate, expected) in cases {
            let provider = Arc::new(FakeProvider::default());
            let facilitator = make_facilitator(provider.clone());
            let mut payload = permit2_payload();
            let ExactEvmPayload::Permit2(inner) = &mut payload else {
                panic!("wrong payload")
            };
            mutate(&mut inner.permit2_authorization);
            let err =
                verify_outcome(&facilitator, &make_request(payload, Some("permit2"))).unwrap_err();
            assert_eq!(code(&err), expected);
            assert!(provider.call_names().is_empty());
        }
    }

    #[test]
    fn malformed_permit2_ecdsa_v_is_invalid_permit2_signature() {
        let provider = Arc::new(FakeProvider::default());
        let facilitator = make_facilitator(provider.clone());
        let mut payload = permit2_payload();
        let ExactEvmPayload::Permit2(inner) = &mut payload else {
            panic!("wrong payload")
        };
        inner.signature = crate::wire::signature_bytes(INVALID_V_SIG).unwrap();
        let err =
            verify_outcome(&facilitator, &make_request(payload, Some("permit2"))).unwrap_err();
        assert_eq!(code(&err), ExactEvmError::InvalidPermit2Signature.as_str());
    }

    fn permit2_eoa_payload() -> ExactEvmPayload {
        let mut payload = permit2_payload();
        let ExactEvmPayload::Permit2(inner) = &mut payload else {
            panic!("wrong payload")
        };
        inner.signature = crate::wire::signature_bytes(PERMIT2_SIG).unwrap();
        inner.permit2_authorization.deadline = U256::from(1_740_672_154_u64);
        inner.permit2_authorization.witness.valid_after = U256::from(1_740_672_089_u64);
        payload
    }

    fn permit2_eoa_provider() -> Arc<FakeProvider> {
        let provider = Arc::new(FakeProvider::default());
        provider.set_code(ASSET, Bytes::from(vec![1_u8]));
        provider.set_code(EXACT_PERMIT2_PROXY, Bytes::from(vec![1_u8]));
        provider.set_word("balanceOf(address)", U256::from(10000));
        provider.set_word("allowance(address,address)", U256::from(10000));
        provider
    }

    /// req: SCHEME-EXACT-EVM-031, SCHEME-EXACT-EVM-032, SCHEME-EXACT-EVM-038
    #[test]
    fn valid_permit2_eoa_payment_recovers_the_signer() {
        let provider = permit2_eoa_provider();
        let facilitator = make_facilitator(provider);
        let verified = verify_outcome_at(
            &facilitator,
            &make_request(permit2_eoa_payload(), Some("permit2")),
            1_740_672_100,
        )
        .unwrap();
        assert_eq!(verified.payer.as_deref(), Some(PAYER.to_string().as_str()));
    }

    /// The six-second propagation margin is exact verification policy, not the chain's expiry rule;
    /// because it rejects new preparations from deadline - 5 onward, re-preparing at the ledger boundary is unreachable.
    /// req: SCHEME-EXACT-EVM-014, SCHEME-EXACT-EVM-040
    #[test]
    fn exact_validity_windows_keep_the_six_second_propagation_margin() {
        const PERMIT2_DEADLINE: u64 = 1_740_672_154;

        let provider = deployed_provider();
        let facilitator = make_facilitator(provider);
        assert!(
            verify_outcome_at(&facilitator, &make_request(eip3009_payload(SIG), None), 194,)
                .is_ok(),
            "EIP-3009 verifies at validBefore - 6"
        );
        for now in [195, 200] {
            let provider = Arc::new(FakeProvider::default());
            let facilitator = make_facilitator(provider.clone());
            let err =
                verify_outcome_at(&facilitator, &make_request(eip3009_payload(SIG), None), now)
                    .unwrap_err();
            assert_eq!(code(&err), ExactEvmError::AuthorizationValidBefore.as_str());
            assert!(provider.call_names().is_empty());
        }

        let provider = permit2_eoa_provider();
        let facilitator = make_facilitator(provider);
        assert!(
            verify_outcome_at(
                &facilitator,
                &make_request(permit2_eoa_payload(), Some("permit2")),
                PERMIT2_DEADLINE - 6,
            )
            .is_ok(),
            "Permit2 verifies at deadline - 6"
        );
        for now in [PERMIT2_DEADLINE - 5, PERMIT2_DEADLINE] {
            let provider = Arc::new(FakeProvider::default());
            let facilitator = make_facilitator(provider.clone());
            let err = verify_outcome_at(
                &facilitator,
                &make_request(permit2_eoa_payload(), Some("permit2")),
                now,
            )
            .unwrap_err();
            assert_eq!(code(&err), ExactEvmError::Permit2DeadlineExpired.as_str());
            assert!(provider.call_names().is_empty());
        }
    }

    fn permit2_contract_provider() -> Arc<FakeProvider> {
        let provider = Arc::new(FakeProvider::default());
        provider.set_code(PAYER, Bytes::from(vec![1_u8]));
        provider.set_code(ASSET, Bytes::from(vec![1_u8]));
        provider.set_code(EXACT_PERMIT2_PROXY, Bytes::from(vec![1_u8]));
        provider.set_bytes(
            "isValidSignature(bytes32,bytes)",
            Bytes::from(ERC1271_MAGIC.to_vec()),
        );
        provider.set_word("balanceOf(address)", U256::from(10000));
        provider.set_word("allowance(address,address)", U256::from(10000));
        provider
    }

    /// req: SCHEME-EXACT-EVM-031, SCHEME-EXACT-EVM-032, SCHEME-EXACT-EVM-033, SCHEME-EXACT-EVM-038, SCHEME-EXACT-EVM-042
    #[test]
    fn valid_permit2_contract_wallet_payment_verifies() {
        let provider = permit2_contract_provider();
        let facilitator = make_facilitator(provider.clone());
        let verified = verify_outcome(
            &facilitator,
            &make_request(permit2_payload(), Some("permit2")),
        )
        .unwrap();
        assert_eq!(verified.payer.as_deref(), Some(PAYER.to_string().as_str()));
    }

    /// req: CORE-128
    #[test]
    fn deployed_contract_wallets_use_the_bytes_transfer_overload() {
        let payload = eip3009_payload(SIG);
        let ExactEvmPayload::Eip3009(inner) = &payload else {
            panic!("wrong payload")
        };
        let classification = classify(&inner.signature).unwrap();
        let settlement = settlement_call(ASSET, &payload, &classification, true);
        assert!(settlement.data.starts_with(&crate::settle::selector(
            "transferWithAuthorization(address,address,uint256,uint256,uint256,bytes32,bytes)"
        )));
    }

    /// req: CORE-128
    #[test]
    fn permit2_contract_signature_bytes_are_not_reencoded() {
        let mut raw = crate::wire::signature_bytes(SIG).unwrap().to_vec();
        let last = raw.last_mut().unwrap();
        *last = 0;
        let original = Bytes::from(raw);
        let classification = classify(&original).unwrap();
        let contract_encoding = settlement_signature(&classification, true, &original);
        assert_eq!(contract_encoding, original);
        let eoa_encoding = settlement_signature(&classification, false, &original);
        assert_eq!(eoa_encoding.last(), Some(&27));
    }

    /// req: CORE-128
    #[test]
    fn contract_wallet_accepts_opaque_sixtyfive_byte_signature_encoding() {
        let provider = permit2_contract_provider();
        let facilitator = make_facilitator(provider);
        let mut payload = permit2_payload();
        let ExactEvmPayload::Permit2(inner) = &mut payload else {
            panic!("wrong payload")
        };
        inner.signature = crate::wire::signature_bytes(INVALID_V_SIG).unwrap();
        let verified =
            verify_outcome(&facilitator, &make_request(payload, Some("permit2"))).unwrap();
        assert_eq!(verified.payer.as_deref(), Some(PAYER.to_string().as_str()));
    }

    /// req: SCHEME-EXACT-EVM-033, SCHEME-EXACT-EVM-036, SCHEME-EXACT-EVM-038
    #[test]
    fn permit2_proxy_allowance_balance_nonce_and_simulation_errors() {
        let cases: Vec<(fn(&FakeProvider), &str)> = vec![
            (
                |provider| {
                    provider.codes.lock().unwrap().remove(&EXACT_PERMIT2_PROXY);
                },
                ExactEvmError::Permit2ProxyNotDeployed.as_str(),
            ),
            (
                |provider| provider.set_word("allowance(address,address)", U256::ZERO),
                ErrorCode::Permit2AllowanceRequired.as_str(),
            ),
            (
                |provider| provider.set_word("balanceOf(address)", U256::ZERO),
                ErrorCode::InsufficientFunds.as_str(),
            ),
            (
                |provider| provider.set_word("nonceBitmap(address,uint256)", U256::from(128)),
                ExactEvmError::Permit2InvalidNonce.as_str(),
            ),
            (
                |provider| {
                    provider.revert_selector("settle(((address,uint256),uint256,uint256),address,(address,uint256),bytes)");
                },
                ExactEvmError::Permit2SimulationFailed.as_str(),
            ),
        ];
        for (arrange, expected) in cases {
            let provider = permit2_contract_provider();
            arrange(&provider);
            let facilitator = make_facilitator(provider.clone());
            let err = verify_outcome(
                &facilitator,
                &make_request(permit2_payload(), Some("permit2")),
            )
            .unwrap_err();
            assert_eq!(code(&err), expected);
        }
    }

    fn counterfactual_payload(factory: Address) -> ExactEvmPayload {
        let inner = Bytes::from(vec![9_u8; 64]);
        let mut encoded = (factory, Bytes::from(vec![1_u8, 2]), inner).abi_encode_params();
        encoded.extend_from_slice(crate::networks::ERC6492_MAGIC.as_slice());
        let ExactEvmPayload::Eip3009(mut payload) = eip3009_payload(SIG) else {
            panic!("wrong payload")
        };
        payload.signature = Bytes::from(encoded);
        ExactEvmPayload::Eip3009(payload)
    }

    fn counterfactual_permit2_payload(factory: Address) -> ExactEvmPayload {
        let inner = Bytes::from(vec![9_u8; 64]);
        let mut encoded = (factory, Bytes::from(vec![1_u8, 2]), inner).abi_encode_params();
        encoded.extend_from_slice(crate::networks::ERC6492_MAGIC.as_slice());
        let ExactEvmPayload::Permit2(mut payload) = permit2_payload() else {
            panic!("wrong payload")
        };
        payload.signature = Bytes::from(encoded);
        ExactEvmPayload::Permit2(payload)
    }

    #[test]
    fn counterfactual_permit2_requires_allowance_even_when_reads_are_high() {
        let factory = address!("00000000000000000000000000000000000000aa");
        let provider = permit2_contract_provider();
        provider.codes.lock().unwrap().remove(&PAYER);
        provider.set_code(MULTICALL3, Bytes::from(vec![1_u8]));
        let facilitator = make_facilitator(provider).with_eip6492_factory(factory);
        let err = verify_outcome(
            &facilitator,
            &make_request(counterfactual_permit2_payload(factory), Some("permit2")),
        )
        .unwrap_err();
        assert_eq!(code(&err), ErrorCode::Permit2AllowanceRequired.as_str());
    }

    #[test]
    fn erc6492_factory_allowlist_and_multicall3_are_fail_closed() {
        let factory = address!("00000000000000000000000000000000000000aa");
        let provider = deployed_provider();
        let facilitator = make_facilitator(provider.clone());
        let err = verify_outcome(
            &facilitator,
            &make_request(counterfactual_payload(factory), None),
        )
        .unwrap_err();
        assert_eq!(code(&err), ExactEvmError::Eip6492FactoryNotAllowed.as_str());

        let facilitator = make_facilitator(provider.clone()).with_eip6492_factory(factory);
        let err = verify_outcome(
            &facilitator,
            &make_request(counterfactual_payload(factory), None),
        )
        .unwrap_err();
        assert_eq!(
            code(&err),
            ExactEvmError::PayloadUndeployedSmartWallet.as_str()
        );

        provider.set_code(MULTICALL3, Bytes::from(vec![1_u8]));
        let facilitator = make_facilitator(provider).with_eip6492_factory(factory);
        let verified = verify_outcome(
            &facilitator,
            &make_request(counterfactual_payload(factory), None),
        )
        .unwrap();
        assert_eq!(verified.payer.as_deref(), Some(PAYER.to_string().as_str()));
    }

    fn verify_error(
        provider: Arc<FakeProvider>,
        payload: ExactEvmPayload,
        method: Option<&str>,
    ) -> Rejection {
        let facilitator = make_facilitator(provider);
        verify_outcome(&facilitator, &make_request(payload, method)).unwrap_err()
    }

    fn eip3009_with(mutate: impl FnOnce(&mut Eip3009Authorization)) -> ExactEvmPayload {
        let mut payload = eip3009_payload(SIG);
        let ExactEvmPayload::Eip3009(inner) = &mut payload else {
            panic!("wrong payload")
        };
        mutate(&mut inner.authorization);
        payload
    }

    fn permit2_with(mutate: impl FnOnce(&mut Permit2Authorization)) -> ExactEvmPayload {
        let mut payload = permit2_payload();
        let ExactEvmPayload::Permit2(inner) = &mut payload else {
            panic!("wrong payload")
        };
        mutate(&mut inner.permit2_authorization);
        payload
    }

    fn produced_rejection(variant: ExactEvmError) -> Rejection {
        match variant {
            ExactEvmError::AuthorizationValidAfter => verify_error(
                Arc::new(FakeProvider::default()),
                eip3009_with(|auth| auth.valid_after = U256::from(101)),
                None,
            ),
            ExactEvmError::AuthorizationValidBefore => verify_error(
                Arc::new(FakeProvider::default()),
                eip3009_with(|auth| auth.valid_before = U256::from(105)),
                None,
            ),
            ExactEvmError::AuthorizationValueMismatch => verify_error(
                Arc::new(FakeProvider::default()),
                eip3009_with(|auth| auth.value = U256::from(9999)),
                None,
            ),
            ExactEvmError::PayloadSignature => {
                verify_error(deployed_provider(), eip3009_payload(WRONG_SIG), None)
            }
            ExactEvmError::PayloadRecipientMismatch => verify_error(
                Arc::new(FakeProvider::default()),
                eip3009_with(|auth| auth.to = Address::ZERO),
                None,
            ),
            ExactEvmError::MissingEip712Domain => {
                let provider = Arc::new(FakeProvider::default());
                let facilitator = make_facilitator(provider);
                let mut request = make_request(eip3009_payload(SIG), None);
                for object in [
                    &mut request.payment_requirements.extra,
                    &mut request.payment_payload.accepted.extra,
                ] {
                    object.as_mut().unwrap().remove("name");
                }
                verify_outcome(&facilitator, &request).unwrap_err()
            }
            ExactEvmError::NonCanonicalSignature => {
                verify_error(deployed_provider(), eip3009_payload(HIGH_S_SIG), None)
            }
            ExactEvmError::NonceAlreadyUsed => {
                let provider = deployed_provider();
                provider.set_word("authorizationState(address,bytes32)", U256::from(1));
                verify_error(provider, eip3009_payload(SIG), None)
            }
            ExactEvmError::TransactionSimulationFailed => {
                let provider = deployed_provider();
                provider.revert_selector("transferWithAuthorization(address,address,uint256,uint256,uint256,bytes32,uint8,bytes32,bytes32)");
                verify_error(provider, eip3009_payload(SIG), None)
            }
            ExactEvmError::TransferEventMismatch => crate::settle::transfer_event_mismatch(
                &Receipt {
                    status: true,
                    from: PAYER,
                    to: Some(ASSET),
                    block_number: 1,
                    logs: Vec::new(),
                },
                ASSET,
                PAYER,
                PAY_TO,
                U256::from(10000),
            )
            .unwrap(),
            ExactEvmError::PayloadUndeployedSmartWallet => {
                let factory = address!("00000000000000000000000000000000000000aa");
                let provider = deployed_provider();
                let facilitator = make_facilitator(provider).with_eip6492_factory(factory);
                verify_outcome(
                    &facilitator,
                    &make_request(counterfactual_payload(factory), None),
                )
                .unwrap_err()
            }
            ExactEvmError::Eip6492FactoryNotAllowed => verify_error(
                deployed_provider(),
                counterfactual_payload(address!("00000000000000000000000000000000000000aa")),
                None,
            ),
            ExactEvmError::AssetNotDeployedContract => verify_error(
                Arc::new(FakeProvider::default()),
                eip3009_payload(SIG),
                None,
            ),
            ExactEvmError::InvalidPermit2Spender => verify_error(
                Arc::new(FakeProvider::default()),
                permit2_with(|auth| auth.spender = Address::ZERO),
                Some("permit2"),
            ),
            ExactEvmError::InvalidPermit2RecipientMismatch => verify_error(
                Arc::new(FakeProvider::default()),
                permit2_with(|auth| auth.witness.to = Address::ZERO),
                Some("permit2"),
            ),
            ExactEvmError::Permit2DeadlineExpired => verify_error(
                Arc::new(FakeProvider::default()),
                permit2_with(|auth| auth.deadline = U256::from(105)),
                Some("permit2"),
            ),
            ExactEvmError::Permit2NotYetValid => verify_error(
                Arc::new(FakeProvider::default()),
                permit2_with(|auth| auth.witness.valid_after = U256::from(101)),
                Some("permit2"),
            ),
            ExactEvmError::Permit2AmountMismatch => verify_error(
                Arc::new(FakeProvider::default()),
                permit2_with(|auth| auth.permitted.amount = U256::from(9999)),
                Some("permit2"),
            ),
            ExactEvmError::Permit2TokenMismatch => verify_error(
                Arc::new(FakeProvider::default()),
                permit2_with(|auth| auth.permitted.token = Address::ZERO),
                Some("permit2"),
            ),
            ExactEvmError::InvalidPermit2Signature => {
                let payload = permit2_with(|_| {});
                let ExactEvmPayload::Permit2(mut inner) = payload else {
                    panic!("wrong payload")
                };
                inner.signature = crate::wire::signature_bytes(INVALID_V_SIG).unwrap();
                verify_error(
                    Arc::new(FakeProvider::default()),
                    ExactEvmPayload::Permit2(inner),
                    Some("permit2"),
                )
            }
            ExactEvmError::Permit2SimulationFailed => {
                let provider = permit2_contract_provider();
                provider.revert_selector(
                    "settle(((address,uint256),uint256,uint256),address,(address,uint256),bytes)",
                );
                verify_error(provider, permit2_payload(), Some("permit2"))
            }
            ExactEvmError::Permit2ProxyNotDeployed => {
                let provider = permit2_contract_provider();
                provider.codes.lock().unwrap().remove(&EXACT_PERMIT2_PROXY);
                verify_error(provider, permit2_payload(), Some("permit2"))
            }
            ExactEvmError::Permit2InvalidNonce => {
                let provider = permit2_contract_provider();
                provider.set_word("nonceBitmap(address,uint256)", U256::from(128));
                verify_error(provider, permit2_payload(), Some("permit2"))
            }
            ExactEvmError::FacilitatorInsufficientBalance => {
                let payer = PAYER.to_string();
                crate::facilitator::send_rejection(SendRejection::InsufficientFunds, Some(&payer))
            }
        }
    }

    /// req: CORE-101, CORE-102, CORE-107, CORE-108, CORE-109, CORE-110, CORE-111, CORE-145
    #[test]
    fn every_error_code_is_produced_by_a_test_path() {
        let mut unique = BTreeSet::new();
        for variant in ExactEvmError::ALL {
            let rejection = produced_rejection(*variant);
            assert_eq!(rejection.code(), variant.as_str(), "{variant}");
            assert!(unique.insert(variant.as_str()));
        }
        assert_eq!(unique.len(), ExactEvmError::ALL.len());
    }
    // -- eip2612GasSponsoring extension verification --

    use alloy_signer::SignerSync as _;
    use alloy_signer_local::PrivateKeySigner;

    const UNITTEST_KEY: &str = "ac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
    const WRONG_KEY: &str = "59c6995e998f97a5a0044966f0945389dc9e86dae88c7a8412f4603b6b78690d";
    const EXT_DEADLINE: u64 = 1_740_672_154;
    const EXT_NOW: u64 = 1_740_672_100;

    fn permit_domain_separator() -> B256 {
        b256!("1111111111111111111111111111111111111111111111111111111111111111")
    }

    fn sign_permit(
        key: &str,
        domain_separator: B256,
        value: U256,
        nonce: U256,
        deadline: U256,
    ) -> [u8; 65] {
        let digest =
            crate::gas_sponsoring::permit_digest(&domain_separator, PAYER, value, nonce, deadline);
        let key_bytes = alloy_primitives::hex::decode_to_array::<_, 32>(key).unwrap();
        let signer = PrivateKeySigner::from_slice(&key_bytes).unwrap();
        signer.sign_hash_sync(&digest).unwrap().as_bytes()
    }

    fn extension_info(
        signature: [u8; 65],
        nonce: u64,
        amount: u64,
        deadline: u64,
    ) -> serde_json::Value {
        serde_json::json!({
            "from": PAYER.to_string(),
            "asset": ASSET.to_string(),
            "spender": PERMIT2.to_string(),
            "amount": amount.to_string(),
            "nonce": nonce.to_string(),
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

    fn request_with_extensions(
        payload: ExactEvmPayload,
        extensions: r402_core::wire::Extensions,
    ) -> PaymentRequest {
        let mut request = make_request(payload, Some("permit2"));
        request.payment_payload.extensions = Some(extensions);
        request
    }

    fn valid_extension_request() -> PaymentRequest {
        let signature = sign_permit(
            UNITTEST_KEY,
            permit_domain_separator(),
            U256::from(10000),
            U256::ZERO,
            U256::from(EXT_DEADLINE),
        );
        let info = extension_info(signature, 0, 10000, EXT_DEADLINE);
        request_with_extensions(permit2_eoa_payload(), extensions_value(info))
    }

    fn multicall_response(domain_separator: B256, nonce: U256) -> Bytes {
        let results = vec![
            (true, Bytes::from(domain_separator.to_vec())),
            (true, Bytes::from(nonce.to_be_bytes::<32>().to_vec())),
        ];
        Bytes::from((results,).abi_encode_params())
    }

    fn extension_provider() -> Arc<FakeProvider> {
        let provider = permit2_eoa_provider();
        provider.set_bytes(
            "aggregate3((address,bool,bytes)[])",
            multicall_response(permit_domain_separator(), U256::ZERO),
        );
        provider
    }

    /// req: SCHEME-EXACT-EVM-035, SCHEME-EXACT-EVM-044, EXT-EIP2612GAS-006
    #[test]
    fn complete_extension_data_simulates_settle_with_permit_and_skips_allowance() {
        let provider = extension_provider();
        let facilitator = make_facilitator(provider.clone());
        let verified =
            verify_outcome_at(&facilitator, &valid_extension_request(), EXT_NOW).unwrap();
        assert_eq!(verified.payer.as_deref(), Some(PAYER.to_string().as_str()));
        let allowance_selector = crate::settle::selector("allowance(address,address)");
        let settle_with_permit = crate::settle::selector(
            "settleWithPermit((uint256,uint256,bytes32,bytes32,uint8),((address,uint256),uint256,uint256),address,(address,uint256),bytes)",
        );
        let plain_settle = crate::settle::selector(
            "settle(((address,uint256),uint256,uint256),address,(address,uint256),bytes)",
        );
        // Exactly one eth_call carries the settleWithPermit encoding; the plain
        // settle encoding is never simulated and the allowance is never read.
        // The balance and nonce-bitmap reads still happen: the permit replaces
        // the allowance step only.
        let balance_selector = crate::settle::selector("balanceOf(address)");
        let bitmap_selector = crate::settle::selector("nonceBitmap(address,uint256)");
        let recorded = provider.recorded_calls();
        let mut saw_with_permit = false;
        let mut saw_balance = false;
        let mut saw_bitmap = false;
        for (_, data) in &recorded {
            assert_ne!(
                data.get(..4),
                Some(plain_settle.as_slice()),
                "plain settle never simulated"
            );
            assert_ne!(
                data.get(..4),
                Some(allowance_selector.as_slice()),
                "allowance is never read on the extension path"
            );
            if data.get(..4) == Some(settle_with_permit.as_slice()) {
                saw_with_permit = true;
            }
            if data.get(..4) == Some(balance_selector.as_slice()) {
                saw_balance = true;
            }
            if data.get(..4) == Some(bitmap_selector.as_slice()) {
                saw_bitmap = true;
            }
        }
        assert!(
            saw_with_permit,
            "settleWithPermit was simulated: {recorded:?}"
        );
        assert!(saw_balance, "the balance read still happens: {recorded:?}");
        assert!(
            saw_bitmap,
            "the nonce-bitmap read still happens: {recorded:?}"
        );
    }

    /// req: SCHEME-EXACT-EVM-038
    #[test]
    fn extension_data_with_insufficient_balance_rejects_before_simulation() {
        let provider = extension_provider();
        provider.set_word("balanceOf(address)", U256::from(9999));
        let facilitator = make_facilitator(provider.clone());
        let err = verify_outcome_at(&facilitator, &valid_extension_request(), EXT_NOW).unwrap_err();
        assert_eq!(code(&err), ErrorCode::InsufficientFunds.as_str());
        let settle_with_permit = crate::settle::selector(
            "settleWithPermit((uint256,uint256,bytes32,bytes32,uint8),((address,uint256),uint256,uint256),address,(address,uint256),bytes)",
        );
        for (_, data) in provider.recorded_calls() {
            assert_ne!(
                data.get(..4),
                Some(settle_with_permit.as_slice()),
                "no simulation call once the balance check fails"
            );
        }
    }

    /// The permit replaces the allowance step only: a used Permit2 nonce bit
    /// rejects exactly as on the plain path.
    #[test]
    fn extension_data_with_used_nonce_bit_rejects_before_simulation() {
        let provider = extension_provider();
        // The payload nonce is 7: word 0, bit 7.
        provider.set_word("nonceBitmap(address,uint256)", U256::from(1 << 7));
        let facilitator = make_facilitator(provider.clone());
        let err = verify_outcome_at(&facilitator, &valid_extension_request(), EXT_NOW).unwrap_err();
        assert_eq!(code(&err), ExactEvmError::Permit2InvalidNonce.as_str());
        let settle_with_permit = crate::settle::selector(
            "settleWithPermit((uint256,uint256,bytes32,bytes32,uint8),((address,uint256),uint256,uint256),address,(address,uint256),bytes)",
        );
        for (_, data) in provider.recorded_calls() {
            assert_ne!(
                data.get(..4),
                Some(settle_with_permit.as_slice()),
                "no simulation call once the nonce-bitmap check fails"
            );
        }
    }

    /// req: SCHEME-EXACT-EVM-035
    #[test]
    fn bare_echoed_declaration_falls_through_to_the_plain_path() {
        let provider = extension_provider();
        let facilitator = make_facilitator(provider.clone());
        let info = serde_json::json!({"description": "echo", "version": "1"});
        let request = request_with_extensions(permit2_eoa_payload(), extensions_value(info));
        // Sufficient allowance: the plain path verifies untouched.
        let verified = verify_outcome_at(&facilitator, &request, EXT_NOW).unwrap();
        assert_eq!(verified.payer.as_deref(), Some(PAYER.to_string().as_str()));

        // Insufficient allowance: the plain-path rejection, not a format error.
        let provider = extension_provider();
        provider.set_word("allowance(address,address)", U256::ZERO);
        let facilitator = make_facilitator(provider);
        let err = verify_outcome_at(&facilitator, &request, EXT_NOW).unwrap_err();
        assert_eq!(code(&err), ErrorCode::Permit2AllowanceRequired.as_str());
    }

    /// req: SCHEME-EXACT-EVM-035, SCHEME-UPTO-EVM-078
    #[test]
    fn erc20_extension_data_is_ignored_on_the_plain_path() {
        // Sufficient allowance: verifies as a plain settle.
        let mut extensions = serde_json::Map::new();
        extensions.insert(
            "erc20ApprovalGasSponsoring".to_owned(),
            serde_json::json!({"info": {"signedTransaction": "0xdead"}}),
        );
        let request = request_with_extensions(
            permit2_eoa_payload(),
            r402_core::wire::Extensions(extensions),
        );
        let provider = permit2_eoa_provider();
        let facilitator = make_facilitator(provider);
        assert!(verify_outcome_at(&facilitator, &request, EXT_NOW).is_ok());

        // No allowance: the plain-path rejection.
        let provider = permit2_eoa_provider();
        provider.set_word("allowance(address,address)", U256::ZERO);
        let facilitator = make_facilitator(provider);
        let err = verify_outcome_at(&facilitator, &request, EXT_NOW).unwrap_err();
        assert_eq!(code(&err), ErrorCode::Permit2AllowanceRequired.as_str());
    }

    /// req: EXT-EIP2612GAS-002, EXT-EIP2612GAS-005
    #[test]
    fn extension_field_mismatches_reject_in_order() {
        let cases: Vec<(serde_json::Value, &str)> = {
            let base = serde_json::json!({
                "from": PAYER.to_string(),
                "asset": ASSET.to_string(),
                "spender": PERMIT2.to_string(),
                "amount": "10000",
                "nonce": "0",
                "deadline": EXT_DEADLINE.to_string(),
                "signature": format!("0x{}", "aa".repeat(65)),
                "version": "1"
            });
            let mut wrong_from = base.clone();
            wrong_from["from"] = serde_json::json!(PAY_TO.to_string());
            let mut wrong_asset = base.clone();
            wrong_asset["asset"] = serde_json::json!(PAY_TO.to_string());
            let mut wrong_spender = base.clone();
            wrong_spender["spender"] = serde_json::json!(PAY_TO.to_string());
            let mut short_deadline = base.clone();
            short_deadline["deadline"] = serde_json::json!("100");
            let mut wrong_amount = base.clone();
            wrong_amount["amount"] = serde_json::json!("9999");
            let mut bad_sig_shape = base.clone();
            bad_sig_shape["signature"] = serde_json::json!("0xaa");
            vec![
                (wrong_from, "eip2612_from_mismatch"),
                (wrong_asset, "eip2612_asset_mismatch"),
                (wrong_spender, "eip2612_spender_not_permit2"),
                (short_deadline, "eip2612_deadline_expired"),
                (wrong_amount, "permit2_2612_amount_mismatch"),
                (bad_sig_shape, "invalid_eip2612_extension_format"),
            ]
        };
        for (info, expected) in cases {
            let provider = extension_provider();
            let facilitator = make_facilitator(provider);
            let request = request_with_extensions(permit2_eoa_payload(), extensions_value(info));
            let err = verify_outcome_at(&facilitator, &request, EXT_NOW).unwrap_err();
            assert_eq!(code(&err), expected, "{expected}");
        }
    }

    /// req: EXT-EIP2612GAS-003
    #[test]
    fn asset_without_permit_surface_is_rejected() {
        // The multicall read reverts entirely.
        let provider = extension_provider();
        provider.revert_selector("aggregate3((address,bool,bytes)[])");
        let facilitator = make_facilitator(provider);
        let err = verify_outcome_at(&facilitator, &valid_extension_request(), EXT_NOW).unwrap_err();
        assert_eq!(code(&err), ErrorCode::InvalidPayload.as_str());
        assert_eq!(err.message(), Some("asset does not implement IERC20Permit"));

        // The token answers with short data: nonces() missing.
        let provider = extension_provider();
        let short = vec![
            (true, Bytes::from(permit_domain_separator().to_vec())),
            (true, Bytes::from(vec![1_u8, 2])),
        ];
        provider.set_bytes(
            "aggregate3((address,bool,bytes)[])",
            Bytes::from((short,).abi_encode_params()),
        );
        let facilitator = make_facilitator(provider);
        let err = verify_outcome_at(&facilitator, &valid_extension_request(), EXT_NOW).unwrap_err();
        assert_eq!(err.message(), Some("asset does not implement IERC20Permit"));
    }

    /// req: EXT-EIP2612GAS-004
    #[test]
    fn wrong_signer_permit_is_rejected_piecewise() {
        let signature = sign_permit(
            WRONG_KEY,
            permit_domain_separator(),
            U256::from(10000),
            U256::ZERO,
            U256::from(EXT_DEADLINE),
        );
        let info = extension_info(signature, 0, 10000, EXT_DEADLINE);
        let request = request_with_extensions(permit2_eoa_payload(), extensions_value(info));
        let provider = extension_provider();
        let facilitator = make_facilitator(provider);
        let err = verify_outcome_at(&facilitator, &request, EXT_NOW).unwrap_err();
        assert_eq!(code(&err), ErrorCode::InvalidPayload.as_str());
        assert_eq!(
            err.message(),
            Some("eip2612 permit signature does not recover to from")
        );
    }

    /// req: EXT-EIP2612GAS-006
    #[test]
    fn settle_with_permit_simulation_revert_is_simulation_failed() {
        let provider = extension_provider();
        provider.revert_selector(
            "settleWithPermit((uint256,uint256,bytes32,bytes32,uint8),((address,uint256),uint256,uint256),address,(address,uint256),bytes)",
        );
        let facilitator = make_facilitator(provider);
        let err = verify_outcome_at(&facilitator, &valid_extension_request(), EXT_NOW).unwrap_err();
        assert_eq!(code(&err), ExactEvmError::Permit2SimulationFailed.as_str());
    }
}

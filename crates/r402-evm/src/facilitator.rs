//! Facilitator trait and settlement implementation.

use alloy_primitives::{Address, B256, Bytes, U256};
use alloy_sol_types::SolValue;
use r402_core::BoxFuture;
use r402_core::error::{ErrorCode, Fault, FaultKind, Rejection};
use r402_core::mechanism::{FacilitatorMechanism, Verified, VerifyContext};
use r402_core::network::{Network, NetworkPattern};
use r402_core::scheme::Scheme;
use r402_core::settlement::{
    Broadcast, Observation, Prepared, SettleContext, Settlement, SettlementKey, TxRef,
};
use r402_core::wire::{Object, PaymentRequest};

use crate::error::ExactEvmError;
use crate::networks::PERMIT2;
use crate::provider::CallRequest;
use crate::signature::classify;
use crate::submitter::{SignedTx, TxRequest};
use crate::verify::{ExactEvmFacilitator, decode_pure, settlement_call};
use crate::wire::ExactEvmPayload;

struct EvmPrepared {
    tx: SignedTx,
    valid_until: u64,
    expiry_error: ExactEvmError,
}

fn invalid_payload() -> Rejection {
    Rejection::new(&ErrorCode::InvalidPayload)
}

fn unexpected(message: &'static str) -> Rejection {
    Rejection::new(&ErrorCode::UnexpectedSettleError).with_message(message)
}

fn payload_parts(request: &PaymentRequest) -> Result<(u64, ExactEvmPayload, Address), Rejection> {
    let network = &request.payment_requirements.network;
    let chain_id = crate::networks::chain_id(network).ok_or_else(invalid_payload)?;
    let decoded = decode_pure(request, chain_id)?;
    let payer = decoded.payload.payer();
    Ok((chain_id, decoded.payload, payer))
}

fn hex_address(address: Address) -> String {
    address.to_string().to_ascii_lowercase()
}

fn valid_before(payload: &ExactEvmPayload) -> (u64, ExactEvmError) {
    match payload {
        ExactEvmPayload::Eip3009(payload) => (
            payload.authorization.valid_before.saturating_to::<u64>(),
            ExactEvmError::AuthorizationValidBefore,
        ),
        ExactEvmPayload::Permit2(payload) => (
            payload
                .permit2_authorization
                .deadline
                .saturating_to::<u64>(),
            ExactEvmError::Permit2DeadlineExpired,
        ),
    }
}

impl FacilitatorMechanism for ExactEvmFacilitator {
    fn scheme(&self) -> &Scheme {
        static SCHEME: std::sync::OnceLock<Scheme> = std::sync::OnceLock::new();
        SCHEME.get_or_init(|| "exact".parse().unwrap_or_else(|_| unreachable!()))
    }

    fn family(&self) -> &NetworkPattern {
        static FAMILY: std::sync::OnceLock<NetworkPattern> = std::sync::OnceLock::new();
        FAMILY.get_or_init(|| "eip155:*".parse().unwrap_or_else(|_| unreachable!()))
    }

    fn kind_extra(&self, _network: &Network) -> Option<Object> {
        None
    }

    fn signers(&self, _network: &Network) -> Vec<String> {
        self.signers()
    }

    fn verify<'a>(
        &'a self,
        request: &'a PaymentRequest,
        ctx: &'a VerifyContext,
    ) -> BoxFuture<'a, Result<Result<Verified, Rejection>, Fault>> {
        ExactEvmFacilitator::verify(self, request, ctx)
    }

    fn settlement(&self) -> &dyn Settlement {
        self
    }
}

impl Settlement for ExactEvmFacilitator {
    fn key(&self, request: &PaymentRequest) -> Result<SettlementKey, Rejection> {
        let (chain_id, payload, payer) = payload_parts(request)?;
        let (domain, nonce, method) = match &payload {
            ExactEvmPayload::Eip3009(payload) => (
                request.payment_requirements.asset.clone(),
                payload.authorization.nonce.to_string(),
                "eip3009",
            ),
            ExactEvmPayload::Permit2(payload) => (
                PERMIT2.to_string(),
                payload.permit2_authorization.nonce.to_string(),
                "permit2",
            ),
        };
        Ok(SettlementKey::new(format!(
            "exact-evm:{chain_id}:{}:{}:{nonce}:{method}",
            domain.to_ascii_lowercase(),
            hex_address(payer)
        )))
    }

    fn valid_until(
        &self,
        request: &PaymentRequest,
    ) -> Result<r402_core::time::UnixTime, Rejection> {
        let (_, payload, _) = payload_parts(request)?;
        Ok(r402_core::time::UnixTime::from_secs(
            valid_before(&payload).0,
        ))
    }

    fn prepare<'a>(
        &'a self,
        request: &'a PaymentRequest,
        ctx: &'a SettleContext,
    ) -> BoxFuture<'a, Result<Result<Prepared, Rejection>, Fault>> {
        Box::pin(async move {
            let verified = self
                .verify(request, &VerifyContext { now: ctx.now })
                .await?;
            if let Err(rejection) = verified {
                return Ok(Err(rejection));
            }
            let network = &request.payment_requirements.network;
            let Some(chain) = self.networks.get(network) else {
                return Ok(Err(Rejection::new(&ErrorCode::InvalidNetwork)));
            };
            let provider = chain.provider.clone();
            let Some(chain_id) = crate::networks::chain_id(network) else {
                return Ok(Err(Rejection::new(&ErrorCode::InvalidNetwork)));
            };
            let decoded = match decode_pure(request, chain_id) {
                Ok(decoded) => decoded,
                Err(rejection) => return Ok(Err(rejection)),
            };
            let Some(submitter) = self.submitter.clone() else {
                return Err(Fault::bare(FaultKind::Task));
            };
            let payer = decoded.payload.payer();
            let payer_code = provider.code(payer).await?;
            let raw_sig = match &decoded.payload {
                ExactEvmPayload::Eip3009(payload) => &payload.signature,
                ExactEvmPayload::Permit2(payload) => &payload.signature,
            };
            let classification = match classify(raw_sig) {
                Ok(classification) => classification,
                Err(_) => return Ok(Err(invalid_payload())),
            };
            let call = settlement_call(
                decoded.asset,
                &decoded.payload,
                &classification,
                !payer_code.is_empty(),
            );
            let account = submitter
                .accounts()
                .first()
                .copied()
                .ok_or_else(|| Fault::bare(FaultKind::Task))?;
            let gas_request = CallRequest {
                from: Some(account),
                to: call.to,
                data: call.data.clone(),
            };
            let estimate = match provider.estimate_gas(&gas_request).await? {
                Ok(estimate) => estimate,
                Err(_) => {
                    let code = match decoded.payload {
                        ExactEvmPayload::Eip3009(_) => ExactEvmError::TransactionSimulationFailed,
                        ExactEvmPayload::Permit2(_) => ExactEvmError::Permit2SimulationFailed,
                    };
                    return Ok(Err(Rejection::new(&code)));
                }
            };
            let gas_limit = estimate
                .checked_mul(6)
                .map(|v| v / 5 + u64::from(v % 5 != 0))
                .ok_or_else(|| Fault::bare(FaultKind::Network))?;
            if gas_limit > chain.gas_cap {
                let code = match decoded.payload {
                    ExactEvmPayload::Eip3009(_) => ExactEvmError::TransactionSimulationFailed,
                    ExactEvmPayload::Permit2(_) => ExactEvmError::Permit2SimulationFailed,
                };
                return Ok(Err(
                    Rejection::new(&code).with_message("gas estimate exceeds the configured cap")
                ));
            }
            let tx = submitter
                .sign(
                    &TxRequest {
                        to: call.to,
                        data: call.data,
                        gas_limit,
                    },
                    ctx,
                )
                .await?;
            let reference =
                TxRef::new(tx.hash().to_string()).map_err(|_| Fault::bare(FaultKind::Task))?;
            let (valid_until, expiry_error) = valid_before(&decoded.payload);
            Ok(Ok(Prepared::new(
                Broadcast {
                    tx: reference,
                    payer: Some(payer.to_string()),
                },
                EvmPrepared {
                    tx,
                    valid_until,
                    expiry_error,
                },
            )))
        })
    }

    fn submit<'a>(
        &'a self,
        prepared: &'a Prepared,
        ctx: &'a SettleContext,
    ) -> BoxFuture<'a, Result<Result<(), Rejection>, Fault>> {
        Box::pin(async move {
            let Some(payload) = prepared.payload::<EvmPrepared>() else {
                return Ok(Err(unexpected("prepared payload type is not exact EVM")));
            };
            if ctx.now.as_secs() >= payload.valid_until {
                return Ok(Err(Rejection::new(&payload.expiry_error)));
            }
            let Some(submitter) = self.submitter.clone() else {
                return Err(Fault::bare(FaultKind::Task));
            };
            match submitter.send(&payload.tx, ctx).await? {
                Ok(()) => Ok(Ok(())),
                Err(rejection) => Ok(Err(unexpected(match rejection {
                    crate::provider::SendRejection::NonceTooLow => "send rejected: nonce too low",
                    crate::provider::SendRejection::ReplacementUnderpriced => {
                        "send rejected: replacement transaction underpriced"
                    }
                    crate::provider::SendRejection::InsufficientFunds => {
                        "send rejected: insufficient funds"
                    }
                    crate::provider::SendRejection::IntrinsicGasTooLow => {
                        "send rejected: intrinsic gas too low"
                    }
                    crate::provider::SendRejection::ExceedsBlockGasLimit => {
                        "send rejected: exceeds block gas limit"
                    }
                    crate::provider::SendRejection::Underpriced => "send rejected: underpriced",
                    crate::provider::SendRejection::InvalidSender => {
                        "send rejected: invalid sender"
                    }
                    crate::provider::SendRejection::UnsupportedType => {
                        "send rejected: unsupported type"
                    }
                    crate::provider::SendRejection::GasLimitReached => {
                        "send rejected: gas limit reached"
                    }
                }))),
            }
        })
    }

    fn observe<'a>(
        &'a self,
        tx: &'a TxRef,
        _ctx: &'a SettleContext,
    ) -> BoxFuture<'a, Result<Observation, Fault>> {
        Box::pin(async move {
            let hash: B256 = tx
                .as_str()
                .parse()
                .map_err(|_| Fault::bare(FaultKind::Task))?;
            let Some((_, chain)) = self.networks.iter().next() else {
                return Err(Fault::bare(FaultKind::Network));
            };
            let provider = chain.provider.clone();
            let Some(receipt) = provider.receipt(hash).await? else {
                return Ok(Observation::NotYet);
            };
            let head = provider.block_number().await?;
            if head.saturating_sub(receipt.block_number) + 1 < chain.confirmations {
                return Ok(Observation::NotYet);
            }
            if !receipt.status {
                return Ok(Observation::Failed(Rejection::new(
                    &ErrorCode::InvalidTransactionState,
                )));
            }
            let Some((target, input)) = provider.transaction_input(hash).await? else {
                return Ok(Observation::Failed(Rejection::new(
                    &ExactEvmError::TransferEventMismatch,
                )));
            };
            let Some((asset, from, to, value)) = decode_transfer_expectation(target, &input) else {
                return Ok(Observation::Failed(Rejection::new(
                    &ExactEvmError::TransferEventMismatch,
                )));
            };
            if let Some(rejection) =
                crate::settle::transfer_event_mismatch(&receipt, asset, from, to, value)
            {
                return Ok(Observation::Failed(rejection));
            }
            Ok(Observation::Confirmed { amount: None })
        })
    }
}

fn word(input: &[u8], offset: usize) -> Option<U256> {
    input
        .get(offset..offset + 32)
        .and_then(|part| <[u8; 32]>::try_from(part).ok())
        .map(U256::from_be_bytes)
}

fn address_word(input: &[u8], offset: usize) -> Option<Address> {
    input
        .get(offset + 12..offset + 32)
        .and_then(|part| <[u8; 20]>::try_from(part).ok())
        .map(Address::from)
}

fn decode_eip3009_transfer(
    asset: Address,
    input: &Bytes,
) -> Option<(Address, Address, Address, U256)> {
    let ecdsa = crate::settle::selector(
        "transferWithAuthorization(address,address,uint256,uint256,uint256,bytes32,uint8,bytes32,bytes32)",
    );
    let bytes = crate::settle::selector(
        "transferWithAuthorization(address,address,uint256,uint256,uint256,bytes32,bytes)",
    );
    if input.len() < 4 + 32 * 3
        || (input.get(..4) != Some(&ecdsa) && input.get(..4) != Some(&bytes))
    {
        return None;
    }
    Some((
        asset,
        address_word(input, 4)?,
        address_word(input, 36)?,
        word(input, 68)?,
    ))
}

fn decode_transfer_expectation(
    target: Address,
    input: &Bytes,
) -> Option<(Address, Address, Address, U256)> {
    if target != PERMIT2 && target != crate::networks::MULTICALL3 {
        return decode_eip3009_transfer(target, input);
    }
    if target == crate::networks::MULTICALL3 {
        let selector = crate::settle::selector("aggregate3((address,bool,bytes)[])");
        if input.get(..4) != Some(&selector) {
            return None;
        }
        let (calls,): (Vec<(Address, bool, Bytes)>,) =
            SolValue::abi_decode_params(input.get(4..)?).ok()?;
        for (call_to, _, data) in calls {
            if let Some(found) = decode_eip3009_transfer(call_to, &data) {
                return Some(found);
            }
        }
        return None;
    }
    let selector = crate::settle::selector(
        "settle(((address,uint256),uint256,uint256),address,(address,uint256),bytes)",
    );
    if input.get(..4) != Some(&selector) {
        return None;
    }
    type Params = (
        ((Address, U256), U256, U256),
        Address,
        (Address, U256),
        Bytes,
    );
    let ((((token, amount), _, _), owner, (to, _), _),): (Params,) =
        SolValue::abi_decode_params(input.get(4..)?).ok()?;
    Some((token, owner, to, amount))
}

//! Facilitator trait and settlement implementation.

use std::sync::Arc;

use alloy_primitives::{Address, B256, Bytes, U256};
use alloy_sol_types::SolValue;
use r402_core::BoxFuture;
use r402_core::error::{ErrorCode, Fault, FaultKind, Rejection};
use r402_core::mechanism::{FacilitatorMechanism, Verified, VerifyContext};
use r402_core::network::{Network, NetworkPattern};
use r402_core::scheme::Scheme;
use r402_core::settlement::{
    Broadcast, Observation, Prepare, Prepared, SettleContext, Settlement, SettlementKey, TxRef,
};
use r402_core::wire::{Object, PaymentRequest};

use crate::error::ExactEvmError;
use crate::networks::PERMIT2;
use crate::provider::{CallRequest, SendRejection};
use crate::submitter::{SignedTx, TxRequest};
use crate::verify::{ExactEvmFacilitator, decode_pure};
use crate::wire::ExactEvmPayload;

#[derive(Debug, thiserror::Error)]
enum SettlementFault {
    #[error("gas calculation overflow")]
    GasOverflow,
    #[error("invalid transaction reference")]
    InvalidTxReference,
    #[error("submitter has no account")]
    NoAccount,
}

struct EvmPrepared {
    tx: SignedTx,
    valid_until: u64,
    expiry_error: ExpiryError,
}

/// The deadline whose expiry binds the settlement validity window: the
/// payment's own deadline, or the extension permit's when earlier.
#[derive(Clone, Copy, Debug)]
enum ExpiryError {
    Exact(ExactEvmError),
    Eip2612(r402_extensions::eip2612_gas::Eip2612GasError),
}

impl r402_core::error::AsErrorCode for ExpiryError {
    fn error_code(&self) -> &'static str {
        match self {
            Self::Exact(error) => error.error_code(),
            Self::Eip2612(error) => error.error_code(),
        }
    }
}

type Permit2SettleParams = (
    ((Address, U256), U256, U256),
    Address,
    (Address, U256),
    Bytes,
);

fn invalid_payload() -> Rejection {
    Rejection::new(&ErrorCode::InvalidPayload)
}

fn unexpected(message: &'static str) -> Rejection {
    Rejection::new(&ErrorCode::UnexpectedSettleError).with_message(message)
}

pub(crate) fn send_rejection(rejection: SendRejection, payer: Option<&str>) -> Rejection {
    let message = match rejection {
        SendRejection::InsufficientFunds => {
            let result = Rejection::new(&ExactEvmError::FacilitatorInsufficientBalance);
            return match payer {
                Some(payer) => result.with_payer(payer),
                None => result,
            };
        }
        SendRejection::NonceTooLow => "send rejected: nonce too low",
        SendRejection::ReplacementUnderpriced => {
            "send rejected: replacement transaction underpriced"
        }
        SendRejection::IntrinsicGasTooLow => "send rejected: intrinsic gas too low",
        SendRejection::ExceedsBlockGasLimit => "send rejected: exceeds block gas limit",
        SendRejection::Underpriced => "send rejected: underpriced",
        SendRejection::InvalidSender => "send rejected: invalid sender",
        SendRejection::UnsupportedType => "send rejected: unsupported type",
        SendRejection::GasLimitReached => "send rejected: gas limit reached",
        SendRejection::Unreachable => "send rejected: endpoint unreachable",
    };
    unexpected(message)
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

fn valid_until(
    payload: &ExactEvmPayload,
    eip2612: Option<&r402_extensions::eip2612_gas::Eip2612GasSponsoringInfo>,
) -> (u64, ExpiryError) {
    let base = match payload {
        ExactEvmPayload::Eip3009(payload) => (
            payload.authorization.valid_before.saturating_to::<u64>(),
            ExpiryError::Exact(ExactEvmError::AuthorizationValidBefore),
        ),
        ExactEvmPayload::Permit2(payload) => (
            crate::permit2::valid_until(payload.permit2_authorization.deadline),
            ExpiryError::Exact(ExactEvmError::Permit2DeadlineExpired),
        ),
    };
    // The settlement transaction carries the extension permit: once its
    // deadline passes the approval no longer applies, so the permit deadline
    // binds the validity window when earlier than the payment's own.
    if let (ExactEvmPayload::Permit2(_), Some(info)) = (payload, eip2612) {
        let permit_until = crate::gas_sponsoring::permit_valid_until(info);
        if permit_until < base.0 {
            return (
                permit_until,
                ExpiryError::Eip2612(
                    r402_extensions::eip2612_gas::Eip2612GasError::DeadlineExpired,
                ),
            );
        }
    }
    base
}

impl FacilitatorMechanism for ExactEvmFacilitator {
    fn scheme(&self) -> &Scheme {
        &self.scheme
    }

    fn family(&self) -> &NetworkPattern {
        &self.family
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
        Self::verify(self, request, ctx)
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
        let eip2612 = request
            .payment_payload
            .extensions
            .as_ref()
            .and_then(r402_extensions::eip2612_gas::extract);
        Ok(r402_core::time::UnixTime::from_secs(
            valid_until(&payload, eip2612.as_ref()).0,
        ))
    }

    fn prepare<'a>(
        &'a self,
        request: &'a PaymentRequest,
        ctx: &'a SettleContext,
    ) -> BoxFuture<'a, Result<Result<Prepare, Rejection>, Fault>> {
        Box::pin(async move {
            let verified = self
                .verify_payment(request, &VerifyContext { now: ctx.now })
                .await?;
            let verification = match verified {
                Ok(verification) => verification,
                Err(rejection) => return Ok(Err(rejection)),
            };
            let chain = &self.chain;
            let provider = Arc::clone(&chain.provider);
            let submitter = Arc::clone(&self.submitter);
            let payer = verification.payer;
            let decoded = verification.decoded;
            let call = verification.settlement;
            let account = submitter
                .accounts()
                .first()
                .copied()
                .ok_or_else(|| Fault::new(FaultKind::Task, SettlementFault::NoAccount))?;
            let gas_request = CallRequest {
                from: Some(account),
                to: call.to,
                data: call.data.clone(),
            };
            let estimate_result = provider.estimate_gas(&gas_request).await?;
            let Ok(estimate) = estimate_result else {
                let code = match decoded.payload {
                    ExactEvmPayload::Eip3009(_) => ExactEvmError::TransactionSimulationFailed,
                    ExactEvmPayload::Permit2(_) => ExactEvmError::Permit2SimulationFailed,
                };
                return Ok(Err(Rejection::new(&code).with_payer(payer.to_string())));
            };
            let gas_limit = estimate
                .checked_mul(6)
                .map(|v| v / 5 + u64::from(v % 5 != 0))
                .ok_or_else(|| Fault::new(FaultKind::Network, SettlementFault::GasOverflow))?;
            if gas_limit > chain.gas_cap {
                let code = match decoded.payload {
                    ExactEvmPayload::Eip3009(_) => ExactEvmError::TransactionSimulationFailed,
                    ExactEvmPayload::Permit2(_) => ExactEvmError::Permit2SimulationFailed,
                };
                return Ok(Err(Rejection::new(&code)
                    .with_message("gas estimate exceeds the configured cap")
                    .with_payer(payer.to_string())));
            }
            let tx = submitter
                .sign(
                    &TxRequest {
                        from: None,
                        to: call.to,
                        data: call.data,
                        gas_limit,
                    },
                    ctx,
                )
                .await?;
            let reference = TxRef::new(tx.hash().to_string())
                .map_err(|_| Fault::new(FaultKind::Task, SettlementFault::InvalidTxReference))?;
            let (valid_until, expiry_error) =
                valid_until(&decoded.payload, decoded.eip2612.as_ref());
            Ok(Ok(Prepare::Transaction(Prepared::new(
                Broadcast {
                    context: None,
                    tx: reference,
                    payer: Some(payer.to_string()),
                },
                EvmPrepared {
                    tx,
                    valid_until,
                    expiry_error,
                },
            ))))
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
            let submitter = Arc::clone(&self.submitter);
            match submitter.send(&payload.tx, ctx).await? {
                Ok(()) => Ok(Ok(())),
                Err(rejection) => Ok(Err(send_rejection(
                    rejection,
                    prepared.broadcast().payer.as_deref(),
                ))),
            }
        })
    }

    fn observe<'a>(
        &'a self,
        tx: &'a Broadcast,
        _request: &'a PaymentRequest,
        _ctx: &'a SettleContext,
    ) -> BoxFuture<'a, Result<Observation, Fault>> {
        Box::pin(async move {
            let hash: B256 =
                tx.tx.as_str().parse().map_err(|_| {
                    Fault::new(FaultKind::Task, SettlementFault::InvalidTxReference)
                })?;
            let chain = &self.chain;
            let provider = Arc::clone(&chain.provider);
            let Some(receipt) = provider.receipt(hash).await? else {
                return Ok(Observation::NotYet);
            };
            let head = provider.block_number().await?;
            if head.saturating_sub(receipt.block_number) + 1 < chain.confirmations {
                return Ok(Observation::NotYet);
            }
            let input = provider.transaction_input(hash).await?;
            let decoded = input
                .as_ref()
                .and_then(|(target, input)| decode_transfer_expectation(*target, input));
            if !receipt.status {
                let rejection = Rejection::new(&ErrorCode::InvalidTransactionState);
                return Ok(Observation::Failed(match decoded {
                    Some((_, from, _, _)) => rejection.with_payer(from.to_string()),
                    None => rejection,
                }));
            }
            let Some((_, _input)) = input else {
                return Ok(Observation::Failed(Rejection::new(
                    &ExactEvmError::TransferEventMismatch,
                )));
            };
            let Some((asset, from, to, value)) = decoded else {
                return Ok(Observation::Failed(Rejection::new(
                    &ExactEvmError::TransferEventMismatch,
                )));
            };
            if let Some(rejection) =
                crate::settle::transfer_event_mismatch(&receipt, asset, from, to, value)
            {
                return Ok(Observation::Failed(rejection.with_payer(from.to_string())));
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
    if target != crate::networks::EXACT_PERMIT2_PROXY && target != crate::networks::MULTICALL3 {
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
    let settle = crate::settle::selector(
        "settle(((address,uint256),uint256,uint256),address,(address,uint256),bytes)",
    );
    if input.get(..4) == Some(&settle) {
        let (((token, amount), _, _), owner, (to, _), _): Permit2SettleParams =
            SolValue::abi_decode_params(input.get(4..)?).ok()?;
        return Some((token, owner, to, amount));
    }
    let with_permit = crate::settle::selector(crate::settle::PERMIT2_SETTLE_WITH_PERMIT_SIGNATURE);
    if input.get(..4) == Some(&with_permit) {
        type WithPermitParams = (
            (U256, U256, B256, B256, U256),
            ((Address, U256), U256, U256),
            Address,
            (Address, U256),
            Bytes,
        );
        let (_, ((token, amount), _, _), owner, (to, _), _): WithPermitParams =
            SolValue::abi_decode_params(input.get(4..)?).ok()?;
        return Some((token, owner, to, amount));
    }
    None
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use alloy_primitives::{address, b256};
    use alloy_signer::SignerSync as _;
    use alloy_signer_local::PrivateKeySigner;
    use futures_executor::block_on;
    use r402_core::time::UnixTime;
    use r402_core::wire::Message as _;
    use serde_json::json;

    use super::*;
    use crate::provider::{
        CallOutcome, FeeData, Log, Provider, Receipt, SendOutcome, SendRejection,
    };
    use crate::signature::{ClassifiedSignature, classify};
    use crate::submitter::{AccountSubmitter, FacilitatorAccount, FeePolicy};
    use crate::verify::ChainConfig;
    use crate::wire::{
        Eip3009Authorization, Eip3009Payload, Permit2Authorization, Permit2Payload, Permit2Witness,
        TokenPermissions,
    };

    const PAYER: Address = address!("f39Fd6e51aad88F6F4ce6aB8827279cffFb92266");
    const ASSET: Address = address!("036CbD53842c5426634e7929541eC2318f3dCF7e");
    const PAY_TO: Address = address!("209693Bc6afc0C5328bA36FaF03C514EF312287C");
    const SIG: &str = "0x608386f624d709dbef9605b946269f99c5e6d8b8feaa76a22159373ca33d85d956ecd7585354362f393e91d3f69ed83ffebe7c553a58e1f39ccd47d5781b145b1c";
    const WRONG_SIG: &str = "0x608386f624d709dbef9605b946269f99c5e6d8b8feaa76a22159373ca33d85da56ecd7585354362f393e91d3f69ed83ffebe7c553a58e1f39ccd47d5781b145b1c";
    const PAYER_KEY: &str = "ac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";

    struct State {
        estimate: Option<Result<u64, Bytes>>,
        send_outcome: SendOutcome,
        sent: usize,
        receipt: Option<Receipt>,
        input: Option<(Address, Bytes)>,
        head: u64,
        code_calls: usize,
        estimate_calls: usize,
    }

    impl Default for State {
        fn default() -> Self {
            Self {
                estimate: None,
                send_outcome: SendOutcome::Accepted,
                sent: 0,
                receipt: None,
                input: None,
                head: 0,
                code_calls: 0,
                estimate_calls: 0,
            }
        }
    }

    impl Clone for State {
        fn clone(&self) -> Self {
            Self {
                estimate: self.estimate.clone(),
                send_outcome: self.send_outcome,
                sent: self.sent,
                receipt: self.receipt.clone(),
                input: self.input.clone(),
                head: self.head,
                code_calls: self.code_calls,
                estimate_calls: self.estimate_calls,
            }
        }
    }

    struct TestProvider {
        state: Mutex<State>,
    }

    impl Default for TestProvider {
        fn default() -> Self {
            Self {
                state: Mutex::new(State {
                    estimate: Some(Ok(50_000)),
                    head: 20,
                    ..State::default()
                }),
            }
        }
    }

    impl Provider for TestProvider {
        fn chain_id(&self) -> BoxFuture<'_, Result<u64, Fault>> {
            Box::pin(async { Ok(1) })
        }
        fn balance(&self, _: Address) -> BoxFuture<'_, Result<U256, Fault>> {
            Box::pin(async { Ok(U256::ZERO) })
        }
        fn code(&self, address: Address) -> BoxFuture<'_, Result<Bytes, Fault>> {
            self.state.lock().unwrap().code_calls += 1;
            Box::pin(async move {
                Ok(
                    if matches!(
                        address,
                        ASSET | crate::networks::EXACT_PERMIT2_PROXY | PERMIT2
                    ) {
                        Bytes::from_static(&[1])
                    } else {
                        Bytes::new()
                    },
                )
            })
        }
        fn call<'a>(
            &'a self,
            request: &'a CallRequest,
        ) -> BoxFuture<'a, Result<CallOutcome, Fault>> {
            Box::pin(async move {
                let balance_selector = crate::settle::selector("balanceOf(address)");
                let allowance_selector = crate::settle::selector("allowance(address,address)");
                if request.data.get(..4) == Some(&balance_selector)
                    || request.data.get(..4) == Some(&allowance_selector)
                {
                    return Ok(CallOutcome::Success(Bytes::from(
                        U256::from(1_000_000_u64).to_be_bytes::<32>().to_vec(),
                    )));
                }
                let transfer_selector = crate::settle::selector(
                    "transferWithAuthorization(address,address,uint256,uint256,uint256,bytes32,uint8,bytes32,bytes32)",
                );
                if request.data.get(..4) == Some(&transfer_selector) {
                    return Ok(CallOutcome::Success(Bytes::new()));
                }
                Ok(CallOutcome::Success(Bytes::from(
                    U256::ZERO.to_be_bytes::<32>().to_vec(),
                )))
            })
        }
        fn estimate_gas<'a>(
            &'a self,
            _: &'a CallRequest,
        ) -> BoxFuture<'a, Result<Result<u64, Bytes>, Fault>> {
            Box::pin(async move {
                let mut state = self.state.lock().unwrap();
                state.estimate_calls += 1;
                Ok(state.estimate.clone().unwrap_or(Ok(50_000)))
            })
        }
        fn fees(&self) -> BoxFuture<'_, Result<FeeData, Fault>> {
            Box::pin(async {
                Ok(FeeData {
                    base_fee: Some(1),
                    priority_fee: 1,
                    gas_price: 2,
                })
            })
        }
        fn nonce(&self, _: Address, _: bool) -> BoxFuture<'_, Result<u64, Fault>> {
            Box::pin(async { Ok(0) })
        }
        fn send_raw<'a>(&'a self, _: &'a Bytes) -> BoxFuture<'a, Result<SendOutcome, Fault>> {
            Box::pin(async {
                let mut state = self.state.lock().unwrap();
                state.sent += 1;
                Ok(state.send_outcome)
            })
        }
        fn transaction_input(
            &self,
            _: B256,
        ) -> BoxFuture<'_, Result<Option<(Address, Bytes)>, Fault>> {
            Box::pin(async { Ok(self.state.lock().unwrap().input.clone()) })
        }
        fn receipt(&self, _: B256) -> BoxFuture<'_, Result<Option<Receipt>, Fault>> {
            Box::pin(async { Ok(self.state.lock().unwrap().receipt.clone()) })
        }
        fn block_number(&self) -> BoxFuture<'_, Result<u64, Fault>> {
            Box::pin(async { Ok(self.state.lock().unwrap().head) })
        }
    }

    fn authorization() -> Eip3009Authorization {
        Eip3009Authorization {
            from: PAYER,
            to: PAY_TO,
            value: U256::from(10_000),
            valid_after: U256::from(90),
            valid_before: U256::from(200),
            nonce: b256!("f3746613c2d920b5fdabc0856f2aeb2d4f88ee6037b8cc5d04a71a4462f13480"),
        }
    }

    fn request_for(payload: ExactEvmPayload, method: &str) -> PaymentRequest {
        let payload = payload.to_object();
        let requirements = json!({
            "scheme":"exact","network":"eip155:84532","amount":"10000",
            "asset":ASSET.to_string(),"payTo":PAY_TO.to_string(),"maxTimeoutSeconds":60,
            "extra":{"assetTransferMethod":method,"name":"USDC","version":"2"}
        });
        let payment_payload = json!({"x402Version":2,"accepted":requirements,"payload":payload});
        PaymentRequest::from_json(
            json!({"x402Version":2,"paymentPayload":payment_payload,"paymentRequirements":requirements})
                .to_string()
                .as_bytes(),
        )
        .unwrap()
    }

    fn eip3009_request(signature: &str) -> PaymentRequest {
        request_for(
            ExactEvmPayload::Eip3009(Eip3009Payload {
                signature: crate::wire::signature_bytes(signature).unwrap(),
                authorization: authorization(),
            }),
            "eip3009",
        )
    }

    fn permit2_request_with_deadline(signature: &str, deadline: U256) -> PaymentRequest {
        request_for(
            ExactEvmPayload::Permit2(Permit2Payload {
                signature: crate::wire::signature_bytes(signature).unwrap(),
                permit2_authorization: Permit2Authorization {
                    permitted: TokenPermissions {
                        token: ASSET,
                        amount: U256::from(10_000),
                    },
                    from: PAYER,
                    spender: crate::networks::EXACT_PERMIT2_PROXY,
                    nonce: U256::from(7),
                    deadline,
                    witness: Permit2Witness {
                        to: PAY_TO,
                        valid_after: U256::from(90),
                    },
                },
            }),
            "permit2",
        )
    }

    fn permit2_request(signature: &str) -> PaymentRequest {
        permit2_request_with_deadline(signature, U256::from(200))
    }

    fn signed_permit2_request() -> PaymentRequest {
        let authorization = Permit2Authorization {
            permitted: TokenPermissions {
                token: ASSET,
                amount: U256::from(10_000),
            },
            from: PAYER,
            spender: crate::networks::EXACT_PERMIT2_PROXY,
            nonce: U256::from(7),
            deadline: U256::from(200),
            witness: Permit2Witness {
                to: PAY_TO,
                valid_after: U256::from(90),
            },
        };
        let typed = crate::eip712::TypedData::permit2(84532, &authorization);
        let key = alloy_primitives::hex::decode_to_array::<_, 32>(PAYER_KEY).unwrap();
        let signer = PrivateKeySigner::from_slice(&key).unwrap();
        let signature = signer.sign_hash_sync(&typed.signing_hash()).unwrap();
        request_for(
            ExactEvmPayload::Permit2(Permit2Payload {
                signature: Bytes::copy_from_slice(&signature.as_bytes()),
                permit2_authorization: authorization,
            }),
            "permit2",
        )
    }

    fn request() -> PaymentRequest {
        eip3009_request(SIG)
    }

    fn make_facilitator(provider: Arc<TestProvider>) -> ExactEvmFacilitator {
        let mut key = [0_u8; 32];
        key[31] = 1;
        let submitter = AccountSubmitter::new(
            vec![FacilitatorAccount::from_bytes(key).unwrap()],
            provider.clone(),
            FeePolicy {
                max_fee_per_gas: 1_000,
                max_priority_fee_per_gas: 100,
                legacy: false,
            },
            &"eip155:84532".parse().unwrap(),
        )
        .unwrap();
        ExactEvmFacilitator::new(
            "eip155:84532".parse().unwrap(),
            ChainConfig {
                provider,
                confirmations: 2,
                legacy: false,
                max_fee_per_gas: 1_000,
                max_priority_fee_per_gas: 100,
                gas_cap: 100_000,
            },
            Arc::new(submitter),
        )
        .unwrap()
    }

    #[derive(Default)]
    struct CountingSubmitter {
        signs: Mutex<usize>,
    }

    impl crate::submitter::Submitter for CountingSubmitter {
        fn accounts(&self) -> Vec<Address> {
            vec![address!("70997970C51812dc3A010C7d01b50e0d17dc79C8")]
        }

        fn chain_id(&self) -> u64 {
            84532
        }

        fn sign<'a>(
            &'a self,
            _: &'a TxRequest,
            _: &'a SettleContext,
        ) -> BoxFuture<'a, Result<SignedTx, Fault>> {
            *self.signs.lock().unwrap() += 1;
            Box::pin(async { Err(Fault::bare(FaultKind::Task)) })
        }

        fn send<'a>(
            &'a self,
            _: &'a SignedTx,
            _: &'a SettleContext,
        ) -> BoxFuture<'a, Result<Result<(), crate::provider::SendRejection>, Fault>> {
            Box::pin(async { Err(Fault::bare(FaultKind::Task)) })
        }
    }

    fn make_counting_facilitator(
        provider: Arc<TestProvider>,
        submitter: Arc<CountingSubmitter>,
    ) -> ExactEvmFacilitator {
        ExactEvmFacilitator::new(
            "eip155:84532".parse().unwrap(),
            ChainConfig {
                provider,
                confirmations: 2,
                legacy: false,
                max_fee_per_gas: 1_000,
                max_priority_fee_per_gas: 100,
                gas_cap: 100_000,
            },
            submitter,
        )
        .unwrap()
    }

    fn ctx(now: u64) -> SettleContext {
        SettleContext {
            now: UnixTime::from_secs(now),
            deadline: UnixTime::from_secs(now + 20),
        }
    }

    fn into_prepared(prepare: Prepare) -> Prepared {
        let Prepare::Transaction(prepared) = prepare else {
            panic!("exact EVM always prepares a transaction")
        };
        prepared
    }

    #[test]
    fn prepare_reverifies_signatures_for_both_methods() {
        for (request, expected) in [
            (eip3009_request(WRONG_SIG), ExactEvmError::PayloadSignature),
            (
                permit2_request(WRONG_SIG),
                ExactEvmError::InvalidPermit2Signature,
            ),
        ] {
            let provider = Arc::new(TestProvider::default());
            let submitter = Arc::new(CountingSubmitter::default());
            let facilitator =
                make_counting_facilitator(Arc::clone(&provider), Arc::clone(&submitter));
            let rejection = block_on(facilitator.prepare(&request, &ctx(100)))
                .unwrap()
                .unwrap_err();
            assert!(rejection.is(&expected));
            assert_eq!(rejection.payer(), Some(PAYER.to_string().as_str()));
            let state = provider.state.lock().unwrap();
            assert_eq!(state.estimate_calls, 0);
            assert_eq!(state.sent, 0);
            drop(state);
            assert_eq!(*submitter.signs.lock().unwrap(), 0);
        }
    }

    #[test]
    fn prepare_rejections_carry_payer_and_gas_cap_message() {
        let provider = Arc::new(TestProvider::default());
        provider.state.lock().unwrap().estimate = Some(Err(Bytes::new()));
        let facilitator = make_facilitator(provider);
        let rejection = block_on(facilitator.prepare(&request(), &ctx(100)))
            .unwrap()
            .unwrap_err();
        assert!(rejection.is(&ExactEvmError::TransactionSimulationFailed));
        assert_eq!(rejection.payer(), Some(PAYER.to_string().as_str()));

        let provider = Arc::new(TestProvider::default());
        provider.state.lock().unwrap().estimate = Some(Ok(100_000));
        let facilitator = make_facilitator(provider);
        let rejection = block_on(facilitator.prepare(&request(), &ctx(100)))
            .unwrap()
            .unwrap_err();
        assert!(rejection.is(&ExactEvmError::TransactionSimulationFailed));
        assert_eq!(rejection.payer(), Some(PAYER.to_string().as_str()));
        assert_eq!(
            rejection.message(),
            Some("gas estimate exceeds the configured cap")
        );
    }

    #[test]
    fn submit_rejects_wrong_payload_and_expired_payment_without_sending() {
        let provider = Arc::new(TestProvider::default());
        let facilitator = make_facilitator(Arc::clone(&provider));
        let prepared = into_prepared(
            block_on(facilitator.prepare(&request(), &ctx(100)))
                .unwrap()
                .unwrap(),
        );
        let rejection = block_on(facilitator.submit(&prepared, &ctx(200)))
            .unwrap()
            .unwrap_err();
        assert!(rejection.is(&ExactEvmError::AuthorizationValidBefore));
        assert_eq!(provider.state.lock().unwrap().sent, 0);

        let wrong = Prepared::new(
            prepared.broadcast().clone(),
            String::from("not an EVM transaction"),
        );
        let rejection = block_on(facilitator.submit(&wrong, &ctx(100)))
            .unwrap()
            .unwrap_err();
        assert!(rejection.is(&ErrorCode::UnexpectedSettleError));
    }

    /// req: SCHEME-EXACT-EVM-040
    #[test]
    fn permit2_submit_honours_the_inclusive_deadline() {
        let provider = Arc::new(TestProvider::default());
        let facilitator = make_facilitator(Arc::clone(&provider));
        let prepared = into_prepared(
            block_on(facilitator.prepare(&signed_permit2_request(), &ctx(100)))
                .unwrap()
                .unwrap(),
        );
        assert!(
            block_on(facilitator.submit(&prepared, &ctx(200)))
                .unwrap()
                .is_ok(),
            "the deadline itself is valid"
        );
        assert_eq!(provider.state.lock().unwrap().sent, 1);
        let rejection = block_on(facilitator.submit(&prepared, &ctx(201)))
            .unwrap()
            .unwrap_err();
        assert!(rejection.is(&ExactEvmError::Permit2DeadlineExpired));
        assert_eq!(provider.state.lock().unwrap().sent, 1);
    }

    /// req: CORE-145
    #[test]
    fn insufficient_funds_send_rejection_is_facilitator_balance_for_both_methods() {
        for request in [request(), signed_permit2_request()] {
            let provider = Arc::new(TestProvider::default());
            provider.state.lock().unwrap().send_outcome =
                SendOutcome::Rejected(SendRejection::InsufficientFunds);
            let facilitator = make_facilitator(Arc::clone(&provider));
            let prepared = into_prepared(
                block_on(facilitator.prepare(&request, &ctx(100)))
                    .unwrap()
                    .unwrap(),
            );
            let rejection = block_on(facilitator.submit(&prepared, &ctx(100)))
                .unwrap()
                .unwrap_err();
            assert!(rejection.is(&ExactEvmError::FacilitatorInsufficientBalance));
            assert_eq!(rejection.payer(), Some(PAYER.to_string().as_str()));
            assert_eq!(rejection.message(), None);
            assert_eq!(provider.state.lock().unwrap().sent, 1);
        }
    }

    fn transfer_input() -> Bytes {
        let ClassifiedSignature::Ecdsa(signature) =
            classify(&crate::wire::signature_bytes(SIG).unwrap()).unwrap()
        else {
            panic!("test signature must be ECDSA")
        };
        crate::settle::transfer_with_authorization_ecdsa(&authorization(), &signature)
    }

    fn observe_with(
        receipt: Option<Receipt>,
        input: Option<Bytes>,
        head: u64,
    ) -> (Observation, Arc<TestProvider>) {
        let provider = Arc::new(TestProvider::default());
        {
            let mut state = provider.state.lock().unwrap();
            state.receipt = receipt;
            state.input = input.map(|input| (ASSET, input));
            state.head = head;
        }
        let facilitator = make_facilitator(Arc::clone(&provider));
        let tx = TxRef::new(B256::ZERO.to_string()).unwrap();
        (
            block_on(facilitator.observe(
                &Broadcast {
                    tx: tx.clone(),
                    context: None,
                    payer: None,
                },
                &request(),
                &ctx(100),
            ))
            .unwrap(),
            provider,
        )
    }

    #[test]
    fn observe_unknown_pending_revert_missing_log_and_success() {
        assert_eq!(observe_with(None, None, 20).0, Observation::NotYet);
        let receipt = Receipt {
            status: true,
            from: PAYER,
            to: Some(ASSET),
            block_number: 20,
            logs: vec![],
        };
        assert_eq!(
            observe_with(Some(receipt.clone()), Some(transfer_input()), 20).0,
            Observation::NotYet
        );
        let mut failed = receipt.clone();
        failed.status = false;
        let observation = observe_with(Some(failed), Some(transfer_input()), 21).0;
        let Observation::Failed(rejection) = observation else {
            panic!("status zero must fail")
        };
        assert!(rejection.is(&ErrorCode::InvalidTransactionState));
        assert_eq!(rejection.payer(), Some(PAYER.to_string().as_str()));

        let observation = observe_with(Some(receipt.clone()), Some(transfer_input()), 21).0;
        let Observation::Failed(rejection) = observation else {
            panic!("missing transfer log must fail")
        };
        assert!(rejection.is(&ExactEvmError::TransferEventMismatch));
        assert_eq!(rejection.payer(), Some(PAYER.to_string().as_str()));

        let topic = |address: Address| {
            let mut word = [0_u8; 32];
            word[12..].copy_from_slice(address.as_slice());
            B256::from(word)
        };
        let mut success = receipt;
        success.logs = vec![Log {
            address: ASSET,
            topics: vec![
                alloy_primitives::keccak256("Transfer(address,address,uint256)".as_bytes()),
                topic(PAYER),
                topic(PAY_TO),
            ],
            data: Bytes::from(U256::from(10_000_u64).to_be_bytes::<32>().to_vec()),
        }];
        assert_eq!(
            observe_with(Some(success), Some(transfer_input()), 21).0,
            Observation::Confirmed { amount: None }
        );
    }

    #[test]
    fn observe_unknown_calldata_shape_and_reorg_are_safe() {
        let receipt = Receipt {
            status: true,
            from: PAYER,
            to: Some(ASSET),
            block_number: 10,
            logs: vec![],
        };
        let observation = observe_with(
            Some(receipt.clone()),
            Some(Bytes::from_static(&[1, 2, 3])),
            20,
        )
        .0;
        assert!(matches!(observation, Observation::Failed(_)));

        let provider = Arc::new(TestProvider::default());
        provider.state.lock().unwrap().receipt = Some(receipt);
        let facilitator = make_facilitator(Arc::clone(&provider));
        let tx = TxRef::new(B256::ZERO.to_string()).unwrap();
        assert!(matches!(
            block_on(facilitator.observe(
                &Broadcast {
                    tx: tx.clone(),
                    context: None,
                    payer: None
                },
                &request(),
                &ctx(100)
            ))
            .unwrap(),
            Observation::Failed(_)
        ));
        provider.state.lock().unwrap().receipt = None;
        assert_eq!(
            block_on(facilitator.observe(
                &Broadcast {
                    tx: tx.clone(),
                    context: None,
                    payer: None
                },
                &request(),
                &ctx(100)
            ))
            .unwrap(),
            Observation::NotYet
        );
    }

    #[test]
    fn counterfactual_multicall_shape_decodes_to_transfer_expectation() {
        let inner = crate::settle::transfer_with_authorization_bytes(
            &authorization(),
            Bytes::from_static(&[7; 65]),
        );
        let data = crate::settle::counterfactual_transfer(
            ASSET,
            Address::ZERO,
            Bytes::from_static(&[1]),
            &authorization(),
            Bytes::from_static(&[7; 65]),
        );
        assert!(inner.len() > 4);
        assert_eq!(
            decode_transfer_expectation(crate::networks::MULTICALL3, &data),
            Some((ASSET, PAYER, PAY_TO, U256::from(10_000)))
        );
    }

    #[test]
    fn construction_rejects_submitter_chain_mismatch_and_wrong_verify_network() {
        let mut key = [0_u8; 32];
        key[31] = 1;
        let provider = Arc::new(TestProvider::default());
        let wrong_submitter = AccountSubmitter::new(
            vec![FacilitatorAccount::from_bytes(key).unwrap()],
            provider.clone(),
            FeePolicy {
                max_fee_per_gas: 1_000,
                max_priority_fee_per_gas: 100,
                legacy: false,
            },
            &"eip155:1".parse().unwrap(),
        )
        .unwrap();
        assert!(
            ExactEvmFacilitator::new(
                "eip155:84532".parse().unwrap(),
                ChainConfig {
                    provider: provider.clone(),
                    confirmations: 2,
                    legacy: false,
                    max_fee_per_gas: 1_000,
                    max_priority_fee_per_gas: 100,
                    gas_cap: 100_000,
                },
                Arc::new(wrong_submitter),
            )
            .is_err()
        );

        let facilitator = make_facilitator(provider);
        let mut request = request();
        request.payment_requirements.network = "eip155:1".parse().unwrap();
        request.payment_payload.accepted.network = "eip155:1".parse().unwrap();
        let verified = block_on(facilitator.verify(
            &request,
            &VerifyContext {
                now: UnixTime::from_secs(100),
            },
        ))
        .unwrap();
        let Err(rejection) = verified else {
            panic!("foreign network must be rejected")
        };
        assert!(rejection.is(&ErrorCode::InvalidNetwork));
    }

    #[test]
    fn prepare_reuses_verification_artifacts_without_second_payer_code_read() {
        let provider = Arc::new(TestProvider::default());
        let facilitator = make_facilitator(Arc::clone(&provider));
        assert!(
            block_on(facilitator.prepare(&request(), &ctx(100)))
                .unwrap()
                .is_ok()
        );
        assert_eq!(provider.state.lock().unwrap().code_calls, 2);
    }

    #[test]
    fn valid_until_is_the_first_invalid_instant_for_exact_payloads() {
        let provider = Arc::new(TestProvider::default());
        let facilitator = make_facilitator(provider);
        assert_eq!(
            facilitator.valid_until(&request()).unwrap(),
            UnixTime::from_secs(200),
            "exclusive EIP-3009 validBefore is already the first invalid instant"
        );
        for (deadline, expected) in [
            (U256::from(200), 201),
            (U256::from(u64::MAX), u64::MAX),
            (U256::MAX, u64::MAX),
        ] {
            let request = permit2_request_with_deadline(SIG, deadline);
            assert_eq!(
                facilitator.valid_until(&request).unwrap(),
                UnixTime::from_secs(expected),
                "inclusive Permit2 deadline retains the final valid second"
            );
        }
    }

    /// An earlier extension permit deadline binds the validity window; a
    /// later one does not. The permit deadline is inclusive on chain, so
    /// the first invalid instant is one second after it.
    #[test]
    fn valid_until_follows_an_earlier_extension_permit_deadline() {
        let provider = Arc::new(TestProvider::default());
        let facilitator = make_facilitator(provider);
        let extensions = |deadline: u64| {
            let info = serde_json::json!({
                "from": PAYER.to_string(),
                "asset": ASSET.to_string(),
                "spender": PERMIT2.to_string(),
                "amount": "10000",
                "nonce": "0",
                "deadline": deadline.to_string(),
                "signature": format!("0x{}", "aa".repeat(65)),
                "version": "1"
            });
            let mut entry = serde_json::Map::new();
            entry.insert("info".to_owned(), info);
            let mut outer = serde_json::Map::new();
            outer.insert(
                "eip2612GasSponsoring".to_owned(),
                serde_json::Value::Object(entry),
            );
            r402_core::wire::Extensions(outer)
        };
        let mut earlier = permit2_request_with_deadline(SIG, U256::from(200));
        earlier.payment_payload.extensions = Some(extensions(150));
        assert_eq!(
            facilitator.valid_until(&earlier).unwrap(),
            UnixTime::from_secs(151),
            "the inclusive permit deadline 150 first becomes invalid at 151"
        );
        let mut later = permit2_request_with_deadline(SIG, U256::from(200));
        later.payment_payload.extensions = Some(extensions(250));
        assert_eq!(
            facilitator.valid_until(&later).unwrap(),
            UnixTime::from_secs(201)
        );
    }

    #[test]
    fn settlement_key_uses_permit2_as_permit2_replay_domain() {
        use crate::wire::{Permit2Authorization, Permit2Payload, Permit2Witness, TokenPermissions};
        let payload = ExactEvmPayload::Permit2(Permit2Payload {
            signature: Bytes::from_static(&[0x11; 65]),
            permit2_authorization: Permit2Authorization {
                permitted: TokenPermissions {
                    token: ASSET,
                    amount: U256::from(10_000),
                },
                from: PAYER,
                spender: crate::networks::EXACT_PERMIT2_PROXY,
                nonce: U256::from(7),
                deadline: U256::from(200),
                witness: Permit2Witness {
                    to: PAY_TO,
                    valid_after: U256::from(90),
                },
            },
        })
        .to_object();
        let requirements = json!({
            "scheme":"exact","network":"eip155:84532","amount":"10000",
            "asset":ASSET.to_string(),"payTo":PAY_TO.to_string(),"maxTimeoutSeconds":60,
            "extra":{"assetTransferMethod":"permit2","name":"USDC","version":"2"}
        });
        let payment_payload = json!({"x402Version":2,"accepted":requirements,"payload":payload});
        let request = PaymentRequest::from_json(
            json!({"x402Version":2,"paymentPayload":payment_payload,"paymentRequirements":requirements})
                .to_string()
                .as_bytes(),
        )
        .unwrap();
        let provider = Arc::new(TestProvider::default());
        let facilitator = make_facilitator(provider);
        let key = facilitator.key(&request).unwrap();
        assert!(
            key.as_str()
                .contains(&PERMIT2.to_string().to_ascii_lowercase())
        );
        assert!(key.as_str().ends_with(":permit2"));
        assert_eq!(
            facilitator.valid_until(&request).unwrap(),
            UnixTime::from_secs(201)
        );
    }
    mod proptest_decode {
        use proptest::prelude::*;

        use super::*;

        proptest! {
            /// Arbitrary calldata never panics the expectation decoder.
            #[test]
            fn decode_never_panics(data in proptest::collection::vec(proptest::num::u8::ANY, 0..600)) {
                let _ = decode_transfer_expectation(
                    crate::networks::EXACT_PERMIT2_PROXY,
                    &Bytes::from(data),
                );
            }

            /// A settleWithPermit encoding round-trips through the decoder.
            #[test]
            fn settle_with_permit_round_trips(
                token_byte in proptest::num::u8::ANY,
                payer_byte in proptest::num::u8::ANY,
                amount in proptest::num::u64::ANY,
                nonce in proptest::num::u64::ANY,
            ) {
                let token = Address::from([token_byte; 20]);
                let payer = Address::from([payer_byte; 20]);
                let to = Address::from([9_u8; 20]);
                let authorization = Permit2Authorization {
                    permitted: TokenPermissions {
                        token,
                        amount: U256::from(amount),
                    },
                    from: payer,
                    spender: crate::networks::EXACT_PERMIT2_PROXY,
                    nonce: U256::from(nonce),
                    deadline: U256::from(1000_u64),
                    witness: Permit2Witness {
                        to,
                        valid_after: U256::from(10_u64),
                    },
                };
                let permit = crate::gas_sponsoring::Eip2612Permit {
                    value: U256::from(amount),
                    deadline: U256::from(1000_u64),
                    r: B256::from([1_u8; 32]),
                    s: B256::from([2_u8; 32]),
                    v: 27,
                };
                let data = crate::settle::permit2_settle_with_permit(
                    permit,
                    &authorization,
                    Bytes::from(vec![3_u8; 65]),
                );
                let decoded = decode_transfer_expectation(
                    crate::networks::EXACT_PERMIT2_PROXY,
                    &data,
                )
                .expect("self-encoded calldata decodes");
                prop_assert_eq!(decoded, (token, payer, to, U256::from(amount)));
            }
        }
    }
}

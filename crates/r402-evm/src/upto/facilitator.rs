//! Upto facilitator trait and settlement implementation.

use std::sync::Arc;

use alloy_primitives::{Address, B256, Bytes, U256};
use r402_core::BoxFuture;
use r402_core::amount::Amount;
use r402_core::error::{ErrorCode, Fault, FaultKind, Rejection};
use r402_core::mechanism::{FacilitatorMechanism, Verified, VerifyContext};
use r402_core::network::{Network, NetworkPattern};
use r402_core::scheme::Scheme;
use r402_core::settlement::{
    Broadcast, Observation, Prepare, Prepared, SettleContext, Settlement, SettlementKey, TxRef,
};
use r402_core::wire::{Object, PaymentRequest};
use serde_json::Value;

use crate::error::{ExactEvmError, UptoEvmError};
use crate::networks::PERMIT2;
use crate::provider::{CallRequest, SendRejection};
use crate::submitter::{SignedTx, TxRequest};
use crate::upto::settle::{
    decode_upto_eip3009_expectation, decode_upto_transfer_expectation, eip3009_settlement_proven,
    proven_settled_amount,
};
use crate::upto::verify::{UptoEvmFacilitator, UptoVerifyPhase, decode_pure};
use crate::wire::UptoEvmPayload;

#[derive(Debug, thiserror::Error)]
enum SettlementFault {
    #[error("gas calculation overflow")]
    GasOverflow,
    #[error("invalid transaction reference")]
    InvalidTxReference,
    #[error("settled amount does not fit the wire amount type")]
    InvalidAmount,
}

struct UptoPrepared {
    tx: SignedTx,
    /// The first instant at which the payment can no longer land.
    valid_until: u64,
    expiry_error: ExpiryError,
}

/// The deadline whose expiry binds the settlement validity window: the
/// payment's own deadline, or the extension permit's when earlier.
#[derive(Clone, Copy, Debug)]
enum ExpiryError {
    AuthorizationValidBefore,
    Permit2DeadlineExpired,
    Eip2612DeadlineExpired,
}

impl r402_core::error::AsErrorCode for ExpiryError {
    fn error_code(&self) -> &'static str {
        match self {
            Self::AuthorizationValidBefore => ExactEvmError::AuthorizationValidBefore.as_str(),
            Self::Permit2DeadlineExpired => ExactEvmError::Permit2DeadlineExpired.as_str(),
            Self::Eip2612DeadlineExpired => {
                r402_extensions::eip2612_gas::Eip2612GasError::DeadlineExpired.as_str()
            }
        }
    }
}

fn unexpected(message: &'static str) -> Rejection {
    Rejection::new(&ErrorCode::UnexpectedSettleError).with_message(message)
}

fn send_rejection(rejection: SendRejection, payer: Option<&str>) -> Rejection {
    let result = match rejection {
        SendRejection::InsufficientFunds => Rejection::new(&UptoEvmError::TransactionFailed)
            .with_message("send rejected: facilitator cannot pay gas"),
        SendRejection::NonceTooLow => unexpected("send rejected: nonce too low"),
        SendRejection::ReplacementUnderpriced => {
            unexpected("send rejected: replacement transaction underpriced")
        }
        SendRejection::IntrinsicGasTooLow => unexpected("send rejected: intrinsic gas too low"),
        SendRejection::ExceedsBlockGasLimit => unexpected("send rejected: exceeds block gas limit"),
        SendRejection::Underpriced => unexpected("send rejected: underpriced"),
        SendRejection::InvalidSender => unexpected("send rejected: invalid sender"),
        SendRejection::UnsupportedType => unexpected("send rejected: unsupported type"),
        SendRejection::GasLimitReached => unexpected("send rejected: gas limit reached"),
        SendRejection::Unreachable => unexpected("send rejected: endpoint unreachable"),
    };
    match payer {
        Some(payer) => result.with_payer(payer),
        None => result,
    }
}

fn invalid_payload() -> Rejection {
    Rejection::new(&ErrorCode::InvalidPayload)
}

fn payload_parts(request: &PaymentRequest) -> Result<(u64, UptoEvmPayload, Address), Rejection> {
    let network = &request.payment_requirements.network;
    let chain_id = crate::networks::chain_id(network).ok_or_else(invalid_payload)?;
    let decoded = decode_pure(request, chain_id)?;
    let payer = decoded.payload.payer();
    Ok((chain_id, decoded.payload, payer))
}

fn hex_address(address: Address) -> String {
    address.to_string().to_ascii_lowercase()
}

/// The first instant at which the payment can no longer land on chain:
/// `deadline + 1` for the inclusive Permit2 deadline, `validBefore` itself
/// for the exclusive ERC-3009 bound.
fn first_invalid_instant(
    payload: &UptoEvmPayload,
    eip2612: Option<&r402_extensions::eip2612_gas::Eip2612GasSponsoringInfo>,
) -> (u64, ExpiryError) {
    let base = match payload {
        UptoEvmPayload::Permit2(payload) => (
            crate::permit2::valid_until(payload.permit2_authorization.deadline),
            ExpiryError::Permit2DeadlineExpired,
        ),
        UptoEvmPayload::Eip3009(payload) => (
            payload.authorization.valid_before.saturating_to::<u64>(),
            ExpiryError::AuthorizationValidBefore,
        ),
    };
    // The settlement transaction carries the extension permit: once its
    // deadline passes the approval no longer applies, so the permit deadline
    // binds the validity window when earlier than the payment's own.
    if let (UptoEvmPayload::Permit2(_), Some(info)) = (payload, eip2612) {
        let permit_until = crate::gas_sponsoring::permit_valid_until(info);
        if permit_until < base.0 {
            return (permit_until, ExpiryError::Eip2612DeadlineExpired);
        }
    }
    base
}

/// The facilitator account the method binds as settler.
const fn bound_facilitator(payload: &UptoEvmPayload, declared: Address) -> Address {
    match payload {
        UptoEvmPayload::Permit2(payload) => payload.permit2_authorization.witness.facilitator,
        UptoEvmPayload::Eip3009(_) => declared,
    }
}

/// The settlement expectation of one mined upto transaction, keyed by the
/// canonical proxy it calls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UptoExpectation {
    Permit2(crate::upto::settle::UptoTransferExpectation),
    Eip3009(crate::upto::settle::UptoEip3009Expectation),
}

impl UptoExpectation {
    fn decode(target: Address, input: &Bytes) -> Option<Self> {
        decode_upto_transfer_expectation(target, input)
            .map(Self::Permit2)
            .or_else(|| decode_upto_eip3009_expectation(target, input).map(Self::Eip3009))
    }

    const fn payer(&self) -> Address {
        match self {
            Self::Permit2(expectation) => expectation.payer,
            Self::Eip3009(expectation) => expectation.payer,
        }
    }

    /// The amount the receipt proves, if and only if it exactly matches the
    /// method's receipt-proof ruling.
    fn proven_amount(&self, receipt: &crate::provider::Receipt) -> Option<U256> {
        match self {
            Self::Permit2(expectation) => proven_settled_amount(receipt, expectation)
                .filter(|value| *value == expectation.amount),
            Self::Eip3009(expectation) => {
                eip3009_settlement_proven(receipt, expectation).then_some(expectation.amount)
            }
        }
    }
}

fn upto_kind_extra(account: Address) -> Object {
    Object::from_iter([
        (
            "assetTransferMethod".to_owned(),
            Value::String("permit2".to_owned()),
        ),
        (
            "facilitatorAddress".to_owned(),
            Value::String(account.to_string()),
        ),
    ])
}

impl FacilitatorMechanism for UptoEvmFacilitator {
    fn scheme(&self) -> &Scheme {
        &self.scheme
    }

    fn family(&self) -> &NetworkPattern {
        &self.family
    }

    fn kind_extra(&self, _network: &Network) -> Option<Object> {
        self.submitter
            .accounts()
            .first()
            .copied()
            .map(upto_kind_extra)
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

impl Settlement for UptoEvmFacilitator {
    fn key(&self, request: &PaymentRequest) -> Result<SettlementKey, Rejection> {
        let (chain_id, payload, payer) = payload_parts(request)?;
        let key = match &payload {
            UptoEvmPayload::Permit2(payload) => format!(
                "upto-evm-permit2:{chain_id}:{}:{}:{}",
                PERMIT2.to_string().to_ascii_lowercase(),
                hex_address(payer),
                payload.permit2_authorization.nonce
            ),
            UptoEvmPayload::Eip3009(payload) => format!(
                "upto-evm-eip3009:{chain_id}:{}:{}:{:#x}",
                hex_address(crate::wire::requirements_address(
                    &request.payment_requirements.asset
                )?),
                hex_address(payer),
                payload.authorization.nonce
            ),
        };
        Ok(SettlementKey::new(key))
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
            first_invalid_instant(&payload, eip2612.as_ref()).0,
        ))
    }

    fn prepare<'a>(
        &'a self,
        request: &'a PaymentRequest,
        ctx: &'a SettleContext,
    ) -> BoxFuture<'a, Result<Result<Prepare, Rejection>, Fault>> {
        Box::pin(async move {
            let verified = self
                .verify_payment(
                    request,
                    &VerifyContext { now: ctx.now },
                    UptoVerifyPhase::Settle,
                )
                .await?;
            let verification = match verified {
                Ok(verification) => verification,
                Err(rejection) => return Ok(Err(rejection)),
            };
            let payer = verification.payer;
            if verification.decoded.amount == U256::ZERO {
                return Ok(Ok(Prepare::NoCharge {
                    payer: Some(payer.to_string()),
                }));
            }
            let chain = &self.chain;
            let provider = Arc::clone(&chain.provider);
            let submitter = Arc::clone(&self.submitter);
            let facilitator = bound_facilitator(
                &verification.decoded.payload,
                verification.decoded.facilitator,
            );
            let call = verification.settlement;
            let gas_request = CallRequest {
                from: Some(facilitator),
                to: call.to,
                data: call.data.clone(),
            };
            let estimate_result = provider.estimate_gas(&gas_request).await?;
            let Ok(estimate) = estimate_result else {
                return Ok(Err(Rejection::new(&ExactEvmError::Permit2SimulationFailed)
                    .with_payer(payer.to_string())));
            };
            let gas_limit = estimate
                .checked_mul(6)
                .map(|v| v / 5 + u64::from(v % 5 != 0))
                .ok_or_else(|| Fault::new(FaultKind::Network, SettlementFault::GasOverflow))?;
            if gas_limit > chain.gas_cap {
                return Ok(Err(Rejection::new(&ExactEvmError::Permit2SimulationFailed)
                    .with_message("gas estimate exceeds the configured cap")
                    .with_payer(payer.to_string())));
            }
            let tx = submitter
                .sign(
                    &TxRequest {
                        from: Some(facilitator),
                        to: call.to,
                        data: call.data,
                        gas_limit,
                    },
                    ctx,
                )
                .await?;
            let reference = TxRef::new(tx.hash().to_string())
                .map_err(|_| Fault::new(FaultKind::Task, SettlementFault::InvalidTxReference))?;
            let (valid_until, expiry_error) = first_invalid_instant(
                &verification.decoded.payload,
                verification.decoded.eip2612.as_ref(),
            );
            Ok(Ok(Prepare::Transaction(Prepared::new(
                Broadcast {
                    context: None,
                    tx: reference,
                    payer: Some(payer.to_string()),
                },
                UptoPrepared {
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
            let Some(payload) = prepared.payload::<UptoPrepared>() else {
                return Ok(Err(unexpected("prepared payload type is not upto EVM")));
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
            let rejection = |payer: Option<Address>| {
                let base = Rejection::new(&ErrorCode::InvalidTransactionState);
                match payer {
                    Some(payer) => base.with_payer(payer.to_string()),
                    None => base,
                }
            };
            // The method is identified by the proxy the transaction calls:
            // the targets are distinct canonical singletons.
            let decoded = input
                .as_ref()
                .and_then(|(target, input)| UptoExpectation::decode(*target, input));
            let payer = decoded.as_ref().map(UptoExpectation::payer);
            if !receipt.status {
                return Ok(Observation::Failed(rejection(payer)));
            }
            let Some(expectation) = decoded else {
                return Ok(Observation::Failed(rejection(None)));
            };
            let Some(value) = expectation.proven_amount(&receipt) else {
                return Ok(Observation::Failed(rejection(Some(expectation.payer()))));
            };
            let amount = value
                .to_string()
                .parse::<Amount>()
                .map_err(|_| Fault::new(FaultKind::Task, SettlementFault::InvalidAmount))?;
            Ok(Observation::Confirmed {
                amount: Some(amount),
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use alloy_primitives::{Bytes, U256};
    use futures_executor::block_on;

    use super::*;
    use crate::provider::SendOutcome;
    use crate::upto::testutil::{
        ASSET, FACILITATOR, NOW, OTHER_ACCOUNT, PAY_TO, PAYER, TestProvider, make_facilitator,
        payload, receipt, request, settle_ctx, settle_request, settled_log, transfer_log,
        upto_input, verify_ctx,
    };

    fn prepare_outcome(
        facilitator: &UptoEvmFacilitator,
        request: &PaymentRequest,
        now: u64,
    ) -> Result<Prepare, Rejection> {
        block_on(facilitator.prepare(request, &settle_ctx(now))).unwrap()
    }

    /// req: SCHEME-UPTO-EVM-110, SCHEME-UPTO-EVM-112
    #[test]
    fn kind_extra_key_and_valid_until_are_deterministic() {
        let provider = Arc::new(TestProvider::default());
        let (facilitator, _) = make_facilitator(provider);
        let network: Network = "eip155:84532".parse().unwrap();
        let extra = facilitator.kind_extra(&network).unwrap();
        assert_eq!(
            extra.get("facilitatorAddress").and_then(Value::as_str),
            Some(FACILITATOR.to_string().as_str())
        );
        assert_eq!(
            extra.get("assetTransferMethod").and_then(Value::as_str),
            Some("permit2")
        );
        assert_eq!(
            facilitator.signers(),
            vec![FACILITATOR.to_string(), OTHER_ACCOUNT.to_string(),]
        );

        let request = request(payload());
        assert_eq!(
            facilitator.key(&request).unwrap().as_str(),
            format!(
                "upto-evm-permit2:84532:{}:{}:7",
                PERMIT2.to_string().to_ascii_lowercase(),
                PAYER.to_string().to_ascii_lowercase()
            )
        );
        assert_eq!(facilitator.valid_until(&request).unwrap().as_secs(), 201);
    }

    /// The settlement transaction carries the extension permit, so an
    /// earlier permit deadline binds the validity window; a later one does
    /// not. The permit deadline is inclusive on chain, so the first invalid
    /// instant is one second after it.
    #[test]
    fn valid_until_follows_an_earlier_extension_permit_deadline() {
        let provider = Arc::new(TestProvider::default());
        let (facilitator, _) = make_facilitator(provider);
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
            outer.insert("eip2612GasSponsoring".to_owned(), Value::Object(entry));
            r402_core::wire::Extensions(outer)
        };
        let mut earlier = request(payload());
        earlier.payment_payload.extensions = Some(extensions(150));
        assert_eq!(
            facilitator.valid_until(&earlier).unwrap().as_secs(),
            151,
            "the inclusive permit deadline 150 first becomes invalid at 151"
        );
        let mut later = request(payload());
        later.payment_payload.extensions = Some(extensions(250));
        assert_eq!(facilitator.valid_until(&later).unwrap().as_secs(), 201);
    }

    /// req: SCHEME-UPTO-EVM-072, SCHEME-UPTO-EVM-097, SCHEME-UPTO-EVM-098
    #[test]
    fn nonzero_prepare_signs_from_the_witness_account_for_the_actual_amount() {
        let provider = Arc::new(TestProvider::default());
        let (facilitator, submitter) = make_facilitator(provider.clone());
        let prepared = match prepare_outcome(&facilitator, &settle_request(payload(), "7000"), NOW)
        {
            Ok(Prepare::Transaction(prepared)) => prepared,
            other => panic!("expected a transaction, got {other:?}"),
        };
        assert_eq!(
            prepared.broadcast().payer.as_deref(),
            Some(PAYER.to_string().as_str())
        );
        let upto = prepared.payload::<UptoPrepared>().unwrap();
        assert_eq!(upto.tx.account(), FACILITATOR);
        assert_eq!(
            upto.valid_until, 201,
            "the inclusive deadline 200 first becomes invalid at 201"
        );
        let requests = submitter.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].from, Some(FACILITATOR));
        assert_eq!(requests[0].to, crate::networks::UPTO_PERMIT2_PROXY);
        assert_eq!(
            provider.state().estimate_froms,
            vec![Some(FACILITATOR)],
            "gas estimation must use the witness facilitator as msg.sender"
        );
        let expectation = decode_upto_transfer_expectation(requests[0].to, &requests[0].data)
            .expect("signed calldata must decode");
        assert_eq!(expectation.amount, U256::from(7_000_u64));
        assert_eq!(expectation.facilitator, FACILITATOR);
    }

    /// req: SCHEME-UPTO-EVM-090, SCHEME-UPTO-EVM-101, SCHEME-UPTO-EVM-102
    #[test]
    fn zero_prepare_is_no_charge_and_never_signs_or_estimates() {
        let provider = Arc::new(TestProvider::default());
        let (facilitator, submitter) = make_facilitator(provider.clone());
        let outcome = prepare_outcome(&facilitator, &settle_request(payload(), "0"), 1_000);
        match outcome {
            Ok(Prepare::NoCharge { payer }) => {
                assert_eq!(payer, Some(PAYER.to_string()));
            }
            other => panic!("expected no-charge preparation, got {other:?}"),
        }
        assert!(submitter.requests().is_empty());
        assert_eq!(provider.state().estimate_calls, 0);
        assert_eq!(provider.state().sent, 0);
    }

    /// req: SCHEME-UPTO-EVM-092
    #[test]
    fn zero_prepare_with_an_invalid_signature_is_rejected() {
        let provider = Arc::new(TestProvider::default());
        let (facilitator, submitter) = make_facilitator(provider.clone());
        let mut invalid = payload();
        invalid.signature = Bytes::from_static(&[1, 2, 3]);
        let outcome = prepare_outcome(&facilitator, &settle_request(invalid, "0"), 1_000);
        let Err(rejection) = outcome else {
            panic!("invalid zero-charge signature accepted")
        };
        assert_eq!(
            rejection.code(),
            ExactEvmError::InvalidPermit2Signature.as_str()
        );
        assert!(submitter.requests().is_empty());
        assert_eq!(provider.state().estimate_calls, 0);
    }

    /// Ruling U5: `/verify` answers the specification window with no margin,
    /// a nonzero settle preparation refuses inside the propagation margin with
    /// the exact-scheme expressions, and a no-charge settle is unaffected.
    /// Facilitator policy, so no requirement identifiers.
    #[test]
    fn permit2_settle_refuses_inside_the_propagation_margin() {
        // The fixture authorization is valid at instants 90..=200 inclusive.
        let provider = Arc::new(TestProvider::default());
        let (facilitator, submitter) = make_facilitator(provider.clone());

        // `/verify` accepts at the inclusive deadline and inside the margin.
        for now in [195, 200] {
            block_on(facilitator.verify(&request(payload()), &verify_ctx(now)))
                .unwrap()
                .unwrap_or_else(|rejection| panic!("/verify rejected at {now}: {rejection:?}"));
        }

        // A nonzero charge still prepares six seconds before the deadline.
        let prepared = prepare_outcome(&facilitator, &settle_request(payload(), "7000"), 194);
        let Ok(Prepare::Transaction(_)) = prepared else {
            panic!("settle at deadline - 6 did not prepare: {prepared:?}")
        };
        let signed = submitter.requests().len();

        // Inside the margin and at the deadline itself it refuses before signing.
        for now in [195, 200] {
            let outcome = prepare_outcome(&facilitator, &settle_request(payload(), "7000"), now);
            let Err(rejection) = outcome else {
                panic!("settle inside the margin prepared at {now}")
            };
            assert_eq!(
                rejection.code(),
                ExactEvmError::Permit2DeadlineExpired.as_str(),
                "rejection at {now}"
            );
            assert_eq!(submitter.requests().len(), signed);
        }

        // A no-charge settle at the deadline itself succeeds and sends nothing.
        let outcome = prepare_outcome(&facilitator, &settle_request(payload(), "0"), 200);
        let Ok(Prepare::NoCharge { .. }) = outcome else {
            panic!("no-charge settle at the deadline did not succeed: {outcome:?}")
        };
        assert_eq!(provider.state().sent, 0);
    }

    /// req: SCHEME-UPTO-012, SCHEME-UPTO-013, SCHEME-UPTO-016, SCHEME-UPTO-020, SCHEME-UPTO-EVM-089, SCHEME-UPTO-EVM-096, SCHEME-UPTO-EVM-122
    #[test]
    fn above_maximum_prepare_is_rejected_before_gas_estimation_or_signing() {
        let provider = Arc::new(TestProvider::default());
        let (facilitator, submitter) = make_facilitator(provider.clone());
        let outcome = prepare_outcome(&facilitator, &settle_request(payload(), "10001"), NOW);
        let Err(rejection) = outcome else {
            panic!("above-maximum settlement prepared")
        };
        assert_eq!(
            rejection.code(),
            UptoEvmError::SettlementExceedsAmount.as_str()
        );
        assert!(submitter.requests().is_empty());
        assert_eq!(provider.state().estimate_calls, 0);
    }

    /// req: SCHEME-UPTO-EVM-083, SCHEME-UPTO-EVM-084
    #[test]
    fn submit_honours_the_inclusive_deadline() {
        let provider = Arc::new(TestProvider::default());
        let (facilitator, _) = make_facilitator(provider.clone());
        let prepared = match prepare_outcome(&facilitator, &settle_request(payload(), "1"), NOW) {
            Ok(Prepare::Transaction(prepared)) => prepared,
            other => panic!("expected a transaction, got {other:?}"),
        };
        assert!(
            block_on(facilitator.submit(&prepared, &settle_ctx(200)))
                .unwrap()
                .is_ok(),
            "the deadline itself is valid"
        );
        let outcome = block_on(facilitator.submit(&prepared, &settle_ctx(201))).unwrap();
        let Err(rejection) = outcome else {
            panic!("submission after the deadline accepted")
        };
        assert_eq!(
            rejection.code(),
            ExactEvmError::Permit2DeadlineExpired.as_str()
        );
    }

    fn observe_with(
        receipt_value: Option<crate::provider::Receipt>,
        input: Option<(Address, Bytes)>,
    ) -> Observation {
        let provider = Arc::new(TestProvider::default());
        provider.state.lock().unwrap().receipt = receipt_value;
        provider.state.lock().unwrap().input = input;
        let (facilitator, _) = make_facilitator(provider);
        let tx = TxRef::new(B256::ZERO.to_string()).unwrap();
        block_on(facilitator.observe(
            &Broadcast {
                tx: tx.clone(),
                context: None,
                payer: None,
            },
            &request(payload()),
            &settle_ctx(NOW),
        ))
        .unwrap()
    }

    fn valid_input(amount: u64) -> (Address, Bytes) {
        (
            crate::networks::UPTO_PERMIT2_PROXY,
            upto_input(U256::from(amount)),
        )
    }

    fn valid_receipt(amount: u64) -> crate::provider::Receipt {
        receipt(vec![
            settled_log(),
            transfer_log(ASSET, PAYER, PAY_TO, U256::from(amount)),
        ])
    }

    fn assert_invalid_receipt(receipt_value: crate::provider::Receipt, amount: u64) {
        let outcome = observe_with(Some(receipt_value), Some(valid_input(amount)));
        let Observation::Failed(rejection) = outcome else {
            panic!("invalid receipt shape confirmed: {outcome:?}")
        };
        assert_eq!(
            rejection.code(),
            ErrorCode::InvalidTransactionState.as_str()
        );
    }

    /// req: SCHEME-UPTO-EVM-097
    #[test]
    fn observe_confirms_full_and_partial_amounts_from_the_transfer_log() {
        for amount in [7_000_u64, 10_000_u64] {
            let outcome = observe_with(Some(valid_receipt(amount)), Some(valid_input(amount)));
            assert_eq!(
                outcome,
                Observation::Confirmed {
                    amount: Some(amount.to_string().parse().unwrap())
                },
                "amount {amount}"
            );
        }
    }

    /// req: SCHEME-UPTO-EVM-097
    #[test]
    fn observe_without_a_mined_or_known_transaction_is_not_yet() {
        assert_eq!(observe_with(None, None), Observation::NotYet);
        let outcome = observe_with(Some(valid_receipt(7_000)), None);
        let Observation::Failed(rejection) = outcome else {
            panic!("missing transaction input confirmed: {outcome:?}")
        };
        assert_eq!(
            rejection.code(),
            ErrorCode::InvalidTransactionState.as_str()
        );
    }

    /// req: SCHEME-UPTO-EVM-097
    #[test]
    fn observe_rejects_reverts_wrong_envelope_and_missing_proxy_event() {
        let mut reverted = valid_receipt(7_000);
        reverted.status = false;
        assert_invalid_receipt(reverted, 7_000);

        let mut wrong_to = valid_receipt(7_000);
        wrong_to.to = Some(ASSET);
        assert_invalid_receipt(wrong_to, 7_000);

        let mut creation = valid_receipt(7_000);
        creation.to = None;
        assert_invalid_receipt(creation, 7_000);

        let mut wrong_from = valid_receipt(7_000);
        wrong_from.from = OTHER_ACCOUNT;
        assert_invalid_receipt(wrong_from, 7_000);

        let missing_settled = receipt(vec![transfer_log(
            ASSET,
            PAYER,
            PAY_TO,
            U256::from(7_000_u64),
        )]);
        assert_invalid_receipt(missing_settled, 7_000);

        let mut duplicated = valid_receipt(7_000);
        duplicated.logs.push(settled_log());
        assert_invalid_receipt(duplicated, 7_000);

        let mut wrong_source = valid_receipt(7_000);
        wrong_source.logs[0].address = ASSET;
        assert_invalid_receipt(wrong_source, 7_000);

        let mut data = valid_receipt(7_000);
        data.logs[0].data = Bytes::from_static(&[0]);
        assert_invalid_receipt(data, 7_000);

        let mut topics = valid_receipt(7_000);
        topics.logs[0].topics.push(B256::ZERO);
        assert_invalid_receipt(topics, 7_000);
    }

    /// req: SCHEME-UPTO-EVM-097
    #[test]
    fn observe_rejects_noncanonical_or_trailing_settlement_calldata() {
        let (target, data) = valid_input(7_000);
        let mut trailing = data.to_vec();
        trailing.push(0);
        let outcome = observe_with(
            Some(valid_receipt(7_000)),
            Some((target, Bytes::from(trailing))),
        );
        let Observation::Failed(rejection) = outcome else {
            panic!("trailing calldata confirmed: {outcome:?}")
        };
        assert_eq!(
            rejection.code(),
            ErrorCode::InvalidTransactionState.as_str()
        );
    }

    /// req: SCHEME-UPTO-EVM-097
    #[test]
    fn observe_rejects_missing_duplicate_wrong_or_mismatched_transfer_logs() {
        let missing_transfer = receipt(vec![settled_log()]);
        assert_invalid_receipt(missing_transfer, 7_000);

        let mut duplicated = valid_receipt(7_000);
        duplicated
            .logs
            .push(transfer_log(ASSET, PAYER, PAY_TO, U256::from(7_000_u64)));
        assert_invalid_receipt(duplicated, 7_000);

        let mut wrong_token = valid_receipt(7_000);
        wrong_token.logs[1].address = OTHER_ACCOUNT;
        assert_invalid_receipt(wrong_token, 7_000);

        let mut wrong_payer = valid_receipt(7_000);
        wrong_payer.logs[1].topics[1] = topic(OTHER_ACCOUNT);
        assert_invalid_receipt(wrong_payer, 7_000);

        let mut wrong_recipient = valid_receipt(7_000);
        wrong_recipient.logs[1].topics[2] = topic(OTHER_ACCOUNT);
        assert_invalid_receipt(wrong_recipient, 7_000);

        let mut short_data = valid_receipt(7_000);
        short_data.logs[1].data = Bytes::from_static(&[0; 31]);
        assert_invalid_receipt(short_data, 7_000);

        let mut long_data = valid_receipt(7_000);
        long_data.logs[1].data = Bytes::from(vec![0; 33]);
        assert_invalid_receipt(long_data, 7_000);

        let mut few_topics = valid_receipt(7_000);
        few_topics.logs[1].topics.pop();
        assert_invalid_receipt(few_topics, 7_000);

        let mut many_topics = valid_receipt(7_000);
        many_topics.logs[1].topics.push(B256::ZERO);
        assert_invalid_receipt(many_topics, 7_000);

        let mismatch = receipt(vec![
            settled_log(),
            transfer_log(ASSET, PAYER, PAY_TO, U256::from(6_999_u64)),
        ]);
        assert_invalid_receipt(mismatch, 7_000);

        // An extra token log under the Transfer topic whose shape is not the
        // canonical three topics and one word is an extra Transfer log that
        // fails the proof, never a log to skip.
        for malformed in [
            {
                let mut log = transfer_log(ASSET, PAYER, PAY_TO, U256::from(1_u64));
                log.topics.push(B256::ZERO);
                log
            },
            {
                let mut log = transfer_log(ASSET, PAYER, PAY_TO, U256::from(1_u64));
                log.data = Bytes::from(vec![0; 64]);
                log
            },
        ] {
            let mut receipt_value = valid_receipt(7_000);
            receipt_value.logs.push(malformed);
            assert_invalid_receipt(receipt_value, 7_000);
        }
    }
    #[test]
    fn certain_send_failure_uses_the_upto_transaction_failed_code() {
        let provider = Arc::new(TestProvider::default());
        let (facilitator, _) = make_facilitator(provider.clone());
        let prepared = match prepare_outcome(&facilitator, &settle_request(payload(), "1"), NOW) {
            Ok(Prepare::Transaction(prepared)) => prepared,
            other => panic!("expected a transaction, got {other:?}"),
        };
        provider.state.lock().unwrap().send_outcome =
            SendOutcome::Rejected(SendRejection::InsufficientFunds);
        let outcome = block_on(facilitator.submit(&prepared, &settle_ctx(NOW))).unwrap();
        let Err(rejection) = outcome else {
            panic!("certainly rejected send submitted")
        };
        assert_eq!(rejection.code(), UptoEvmError::TransactionFailed.as_str());
        assert_eq!(rejection.payer(), Some(PAYER.to_string().as_str()));
    }
    use crate::upto::testutil::{
        EIP3009_SALT, eip3009_authorization, eip3009_input, eip3009_payload, eip3009_receipt,
        eip3009_request, eip3009_settle_request, eip3009_settled_log, eip3009_valid_receipt, topic,
    };

    fn eip3009_prepare(
        facilitator: &UptoEvmFacilitator,
        amount: &str,
        now: u64,
    ) -> Result<Prepare, Rejection> {
        prepare_outcome(
            facilitator,
            &eip3009_settle_request(eip3009_payload(), amount),
            now,
        )
    }

    /// req: SCHEME-UPTO-EVM-030, SCHEME-UPTO-EVM-031
    #[test]
    fn eip3009_key_and_valid_until_use_the_committed_nonce_and_exclusive_bound() {
        let provider = Arc::new(TestProvider::default());
        let (facilitator, _) = make_facilitator(provider);
        let request = eip3009_request(eip3009_payload());
        assert_eq!(
            facilitator.key(&request).unwrap().as_str(),
            format!(
                "upto-evm-eip3009:84532:{}:{}:{:#x}",
                ASSET.to_string().to_ascii_lowercase(),
                PAYER.to_string().to_ascii_lowercase(),
                eip3009_authorization().nonce,
            )
        );
        assert_eq!(
            facilitator.valid_until(&request).unwrap().as_secs(),
            200,
            "the exclusive validBefore is itself the first invalid instant: no +1"
        );
    }

    /// Ruling U5: `/verify` answers the specification window with no margin,
    /// a nonzero settle preparation refuses inside the propagation margin with
    /// the exact-scheme expressions, and a no-charge settle is unaffected.
    /// Facilitator policy, so no requirement identifiers.
    #[test]
    fn eip3009_settle_refuses_inside_the_propagation_margin() {
        // The fixture authorization is valid at the exclusive instants 91..=199.
        let provider = Arc::new(TestProvider::default());
        let (facilitator, submitter) = make_facilitator(provider.clone());

        // `/verify` accepts one second before the exclusive validBefore.
        block_on(facilitator.verify(&eip3009_request(eip3009_payload()), &verify_ctx(199)))
            .unwrap()
            .unwrap_or_else(|rejection| panic!("/verify rejected at 199: {rejection:?}"));

        // A nonzero charge still prepares six seconds before validBefore.
        let prepared = eip3009_prepare(&facilitator, "7000", 194);
        let Ok(Prepare::Transaction(_)) = prepared else {
            panic!("settle at validBefore - 6 did not prepare: {prepared:?}")
        };

        // Inside the margin it refuses with the valid-before code before signing.
        let signed = submitter.requests().len();
        let outcome = eip3009_prepare(&facilitator, "7000", 195);
        let Err(rejection) = outcome else {
            panic!("settle inside the margin prepared at 195")
        };
        assert_eq!(
            rejection.code(),
            ExactEvmError::AuthorizationValidBefore.as_str()
        );
        assert_eq!(submitter.requests().len(), signed);

        // A no-charge settle one second before validBefore succeeds.
        let outcome = eip3009_prepare(&facilitator, "0", 199);
        let Ok(Prepare::NoCharge { .. }) = outcome else {
            panic!("no-charge settle at validBefore - 1 did not succeed: {outcome:?}")
        };
        assert_eq!(provider.state().sent, 0);
    }

    /// req: SCHEME-UPTO-EVM-042, SCHEME-UPTO-EVM-043, SCHEME-UPTO-EVM-044, SCHEME-UPTO-EVM-142, SCHEME-UPTO-EVM-143
    #[test]
    fn eip3009_prepare_signs_from_the_bound_account_with_the_charge() {
        let provider = Arc::new(TestProvider::default());
        let (facilitator, submitter) = make_facilitator(provider.clone());
        let prepared = match eip3009_prepare(&facilitator, "7000", NOW) {
            Ok(Prepare::Transaction(prepared)) => prepared,
            other => panic!("expected a transaction, got {other:?}"),
        };
        let upto = prepared.payload::<UptoPrepared>().unwrap();
        assert_eq!(upto.tx.account(), FACILITATOR);
        assert_eq!(upto.valid_until, 200);
        assert!(matches!(
            upto.expiry_error,
            ExpiryError::AuthorizationValidBefore
        ));
        let requests = submitter.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].from, Some(FACILITATOR));
        assert_eq!(requests[0].to, crate::networks::UPTO_ERC3009_PROXY);
        assert_eq!(
            provider.state().estimate_froms,
            vec![Some(FACILITATOR)],
            "gas estimation must use the bound facilitator as msg.sender"
        );
        let expectation = decode_upto_eip3009_expectation(requests[0].to, &requests[0].data)
            .expect("signed calldata must decode");
        assert_eq!(expectation.amount, U256::from(7_000_u64));
        assert_eq!(expectation.value, U256::from(10_000_u64));
        assert_eq!(expectation.facilitator, FACILITATOR);
        assert_eq!(expectation.token, ASSET);
        assert_eq!(expectation.pay_to, PAY_TO);
        assert_eq!(expectation.nonce, eip3009_authorization().nonce);
    }

    /// req: SCHEME-UPTO-EVM-041, SCHEME-UPTO-EVM-135
    #[test]
    fn eip3009_zero_prepare_is_no_charge_and_never_signs() {
        let provider = Arc::new(TestProvider::default());
        let (facilitator, submitter) = make_facilitator(provider.clone());
        match eip3009_prepare(&facilitator, "0", NOW) {
            Ok(Prepare::NoCharge { payer }) => {
                assert_eq!(payer, Some(PAYER.to_string()));
            }
            other => panic!("expected no-charge preparation, got {other:?}"),
        }
        assert!(submitter.requests().is_empty());
        assert_eq!(provider.state().estimate_calls, 0);
    }

    /// req: SCHEME-UPTO-EVM-030, SCHEME-UPTO-EVM-031
    #[test]
    fn eip3009_submit_refuses_at_valid_before_itself() {
        let provider = Arc::new(TestProvider::default());
        let (facilitator, _) = make_facilitator(provider.clone());
        let prepared = match eip3009_prepare(&facilitator, "1", NOW) {
            Ok(Prepare::Transaction(prepared)) => prepared,
            other => panic!("expected a transaction, got {other:?}"),
        };
        assert!(
            block_on(facilitator.submit(&prepared, &settle_ctx(199)))
                .unwrap()
                .is_ok(),
            "validBefore - 1 still lands"
        );
        let outcome = block_on(facilitator.submit(&prepared, &settle_ctx(200))).unwrap();
        let Err(rejection) = outcome else {
            panic!("submission at validBefore accepted")
        };
        assert_eq!(
            rejection.code(),
            ExactEvmError::AuthorizationValidBefore.as_str(),
            "validBefore is exclusive: the first invalid instant is validBefore itself"
        );
    }

    fn observe_eip3009(
        receipt_value: Option<crate::provider::Receipt>,
        input: Option<(Address, Bytes)>,
    ) -> Observation {
        let provider = Arc::new(TestProvider::default());
        provider.state.lock().unwrap().receipt = receipt_value;
        provider.state.lock().unwrap().input = input;
        let (facilitator, _) = make_facilitator(provider);
        let tx = TxRef::new(B256::ZERO.to_string()).unwrap();
        block_on(facilitator.observe(
            &Broadcast {
                tx: tx.clone(),
                context: None,
                payer: None,
            },
            &request(payload()),
            &settle_ctx(NOW),
        ))
        .unwrap()
    }

    fn valid_eip3009_input(amount: u64) -> (Address, Bytes) {
        (
            crate::networks::UPTO_ERC3009_PROXY,
            eip3009_input(U256::from(amount)),
        )
    }

    fn assert_eip3009_invalid(receipt_value: crate::provider::Receipt, amount: u64) {
        let outcome = observe_eip3009(Some(receipt_value), Some(valid_eip3009_input(amount)));
        let Observation::Failed(rejection) = outcome else {
            panic!("invalid receipt shape confirmed: {outcome:?}")
        };
        assert_eq!(
            rejection.code(),
            ErrorCode::InvalidTransactionState.as_str()
        );
    }

    /// req: SCHEME-UPTO-EVM-047, SCHEME-UPTO-EVM-050, SCHEME-UPTO-EVM-156
    #[test]
    fn eip3009_observe_confirms_full_partial_and_self_pay_amounts() {
        for (amount, note) in [(7_000_u64, "partial"), (10_000_u64, "full")] {
            let outcome = observe_eip3009(
                Some(eip3009_valid_receipt(amount)),
                Some(valid_eip3009_input(amount)),
            );
            assert_eq!(
                outcome,
                Observation::Confirmed {
                    amount: Some(amount.to_string().parse().unwrap())
                },
                "{note} charge"
            );
        }

        // payTo == payer at amount == value / 2: the payment and refund legs
        // are both proxy -> payer with the same value, and the multiset
        // still matches exactly.
        let half = U256::from(5_000_u64);
        let value = U256::from(10_000_u64);
        let nonce = crate::wire::upto_eip3009_nonce_commitment(
            84_532,
            ASSET,
            PAYER,
            FACILITATOR,
            EIP3009_SALT,
        );
        let mut authorization = eip3009_authorization();
        authorization.nonce = nonce;
        let input = crate::upto::settle::upto_eip3009_settle(
            ASSET,
            &authorization,
            PAYER,
            FACILITATOR,
            EIP3009_SALT,
            half,
            Bytes::from(vec![7; 65]),
        );
        let receipt = eip3009_receipt(vec![
            eip3009_settled_log(ASSET, PAYER, PAYER, nonce, half, half),
            transfer_log(ASSET, PAYER, crate::networks::UPTO_ERC3009_PROXY, value),
            transfer_log(ASSET, crate::networks::UPTO_ERC3009_PROXY, PAYER, half),
            transfer_log(ASSET, crate::networks::UPTO_ERC3009_PROXY, PAYER, half),
        ]);
        let outcome = observe_eip3009(
            Some(receipt),
            Some((crate::networks::UPTO_ERC3009_PROXY, input)),
        );
        assert_eq!(
            outcome,
            Observation::Confirmed {
                amount: Some("5000".parse().unwrap())
            },
            "self-payment at exactly half the maximum confirms"
        );
    }

    /// req: SCHEME-UPTO-EVM-047, SCHEME-UPTO-EVM-048
    #[test]
    fn eip3009_observe_receipt_envelope_mismatches_fail() {
        // Reverted transaction.
        let mut reverted = eip3009_valid_receipt(7_000);
        reverted.status = false;
        assert_eip3009_invalid(reverted, 7_000);

        // Wrong proxy target.
        let mut wrong_target = eip3009_valid_receipt(7_000);
        wrong_target.to = Some(PAY_TO);
        assert_eip3009_invalid(wrong_target, 7_000);

        // Wrong sender: not the bound facilitator.
        let mut wrong_sender = eip3009_valid_receipt(7_000);
        wrong_sender.from = OTHER_ACCOUNT;
        assert_eip3009_invalid(wrong_sender, 7_000);

        // No Settled at all.
        let missing = eip3009_receipt(eip3009_valid_receipt(7_000).logs[1..].to_vec());
        assert_eip3009_invalid(missing, 7_000);

        // Two Settled events.
        let mut doubled = eip3009_valid_receipt(7_000);
        let duplicate = doubled.logs[0].clone();
        doubled.logs.push(duplicate);
        assert_eip3009_invalid(doubled, 7_000);

        // A non-Settled proxy log instead.
        let other_proxy_log = crate::provider::Log {
            address: crate::networks::UPTO_ERC3009_PROXY,
            topics: vec![B256::ZERO],
            data: Bytes::new(),
        };
        let mut foreign = eip3009_valid_receipt(7_000);
        foreign.logs[0] = other_proxy_log;
        assert_eip3009_invalid(foreign, 7_000);
    }

    /// req: SCHEME-UPTO-EVM-156
    #[test]
    fn eip3009_observe_settled_field_mismatches_fail() {
        let amount = U256::from(7_000_u64);
        let refund = U256::from(3_000_u64);
        let nonce = eip3009_authorization().nonce;
        let transfers = eip3009_valid_receipt(7_000).logs[1..].to_vec();
        let wrong_cases: Vec<crate::provider::Log> = vec![
            eip3009_settled_log(PAY_TO, PAYER, PAY_TO, nonce, amount, refund),
            eip3009_settled_log(ASSET, PAY_TO, PAY_TO, nonce, amount, refund),
            eip3009_settled_log(ASSET, PAYER, PAYER, nonce, amount, refund),
            eip3009_settled_log(ASSET, PAYER, PAY_TO, B256::ZERO, amount, refund),
            eip3009_settled_log(ASSET, PAYER, PAY_TO, nonce, U256::from(6_999_u64), refund),
            eip3009_settled_log(ASSET, PAYER, PAY_TO, nonce, amount, U256::from(2_999_u64)),
        ];
        for (index, log) in wrong_cases.into_iter().enumerate() {
            let mut logs = vec![log];
            logs.extend(transfers.clone());
            assert_eip3009_invalid(eip3009_receipt(logs), 7_000);
            eprintln!("settled field mismatch {index} failed as required");
        }
    }

    /// req: SCHEME-UPTO-EVM-050, SCHEME-UPTO-EVM-053, SCHEME-UPTO-EVM-138
    #[test]
    fn eip3009_observe_transfer_multiset_mismatches_fail() {
        let value = U256::from(10_000_u64);
        let amount = U256::from(7_000_u64);
        let refund = U256::from(3_000_u64);
        let proxy = crate::networks::UPTO_ERC3009_PROXY;
        let settled = eip3009_settled_log(
            ASSET,
            PAYER,
            PAY_TO,
            eip3009_authorization().nonce,
            amount,
            refund,
        );
        let pull = transfer_log(ASSET, PAYER, proxy, value);
        let payment = transfer_log(ASSET, proxy, PAY_TO, amount);
        let refund_leg = transfer_log(ASSET, proxy, PAYER, refund);

        // Each leg missing.
        assert_eip3009_invalid(
            eip3009_receipt(vec![settled.clone(), payment.clone(), refund_leg.clone()]),
            7_000,
        );
        assert_eip3009_invalid(
            eip3009_receipt(vec![settled.clone(), pull.clone(), refund_leg.clone()]),
            7_000,
        );
        assert_eip3009_invalid(
            eip3009_receipt(vec![settled.clone(), pull.clone(), payment.clone()]),
            7_000,
        );

        // An extra token Transfer anywhere in the receipt.
        let mut extra = vec![
            settled.clone(),
            pull.clone(),
            payment.clone(),
            refund_leg.clone(),
        ];
        extra.push(transfer_log(ASSET, PAYER, OTHER_ACCOUNT, U256::from(1_u64)));
        assert_eip3009_invalid(eip3009_receipt(extra), 7_000);

        // An extra token log under the Transfer topic whose shape is not the
        // canonical three topics and one word is an extra Transfer log that
        // fails the proof, never a log to skip.
        for malformed in [
            {
                let mut log = transfer_log(ASSET, PAYER, PAY_TO, U256::from(1_u64));
                log.topics.push(B256::ZERO);
                log
            },
            {
                let mut log = transfer_log(ASSET, PAYER, PAY_TO, U256::from(1_u64));
                log.data = Bytes::from(vec![0; 64]);
                log
            },
        ] {
            let mut logs = vec![
                settled.clone(),
                pull.clone(),
                payment.clone(),
                refund_leg.clone(),
            ];
            logs.push(malformed);
            assert_eip3009_invalid(eip3009_receipt(logs), 7_000);
        }

        // Wrong values in each leg.
        for leg in [
            transfer_log(ASSET, PAYER, proxy, value - U256::from(1_u64)),
            transfer_log(ASSET, proxy, PAY_TO, amount - U256::from(1_u64)),
            transfer_log(ASSET, proxy, PAYER, refund - U256::from(1_u64)),
        ] {
            let mut logs = vec![
                settled.clone(),
                pull.clone(),
                payment.clone(),
                refund_leg.clone(),
            ];
            let position = if leg.topics.get(1) == Some(&topic(PAYER))
                && leg.topics.get(2) == Some(&topic(proxy))
            {
                1
            } else if leg.topics.get(2) == Some(&topic(PAY_TO)) {
                2
            } else {
                3
            };
            logs[position] = leg;
            assert_eip3009_invalid(eip3009_receipt(logs), 7_000);
        }

        // A refund leg when the charge is full and no refund exists.
        let mut full = eip3009_valid_receipt(10_000);
        full.logs
            .push(transfer_log(ASSET, proxy, PAYER, U256::from(1_u64)));
        assert_eip3009_invalid(full, 10_000);

        // Transfer logs from OTHER contracts are ignored, as are
        // non-Transfer token logs.
        let mut benign = eip3009_valid_receipt(7_000);
        benign.logs.push(transfer_log(
            OTHER_ACCOUNT,
            PAYER,
            OTHER_ACCOUNT,
            U256::from(1_u64),
        ));
        benign.logs.push(crate::provider::Log {
            address: ASSET,
            topics: vec![B256::ZERO],
            data: Bytes::new(),
        });
        let outcome = observe_eip3009(Some(benign), Some(valid_eip3009_input(7_000)));
        assert_eq!(
            outcome,
            Observation::Confirmed {
                amount: Some("7000".parse().unwrap())
            },
            "foreign-contract transfers and non-Transfer token logs are ignored"
        );
    }
}

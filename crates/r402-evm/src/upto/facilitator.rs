//! Upto facilitator trait and settlement implementation.

use std::sync::Arc;

use alloy_primitives::{Address, B256, U256};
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
use crate::upto::settle::{decode_upto_transfer_expectation, proven_settled_amount};
use crate::upto::verify::{UptoEvmFacilitator, UptoVerifyPhase, decode_pure};
use crate::wire::UptoPermit2Payload;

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
    valid_until: u64,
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

fn payload_parts(
    request: &PaymentRequest,
) -> Result<(u64, UptoPermit2Payload, Address), Rejection> {
    let network = &request.payment_requirements.network;
    let chain_id = crate::networks::chain_id(network).ok_or_else(invalid_payload)?;
    let decoded = decode_pure(request, chain_id)?;
    let payer = decoded.payload.payer();
    Ok((chain_id, decoded.payload, payer))
}

fn hex_address(address: Address) -> String {
    address.to_string().to_ascii_lowercase()
}

fn deadline(payload: &UptoPermit2Payload) -> u64 {
    payload
        .permit2_authorization
        .deadline
        .saturating_to::<u64>()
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
        Ok(SettlementKey::new(format!(
            "upto-evm-permit2:{chain_id}:{}:{}:{}",
            PERMIT2.to_string().to_ascii_lowercase(),
            hex_address(payer),
            payload.permit2_authorization.nonce
        )))
    }

    fn valid_until(
        &self,
        request: &PaymentRequest,
    ) -> Result<r402_core::time::UnixTime, Rejection> {
        let (_, payload, _) = payload_parts(request)?;
        Ok(r402_core::time::UnixTime::from_secs(deadline(&payload))
            .saturating_add(std::time::Duration::from_secs(1)))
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
            let facilitator = verification
                .decoded
                .payload
                .permit2_authorization
                .witness
                .facilitator;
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
            let valid_until = deadline(&verification.decoded.payload);
            Ok(Ok(Prepare::Transaction(Prepared::new(
                Broadcast {
                    tx: reference,
                    payer: Some(payer.to_string()),
                },
                UptoPrepared { tx, valid_until },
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
            if ctx.now.as_secs() > payload.valid_until {
                return Ok(Err(Rejection::new(&ExactEvmError::Permit2DeadlineExpired)));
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
        tx: &'a TxRef,
        _ctx: &'a SettleContext,
    ) -> BoxFuture<'a, Result<Observation, Fault>> {
        Box::pin(async move {
            let hash: B256 = tx
                .as_str()
                .parse()
                .map_err(|_| Fault::new(FaultKind::Task, SettlementFault::InvalidTxReference))?;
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
                .and_then(|(target, input)| decode_upto_transfer_expectation(*target, input));
            let rejection = || {
                let base = Rejection::new(&ErrorCode::InvalidTransactionState);
                match decoded {
                    Some(expectation) => base.with_payer(expectation.payer.to_string()),
                    None => base,
                }
            };
            if !receipt.status {
                return Ok(Observation::Failed(rejection()));
            }
            let Some(expectation) = decoded else {
                return Ok(Observation::Failed(rejection()));
            };
            let valid = proven_settled_amount(&receipt, &expectation)
                .filter(|value| *value == expectation.amount);
            let Some(value) = valid else {
                return Ok(Observation::Failed(rejection()));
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
        upto_input,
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
        assert_eq!(upto.valid_until, 200);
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
        block_on(facilitator.observe(&tx, &settle_ctx(NOW))).unwrap()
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
        wrong_payer.logs[1].topics[1] = crate::upto::testutil::topic(OTHER_ACCOUNT);
        assert_invalid_receipt(wrong_payer, 7_000);

        let mut wrong_recipient = valid_receipt(7_000);
        wrong_recipient.logs[1].topics[2] = crate::upto::testutil::topic(OTHER_ACCOUNT);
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
}

//! Upto settlement calldata and receipt decoding for the Permit2 and
//! EIP-3009 asset-transfer methods.

use alloy_primitives::{Address, B256, Bytes, U256, keccak256};
use alloy_sol_types::{SolValue, abi::AbiDecoderConfig};

use crate::networks::{UPTO_ERC3009_PROXY, UPTO_PERMIT2_PROXY};
use crate::provider::{Log, Receipt};
use crate::settle::SettlementCall;
use crate::wire::{Eip3009Authorization, UptoPermit2Authorization};

type UptoEip3009SettleParams = (
    Address,
    U256,
    (Address, Address, U256, U256, U256, B256),
    (Address, Address, B256),
    Bytes,
);

pub(crate) const UPTO_EIP3009_SETTLE_SIGNATURE: &str = "settle(address,uint256,(address,address,uint256,uint256,uint256,bytes32),(address,address,bytes32),bytes)";

/// Builds the canonical ERC-3009 upto proxy `settle` calldata for an actual
/// charge `amount`.
pub(crate) fn upto_eip3009_settle(
    asset: Address,
    authorization: &Eip3009Authorization,
    pay_to: Address,
    settler: Address,
    salt: B256,
    amount: U256,
    signature: Bytes,
) -> Bytes {
    crate::settle::call(
        crate::settle::selector(UPTO_EIP3009_SETTLE_SIGNATURE),
        &(
            asset,
            amount,
            (
                authorization.from,
                authorization.to,
                authorization.value,
                authorization.valid_after,
                authorization.valid_before,
                authorization.nonce,
            ),
            (pay_to, settler, salt),
            signature,
        )
            .abi_encode_params(),
    )
}

/// The target and calldata whose successful static call proves the ERC-3009
/// upto settlement.
pub(crate) fn upto_eip3009_settlement_call(
    asset: Address,
    authorization: &Eip3009Authorization,
    pay_to: Address,
    settler: Address,
    salt: B256,
    amount: U256,
    signature: Bytes,
) -> SettlementCall {
    SettlementCall {
        to: UPTO_ERC3009_PROXY,
        data: upto_eip3009_settle(
            asset,
            authorization,
            pay_to,
            settler,
            salt,
            amount,
            signature,
        ),
    }
}

/// What a mined ERC-3009 upto settlement transaction must prove, decoded
/// from the calldata the facilitator itself produced for the verified
/// payment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct UptoEip3009Expectation {
    /// ERC-20 token contract.
    pub(crate) token: Address,
    /// Payer and authorization owner.
    pub(crate) payer: Address,
    /// Payment recipient committed through the nonce.
    pub(crate) pay_to: Address,
    /// Bound settling facilitator.
    pub(crate) facilitator: Address,
    /// Committed authorization nonce.
    pub(crate) nonce: B256,
    /// Signed maximum pulled into the proxy.
    pub(crate) value: U256,
    /// Requested settlement amount paid to the recipient.
    pub(crate) amount: U256,
}

/// Decodes the settlement expectation from a transaction known to call the
/// canonical ERC-3009 upto proxy. Any other target or calldata shape yields
/// `None`.
pub(crate) fn decode_upto_eip3009_expectation(
    target: Address,
    input: &Bytes,
) -> Option<UptoEip3009Expectation> {
    if target != UPTO_ERC3009_PROXY {
        return None;
    }
    let selector = crate::settle::selector(UPTO_EIP3009_SETTLE_SIGNATURE);
    if input.get(..4) != Some(&selector) {
        return None;
    }
    let (token, amount, (from, _, value, _, _, nonce), (pay_to, settler, _), _): UptoEip3009SettleParams =
        SolValue::abi_decode_params_with_config(
            input.get(4..)?,
            AbiDecoderConfig::new().strict(true),
        )
        .ok()?;
    Some(UptoEip3009Expectation {
        token,
        payer: from,
        pay_to,
        facilitator: settler,
        nonce,
        value,
        amount,
    })
}

type UptoSettleParams = (
    ((Address, U256), U256, U256),
    U256,
    Address,
    (Address, Address, U256),
    Bytes,
);

/// Builds the upto proxy `settle` calldata for an actual charge `amount`.
pub(crate) fn upto_permit2_settle(
    authorization: &UptoPermit2Authorization,
    amount: U256,
    signature: Bytes,
) -> Bytes {
    crate::settle::call(
        crate::settle::selector(
            "settle(((address,uint256),uint256,uint256),uint256,address,(address,address,uint256),bytes)",
        ),
        &(
            (
                (
                    authorization.permitted.token,
                    authorization.permitted.amount,
                ),
                authorization.nonce,
                authorization.deadline,
            ),
            amount,
            authorization.from,
            (
                authorization.witness.to,
                authorization.witness.facilitator,
                authorization.witness.valid_after,
            ),
            signature,
        )
            .abi_encode_params(),
    )
}

/// The target and calldata whose successful static call proves the settlement.
pub(crate) fn upto_permit2_settlement_call(
    authorization: &UptoPermit2Authorization,
    amount: U256,
    signature: Bytes,
) -> SettlementCall {
    SettlementCall {
        to: UPTO_PERMIT2_PROXY,
        data: upto_permit2_settle(authorization, amount, signature),
    }
}

pub(crate) const UPTO_PERMIT2_SETTLE_WITH_PERMIT_SIGNATURE: &str = "settleWithPermit((uint256,uint256,bytes32,bytes32,uint8),((address,uint256),uint256,uint256),uint256,address,(address,address,uint256),bytes)";

/// Builds the upto proxy `settleWithPermit` calldata: the EIP-2612 permit
/// followed by the plain settle arguments for an actual charge `amount`.
pub(crate) fn upto_permit2_settle_with_permit(
    permit: crate::gas_sponsoring::Eip2612Permit,
    authorization: &UptoPermit2Authorization,
    amount: U256,
    signature: Bytes,
) -> Bytes {
    crate::settle::call(
        crate::settle::selector(UPTO_PERMIT2_SETTLE_WITH_PERMIT_SIGNATURE),
        &(
            (
                permit.value,
                permit.deadline,
                permit.r,
                permit.s,
                U256::from(permit.v),
            ),
            (
                (
                    authorization.permitted.token,
                    authorization.permitted.amount,
                ),
                authorization.nonce,
                authorization.deadline,
            ),
            amount,
            authorization.from,
            (
                authorization.witness.to,
                authorization.witness.facilitator,
                authorization.witness.valid_after,
            ),
            signature,
        )
            .abi_encode_params(),
    )
}

/// The target and calldata whose successful static call proves the
/// `settleWithPermit` settlement.
pub(crate) fn upto_permit2_settle_with_permit_call(
    permit: crate::gas_sponsoring::Eip2612Permit,
    authorization: &UptoPermit2Authorization,
    amount: U256,
    signature: Bytes,
) -> SettlementCall {
    SettlementCall {
        to: UPTO_PERMIT2_PROXY,
        data: upto_permit2_settle_with_permit(permit, authorization, amount, signature),
    }
}

/// What a mined upto settlement transaction must prove.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct UptoTransferExpectation {
    /// ERC-20 token contract.
    pub(crate) token: Address,
    /// Permit owner and payer.
    pub(crate) payer: Address,
    /// Facilitator authorised by the witness.
    pub(crate) facilitator: Address,
    /// Payment recipient.
    pub(crate) to: Address,
    /// Requested settlement amount.
    pub(crate) amount: U256,
    /// The completion event the encoded call emits: `Settled` for a plain
    /// settle, `SettledWithPermit` for the gas-sponsored path.
    pub(crate) completion_topic: B256,
}

/// Decodes the settlement expectation from a transaction known to call the
/// canonical upto proxy. Any other target or calldata shape yields `None`.
pub(crate) fn decode_upto_transfer_expectation(
    target: Address,
    input: &Bytes,
) -> Option<UptoTransferExpectation> {
    if target != UPTO_PERMIT2_PROXY {
        return None;
    }
    let settle = crate::settle::selector(
        "settle(((address,uint256),uint256,uint256),uint256,address,(address,address,uint256),bytes)",
    );
    if input.get(..4) == Some(&settle) {
        let (((token, _), _, _), amount, owner, (to, facilitator, _), _): UptoSettleParams =
            SolValue::abi_decode_params_with_config(
                input.get(4..)?,
                AbiDecoderConfig::new().strict(true),
            )
            .ok()?;
        return Some(UptoTransferExpectation {
            token,
            payer: owner,
            facilitator,
            to,
            amount,
            completion_topic: settled_topic(),
        });
    }
    let with_permit = crate::settle::selector(UPTO_PERMIT2_SETTLE_WITH_PERMIT_SIGNATURE);
    if input.get(..4) == Some(&with_permit) {
        type WithPermitParams = (
            (U256, U256, B256, B256, U256),
            ((Address, U256), U256, U256),
            U256,
            Address,
            (Address, Address, U256),
            Bytes,
        );
        let (_, ((token, _), _, _), amount, owner, (to, facilitator, _), _): WithPermitParams =
            SolValue::abi_decode_params_with_config(
                input.get(4..)?,
                AbiDecoderConfig::new().strict(true),
            )
            .ok()?;
        return Some(UptoTransferExpectation {
            token,
            payer: owner,
            facilitator,
            to,
            amount,
            completion_topic: settled_with_permit_topic(),
        });
    }
    None
}

fn indexed_address(log: &Log, topic: usize) -> Option<Address> {
    log.topics
        .get(topic)
        .and_then(|word| word.as_slice().get(12..32))
        .and_then(|part| <[u8; 20]>::try_from(part).ok())
        .map(Address::from)
}

/// How one receipt log bears on a settlement receipt proof. A log the token
/// emits under the `Transfer` topic must parse into the canonical shape of
/// three topics and one 32-byte data word; one that does not is an extra
/// `Transfer` log and therefore fatal to the proof, never silently ignored.
enum TransferLog {
    /// Not emitted by the token, or no `Transfer` topic — ignored.
    Ignored,
    /// A token `Transfer` of the canonical shape: from, to, value.
    Valid(Address, Address, U256),
    /// A token log under the `Transfer` topic but not of the canonical shape.
    Malformed,
}

fn classify_transfer_log(log: &Log, token: Address) -> TransferLog {
    let transfer_topic = keccak256("Transfer(address,address,uint256)".as_bytes());
    if log.address != token || log.topics.first() != Some(&transfer_topic) {
        return TransferLog::Ignored;
    }
    if log.topics.len() != 3 || log.data.len() != 32 {
        return TransferLog::Malformed;
    }
    let (Some(from), Some(to)) = (indexed_address(log, 1), indexed_address(log, 2)) else {
        return TransferLog::Malformed;
    };
    let word: [u8; 32] = match log.data.get(..32).and_then(|data| data.try_into().ok()) {
        Some(word) => word,
        None => return TransferLog::Malformed,
    };
    TransferLog::Valid(from, to, U256::from_be_bytes(word))
}

fn settled_topic() -> B256 {
    keccak256(b"Settled()")
}

fn settled_with_permit_topic() -> B256 {
    keccak256(b"SettledWithPermit()")
}

fn eip3009_settled_topic() -> B256 {
    keccak256(b"Settled(address,address,address,bytes32,uint256,uint256)")
}

/// Whether a log is the proxy's `Settled` event whose indexed and data
/// fields all equal the expectation.
fn is_expected_settled(log: &Log, expectation: &UptoEip3009Expectation) -> bool {
    if log.address != UPTO_ERC3009_PROXY
        || log.topics.len() != 4
        || log.topics.first() != Some(&eip3009_settled_topic())
        || indexed_address(log, 1) != Some(expectation.token)
        || indexed_address(log, 2) != Some(expectation.payer)
        || indexed_address(log, 3) != Some(expectation.pay_to)
        || log.data.len() != 96
    {
        return false;
    }
    let word = |offset: usize| -> Option<U256> {
        let bytes: [u8; 32] = log.data.get(offset..offset + 32)?.try_into().ok()?;
        Some(U256::from_be_bytes(bytes))
    };
    let Some(nonce) = log
        .data
        .get(..32)
        .and_then(|part| <[u8; 32]>::try_from(part).ok())
        .map(B256::from)
    else {
        return false;
    };
    let (Some(amount), Some(refund)) = (word(32), word(64)) else {
        return false;
    };
    nonce == expectation.nonce
        && amount == expectation.amount
        && Some(refund) == expectation.value.checked_sub(expectation.amount)
}

/// The ruled U3 receipt proof for EIP-3009 upto settlements: the receipt is
/// a successful call to the canonical proxy from the bound facilitator, has
/// exactly one proxy log — the rich `Settled` whose every field equals the
/// expectation — and the token's `Transfer` logs equal exactly the
/// pull/payment/refund multiset.
pub(crate) fn eip3009_settlement_proven(
    receipt: &Receipt,
    expectation: &UptoEip3009Expectation,
) -> bool {
    if !receipt.status
        || receipt.to != Some(UPTO_ERC3009_PROXY)
        || receipt.from != expectation.facilitator
    {
        return false;
    }
    let proxy_logs = receipt
        .logs
        .iter()
        .filter(|log| log.address == UPTO_ERC3009_PROXY)
        .count();
    if proxy_logs != 1 {
        return false;
    }
    if !receipt
        .logs
        .iter()
        .any(|log| is_expected_settled(log, expectation))
    {
        return false;
    }
    let mut expected = vec![
        (expectation.payer, UPTO_ERC3009_PROXY, expectation.value),
        (UPTO_ERC3009_PROXY, expectation.pay_to, expectation.amount),
    ];
    if let Some(refund) = expectation
        .value
        .checked_sub(expectation.amount)
        .filter(|refund| *refund != U256::ZERO)
    {
        expected.push((UPTO_ERC3009_PROXY, expectation.payer, refund));
    }
    expected.sort();
    let mut actual = Vec::new();
    for log in &receipt.logs {
        match classify_transfer_log(log, expectation.token) {
            TransferLog::Ignored => {}
            TransferLog::Malformed => return false,
            TransferLog::Valid(from, to, value) => actual.push((from, to, value)),
        }
    }
    actual.sort();
    actual == expected
}

/// The settled amount proven by `receipt`, if and only if it matches ruling
/// U3-P exactly: a successful transaction to the canonical proxy from the
/// witness facilitator, exactly one parameterless proxy `Settled()` log, and
/// exactly one structurally strict matching ERC-20 `Transfer` log.
pub(crate) fn proven_settled_amount(
    receipt: &Receipt,
    expectation: &UptoTransferExpectation,
) -> Option<U256> {
    if !receipt.status
        || receipt.to != Some(UPTO_PERMIT2_PROXY)
        || receipt.from != expectation.facilitator
    {
        return None;
    }
    let settled = receipt
        .logs
        .iter()
        .filter(|log| {
            log.address == UPTO_PERMIT2_PROXY
                && log.topics.len() == 1
                && log.topics.first() == Some(&expectation.completion_topic)
                && log.data.is_empty()
        })
        .count();
    if settled != 1 {
        return None;
    }
    let mut transfers = Vec::new();
    for log in &receipt.logs {
        match classify_transfer_log(log, expectation.token) {
            TransferLog::Ignored => {}
            TransferLog::Malformed => return None,
            TransferLog::Valid(from, to, value) => {
                if from == expectation.payer && to == expectation.to {
                    transfers.push(value);
                }
            }
        }
    }
    match transfers.as_slice() {
        [value] => Some(*value),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    proptest! {
        /// Arbitrary calldata never panics the expectation decoder.
        #[test]
        fn decode_never_panics(data in proptest::collection::vec(proptest::num::u8::ANY, 0..600)) {
            let _ = decode_upto_transfer_expectation(
                crate::networks::UPTO_PERMIT2_PROXY,
                &Bytes::from(data),
            );
        }

        /// A settleWithPermit encoding round-trips: the expectation carries
        /// the charged amount, never the signed maximum.
        #[test]
        fn settle_with_permit_round_trips(
            token_byte in proptest::num::u8::ANY,
            payer_byte in proptest::num::u8::ANY,
            amount in proptest::num::u64::ANY,
            maximum in proptest::num::u64::ANY,
            nonce in proptest::num::u64::ANY,
        ) {
            let token = Address::from([token_byte; 20]);
            let payer = Address::from([payer_byte; 20]);
            let facilitator = Address::from([7_u8; 20]);
            let to = Address::from([9_u8; 20]);
            let authorization = UptoPermit2Authorization {
                permitted: crate::wire::TokenPermissions {
                    token,
                    amount: U256::from(maximum),
                },
                from: payer,
                spender: crate::networks::UPTO_PERMIT2_PROXY,
                nonce: U256::from(nonce),
                deadline: U256::from(1000_u64),
                witness: crate::wire::UptoPermit2Witness {
                    to,
                    facilitator,
                    valid_after: U256::from(10_u64),
                },
            };
            let permit = crate::gas_sponsoring::Eip2612Permit {
                value: U256::from(maximum),
                deadline: U256::from(1000_u64),
                r: B256::from([1_u8; 32]),
                s: B256::from([2_u8; 32]),
                v: 27,
            };
            let data = upto_permit2_settle_with_permit(
                permit,
                &authorization,
                U256::from(amount),
                Bytes::from(vec![3_u8; 65]),
            );
            let expectation = decode_upto_transfer_expectation(
                crate::networks::UPTO_PERMIT2_PROXY,
                &data,
            )
            .expect("self-encoded calldata decodes");
            prop_assert_eq!(expectation.token, token);
            prop_assert_eq!(expectation.payer, payer);
            prop_assert_eq!(expectation.amount, U256::from(amount));
            prop_assert_eq!(expectation.facilitator, facilitator);
            prop_assert_eq!(expectation.to, to);
            prop_assert_eq!(
                expectation.completion_topic,
                keccak256(b"SettledWithPermit()"),
            );
        }
    }
}

//! Upto Permit2 settlement calldata and receipt decoding.

use alloy_primitives::{Address, B256, Bytes, U256, keccak256};
use alloy_sol_types::{SolValue, abi::AbiDecoderConfig};

use crate::networks::UPTO_PERMIT2_PROXY;
use crate::provider::{Log, Receipt};
use crate::settle::SettlementCall;
use crate::wire::UptoPermit2Authorization;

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
    let selector = crate::settle::selector(
        "settle(((address,uint256),uint256,uint256),uint256,address,(address,address,uint256),bytes)",
    );
    if input.get(..4) != Some(&selector) {
        return None;
    }
    let (((token, _), _, _), amount, owner, (to, facilitator, _), _): UptoSettleParams =
        SolValue::abi_decode_params_with_config(
            input.get(4..)?,
            AbiDecoderConfig::new().strict(true),
        )
        .ok()?;
    Some(UptoTransferExpectation {
        token,
        payer: owner,
        facilitator,
        to,
        amount,
    })
}

fn indexed_address(log: &Log, topic: usize) -> Option<Address> {
    log.topics
        .get(topic)
        .and_then(|word| word.as_slice().get(12..32))
        .and_then(|part| <[u8; 20]>::try_from(part).ok())
        .map(Address::from)
}

fn transfer_log_value(log: &Log, token: Address, from: Address, to: Address) -> Option<U256> {
    let transfer_topic = keccak256("Transfer(address,address,uint256)".as_bytes());
    if log.address != token
        || log.topics.len() != 3
        || log.topics.first() != Some(&transfer_topic)
        || indexed_address(log, 1) != Some(from)
        || indexed_address(log, 2) != Some(to)
        || log.data.len() != 32
    {
        return None;
    }
    let word: [u8; 32] = log.data.get(..32)?.try_into().ok()?;
    Some(U256::from_be_bytes(word))
}

fn settled_topic() -> B256 {
    keccak256(b"Settled()")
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
                && log.topics.first() == Some(&settled_topic())
                && log.data.is_empty()
        })
        .count();
    if settled != 1 {
        return None;
    }
    let transfers: Vec<U256> = receipt
        .logs
        .iter()
        .filter_map(|log| {
            transfer_log_value(log, expectation.token, expectation.payer, expectation.to)
        })
        .collect();
    match transfers.as_slice() {
        [value] => Some(*value),
        _ => None,
    }
}

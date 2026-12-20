//! Settlement calldata construction shared by verification and settlement.

use alloy_primitives::{Address, B256, Bytes, U256, keccak256};
use alloy_sol_types::SolValue;
use r402_core::error::Rejection;

use crate::error::ExactEvmError;
use crate::networks::{EXACT_PERMIT2_PROXY, MULTICALL3};
use crate::provider::Receipt;
use crate::signature::EcdsaSignature;
use crate::wire::{Eip3009Authorization, Permit2Authorization};

pub(crate) fn selector(signature: &str) -> [u8; 4] {
    let hash = keccak256(signature.as_bytes());
    hash.as_slice()
        .first_chunk::<4>()
        .copied()
        .unwrap_or([0; 4])
}

pub(crate) fn call(selector: [u8; 4], params: &[u8]) -> Bytes {
    let mut data = Vec::with_capacity(4 + params.len());
    data.extend_from_slice(&selector);
    data.extend_from_slice(params);
    Bytes::from(data)
}

pub(crate) fn balance_of(owner: Address) -> Bytes {
    call(
        selector("balanceOf(address)"),
        &(owner,).abi_encode_params(),
    )
}

pub(crate) fn allowance(owner: Address, spender: Address) -> Bytes {
    call(
        selector("allowance(address,address)"),
        &(owner, spender).abi_encode_params(),
    )
}

pub(crate) fn authorization_state(owner: Address, nonce: B256) -> Bytes {
    call(
        selector("authorizationState(address,bytes32)"),
        &(owner, nonce).abi_encode_params(),
    )
}

pub(crate) fn nonce_bitmap(owner: Address, word: U256) -> Bytes {
    call(
        selector("nonceBitmap(address,uint256)"),
        &(owner, word).abi_encode_params(),
    )
}

pub(crate) fn erc1271_is_valid_signature(hash: B256, signature: Bytes) -> Bytes {
    call(
        selector("isValidSignature(bytes32,bytes)"),
        &(hash, signature).abi_encode_params(),
    )
}

pub(crate) fn transfer_with_authorization_ecdsa(
    authorization: &Eip3009Authorization,
    signature: &EcdsaSignature,
) -> Bytes {
    call(
        selector(
            "transferWithAuthorization(address,address,uint256,uint256,uint256,bytes32,uint8,bytes32,bytes32)",
        ),
        &(
            authorization.from,
            authorization.to,
            authorization.value,
            authorization.valid_after,
            authorization.valid_before,
            authorization.nonce,
            U256::from(signature.normalised_v()),
            signature.r32(),
            signature.s32(),
        )
            .abi_encode_params(),
    )
}

pub(crate) fn transfer_with_authorization_bytes(
    authorization: &Eip3009Authorization,
    signature: Bytes,
) -> Bytes {
    call(
        selector(
            "transferWithAuthorization(address,address,uint256,uint256,uint256,bytes32,bytes)",
        ),
        &(
            authorization.from,
            authorization.to,
            authorization.value,
            authorization.valid_after,
            authorization.valid_before,
            authorization.nonce,
            signature,
        )
            .abi_encode_params(),
    )
}

pub(crate) fn multicall3_aggregate3(calls: Vec<(Address, bool, Bytes)>) -> Bytes {
    call(
        selector("aggregate3((address,bool,bytes)[])"),
        &(calls,).abi_encode_params(),
    )
}

pub(crate) fn counterfactual_transfer(
    asset: Address,
    factory: Address,
    factory_calldata: Bytes,
    authorization: &Eip3009Authorization,
    inner_signature: Bytes,
) -> Bytes {
    let transfer = transfer_with_authorization_bytes(authorization, inner_signature);
    multicall3_aggregate3(vec![
        (factory, false, factory_calldata),
        (asset, false, transfer),
    ])
}

pub(crate) fn permit2_settle(authorization: &Permit2Authorization, signature: Bytes) -> Bytes {
    call(
        selector("settle(((address,uint256),uint256,uint256),address,(address,uint256),bytes)"),
        &(
            (
                (
                    authorization.permitted.token,
                    authorization.permitted.amount,
                ),
                authorization.nonce,
                authorization.deadline,
            ),
            authorization.from,
            (authorization.witness.to, authorization.witness.valid_after),
            signature,
        )
            .abi_encode_params(),
    )
}

pub(crate) fn domain_separator() -> Bytes {
    call(selector("DOMAIN_SEPARATOR()"), &[])
}

pub(crate) fn eip2612_nonces(owner: Address) -> Bytes {
    call(selector("nonces(address)"), &(owner,).abi_encode_params())
}

pub(crate) fn permit2_settle_with_permit(
    permit: crate::gas_sponsoring::Eip2612Permit,
    authorization: &Permit2Authorization,
    signature: Bytes,
) -> Bytes {
    call(
        selector("settleWithPermit((uint256,uint256,bytes32,bytes32,uint8),((address,uint256),uint256,uint256),address,(address,uint256),bytes)"),
        &(
            (permit.value, permit.deadline, permit.r, permit.s, U256::from(permit.v)),
            (
                (
                    authorization.permitted.token,
                    authorization.permitted.amount,
                ),
                authorization.nonce,
                authorization.deadline,
            ),
            authorization.from,
            (authorization.witness.to, authorization.witness.valid_after),
            signature,
        )
            .abi_encode_params(),
    )
}

/// The target and calldata whose successful static call proves the transfer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SettlementCall {
    /// Contract the facilitator transaction calls.
    pub(crate) to: Address,
    /// Calldata of that call.
    pub(crate) data: Bytes,
}

pub(crate) fn permit2_settlement_call(
    authorization: &Permit2Authorization,
    signature: Bytes,
) -> SettlementCall {
    SettlementCall {
        to: EXACT_PERMIT2_PROXY,
        data: permit2_settle(authorization, signature),
    }
}

pub(crate) fn eip3009_settlement_call(
    authorization_asset: Address,
    authorization: &Eip3009Authorization,
    signature: crate::signature::ClassifiedSignature,
) -> SettlementCall {
    match signature {
        crate::signature::ClassifiedSignature::Ecdsa(signature) => SettlementCall {
            to: authorization_asset,
            data: transfer_with_authorization_ecdsa(authorization, &signature),
        },
        crate::signature::ClassifiedSignature::Contract(signature) => SettlementCall {
            to: authorization_asset,
            data: transfer_with_authorization_bytes(authorization, signature),
        },
        crate::signature::ClassifiedSignature::Erc6492(wrapper) => SettlementCall {
            to: MULTICALL3,
            data: counterfactual_transfer(
                authorization_asset,
                wrapper.factory,
                wrapper.factory_calldata,
                authorization,
                wrapper.inner,
            ),
        },
    }
}

#[allow(
    dead_code,
    reason = "settlement observation lands in the next layer; the matcher is covered with the error table now"
)]
/// Returns the transfer-event mismatch rejection when no log in `receipt` is
/// the exact ERC-20 `Transfer(from, to, value)` emitted by `asset`.
pub(crate) fn transfer_event_mismatch(
    receipt: &Receipt,
    asset: Address,
    from: Address,
    to: Address,
    value: U256,
) -> Option<Rejection> {
    let transfer_topic = keccak256("Transfer(address,address,uint256)".as_bytes());
    let found = receipt.logs.iter().any(|log| {
        let indexed_address = |topic: usize| {
            log.topics
                .get(topic)
                .and_then(|word| word.as_slice().get(12..32))
                .and_then(|part| <[u8; 20]>::try_from(part).ok())
                .map(Address::from)
        };
        let amount = log
            .data
            .get(..32)
            .and_then(|part| <[u8; 32]>::try_from(part).ok())
            .map(U256::from_be_bytes);
        log.address == asset
            && log.topics.first() == Some(&transfer_topic)
            && indexed_address(1) == Some(from)
            && indexed_address(2) == Some(to)
            && amount == Some(value)
    });
    (!found).then(|| Rejection::new(&ExactEvmError::TransferEventMismatch))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::Log;

    #[test]
    fn missing_transfer_event_produces_the_observe_error_code() {
        let receipt = Receipt {
            status: true,
            from: Address::ZERO,
            to: Some(Address::ZERO),
            block_number: 1,
            logs: Vec::<Log>::new(),
        };
        let rejection = transfer_event_mismatch(
            &receipt,
            Address::ZERO,
            Address::ZERO,
            Address::ZERO,
            U256::ZERO,
        );
        assert_eq!(
            rejection.map(|r| r.code().to_owned()),
            Some(ExactEvmError::TransferEventMismatch.as_str().to_owned())
        );
    }
}

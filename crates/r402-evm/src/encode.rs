//! Chain-call encodings shared by every role.
//!
//! These pure calldata constructors live outside the role features because
//! buyers, servers and facilitators all encode the same contract reads.

use alloy_primitives::{Address, Bytes, keccak256};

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

#[cfg(any(feature = "client", feature = "facilitator"))]
use alloy_sol_types::SolValue;

#[cfg(any(feature = "client", feature = "facilitator"))]
pub(crate) fn allowance(owner: Address, spender: Address) -> Bytes {
    call(
        selector("allowance(address,address)"),
        &(owner, spender).abi_encode_params(),
    )
}

#[cfg(any(feature = "client", feature = "facilitator"))]
pub(crate) fn eip2612_nonces(owner: Address) -> Bytes {
    call(selector("nonces(address)"), &(owner,).abi_encode_params())
}

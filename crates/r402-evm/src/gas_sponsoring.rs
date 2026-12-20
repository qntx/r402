//! EIP-2612 gas-sponsoring verification shared by the exact and upto
//! facilitator paths.
//!
//! When a permit2 payload carries complete `eip2612GasSponsoring` extension
//! data, verification validates the permit piecewise — wire format, field
//! binding, the asset's IERC20Permit surface and the signature recovery —
//! before simulating the proxy's `settleWithPermit`. The piecewise checks
//! are required because the proxy tolerates a failed permit: a payer whose
//! allowance already exists would settle even with a bogus permit, so the
//! simulation alone cannot prove what the specification mandates
//! (EXT-EIP2612GAS-003/004). r402 does not implement the
//! `erc20ApprovalGasSponsoring` extension; its data is ignored and the
//! payload takes the plain permit2 path.

use alloy_primitives::{Address, B256, Bytes, U256, keccak256};
use alloy_sol_types::SolValue;
use r402_core::error::{ErrorCode, Fault, Rejection};
use r402_extensions::eip2612_gas::{self, Eip2612GasError, Eip2612GasSponsoringInfo};

use crate::networks::{MULTICALL3, PERMIT2};
use crate::provider::{CallOutcome, CallRequest, Provider};
use crate::signature::EcdsaSignature;

/// A validated EIP-2612 permit ready for `settleWithPermit` encoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Eip2612Permit {
    /// Approval value, equal to the Permit2 permitted amount.
    pub(crate) value: U256,
    /// Permit expiry timestamp.
    pub(crate) deadline: U256,
    /// Signature component.
    pub(crate) r: B256,
    /// Signature component.
    pub(crate) s: B256,
    /// Recovery id in contract notation, 27 or 28.
    pub(crate) v: u8,
}

fn rejection(code: &impl r402_core::error::AsErrorCode, payer: Address) -> Rejection {
    Rejection::new(code).with_payer(payer.to_string())
}

fn not_implementing(payer: Address) -> Rejection {
    Rejection::new(&ErrorCode::InvalidPayload)
        .with_message("asset does not implement IERC20Permit")
        .with_payer(payer.to_string())
}

fn not_recovering(payer: Address) -> Rejection {
    Rejection::new(&ErrorCode::InvalidPayload)
        .with_message("eip2612 permit signature does not recover to from")
        .with_payer(payer.to_string())
}

fn parse_u256(decimal: &str) -> Option<U256> {
    decimal.parse().ok()
}

/// The pure validation phase: wire format, field binding against the
/// settlement context and the amount equality the proxy enforces through
/// `Permit2612AmountMismatch`. Deadline ordering uses `not_before`, the
/// earliest acceptable instant.
pub(crate) fn validate_pure(
    info: &Eip2612GasSponsoringInfo,
    payer: Address,
    asset: Address,
    permitted_amount: U256,
    not_before: u64,
) -> Result<(Eip2612Permit, U256), Rejection> {
    if eip2612_gas::validate_format(info).is_err() {
        return Err(rejection(&Eip2612GasError::InvalidExtensionFormat, payer));
    }
    if let Err(error) =
        eip2612_gas::validate_fields(info, &payer.to_string(), &asset.to_string(), not_before)
    {
        return Err(rejection(&error, payer));
    }
    let (Some(value), Some(nonce), Some(deadline)) = (
        parse_u256(&info.amount),
        parse_u256(&info.nonce),
        parse_u256(&info.deadline),
    ) else {
        return Err(rejection(&Eip2612GasError::InvalidExtensionFormat, payer));
    };
    if value != permitted_amount {
        return Err(rejection(&Eip2612GasError::AmountMismatch, payer));
    }
    let signature_bytes = info
        .signature
        .parse::<Bytes>()
        .map_err(|_| rejection(&Eip2612GasError::InvalidExtensionFormat, payer))?;
    let signature = EcdsaSignature::parse(&signature_bytes)
        .map_err(|_| rejection(&Eip2612GasError::InvalidExtensionFormat, payer))?;
    Ok((
        Eip2612Permit {
            value,
            deadline,
            r: signature.r32(),
            s: signature.s32(),
            v: signature.normalised_v(),
        },
        nonce,
    ))
}

/// Reads the asset's `DOMAIN_SEPARATOR()` and `nonces(owner)` in one
/// Multicall3 `aggregate3` roundtrip. Either call failing or returning other
/// than one 32-byte word proves the asset does not implement IERC20Permit.
async fn read_permit_surface(
    provider: &dyn Provider,
    asset: Address,
    owner: Address,
    caller: Option<Address>,
) -> Result<Result<B256, ()>, Fault> {
    let calls = vec![
        (asset, true, crate::settle::domain_separator()),
        (asset, true, crate::settle::eip2612_nonces(owner)),
    ];
    let outcome = provider
        .call(&CallRequest {
            from: caller,
            to: MULTICALL3,
            data: crate::settle::multicall3_aggregate3(calls),
        })
        .await?;
    let CallOutcome::Success(bytes) = outcome else {
        return Ok(Err(()));
    };
    let Ok((results,)) = <(Vec<(bool, Bytes)>,)>::abi_decode_params(&bytes) else {
        return Ok(Err(()));
    };
    let word = |index: usize| {
        results
            .get(index)
            .filter(|(success, data)| *success && data.len() == 32)
            .and_then(|(_, data)| <[u8; 32]>::try_from(data.as_ref()).ok())
    };
    match (word(0), word(1)) {
        (Some(domain), Some(_nonces)) => Ok(Ok(B256::from(domain))),
        _ => Ok(Err(())),
    }
}

/// The EIP-712 digest the token recomputes in `permit`: the domain separator
/// is read on-chain rather than reconstructed, so no domain `name` or
/// `version` knowledge is required.
pub(crate) fn permit_digest(
    domain_separator: &B256,
    owner: Address,
    value: U256,
    nonce: U256,
    deadline: U256,
) -> B256 {
    let typehash = keccak256(
        b"Permit(address owner,address spender,uint256 value,uint256 nonce,uint256 deadline)",
    );
    let struct_hash =
        keccak256((typehash, owner, PERMIT2, value, nonce, deadline).abi_encode_params());
    let mut data = Vec::with_capacity(2 + 32 + 32);
    data.extend_from_slice(&[0x19, 0x01]);
    data.extend_from_slice(domain_separator.as_slice());
    data.extend_from_slice(struct_hash.as_slice());
    keccak256(data)
}

/// Verifies one extracted extension info for the permit2 settlement context
/// and returns the permit ready for `settleWithPermit` encoding.
///
/// The order is the specification's: format and field binding first, then
/// the asset's IERC20Permit surface, then the signature recovery. The
/// low-s canonicalness alloy enforces is part of the recovery step. Nothing
/// here simulates; the caller simulates `settleWithPermit` afterwards.
pub(crate) async fn verify_extension(
    provider: &dyn Provider,
    info: &Eip2612GasSponsoringInfo,
    payer: Address,
    asset: Address,
    permitted_amount: U256,
    not_before: u64,
    caller: Option<Address>,
) -> Result<Result<Eip2612Permit, Rejection>, Fault> {
    let (permit, nonce) = match validate_pure(info, payer, asset, permitted_amount, not_before) {
        Ok(parts) => parts,
        Err(rejection) => return Ok(Err(rejection)),
    };
    let domain_separator = match read_permit_surface(provider, asset, payer, caller).await? {
        Ok(domain_separator) => domain_separator,
        Err(()) => return Ok(Err(not_implementing(payer))),
    };
    let digest = permit_digest(
        &domain_separator,
        payer,
        permit.value,
        nonce,
        permit.deadline,
    );
    let signature = EcdsaSignature {
        r: U256::from_be_bytes(permit.r.0),
        s: U256::from_be_bytes(permit.s.0),
        v: permit.v,
    };
    if !signature.is_low_s() || signature.recover_address(&digest) != Some(payer) {
        return Ok(Err(not_recovering(payer)));
    }
    Ok(Ok(permit))
}

/// The first unix instant the extension's permit is invalid, for the
/// ledger validity window: token `permit()` deadlines are inclusive on
/// chain (`block.timestamp <= deadline`), so the first invalid instant is
/// the second after the deadline, mirroring the Permit2 deadline handling.
/// Unparseable deadlines saturate: verification rejects them long before
/// they reach preparation.
pub(crate) fn permit_valid_until(info: &Eip2612GasSponsoringInfo) -> u64 {
    eip2612_gas::decimal_u64_saturating(&info.deadline).saturating_add(1)
}

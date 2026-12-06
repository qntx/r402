//! Signature parsing and classification.
//!
//! A signature is either a plain 65-byte ECDSA signature, opaque contract
//! signature bytes, or an ERC-6492 wrapper. ERC-6492 deployment data is
//! decoded only within the wire size bound; malformed wrappers are signature
//! failures, never panics.

use alloy_primitives::{Address, B256, Bytes, U256, uint};
use alloy_sol_types::SolValue;

use crate::networks::ERC6492_MAGIC;

const SECP256K1N_HALF: U256 =
    uint!(0x7fffffffffffffffffffffffffffffff5d576e7357a4501ddfe92f46681b20a0_U256);

/// A parsed 65-byte ECDSA signature with parity normalised to 27/28 for
/// on-chain use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EcdsaSignature {
    /// `r` value.
    pub r: U256,
    /// `s` value.
    pub s: U256,
    /// `v` in Ethereum contract notation, 27 or 28.
    pub v: u8,
}

impl EcdsaSignature {
    /// Parses a 65-byte `r || s || v` signature accepting `v` 0/1/27/28.
    ///
    /// # Errors
    ///
    /// [`SignatureShapeError::InvalidV`] for any other recovery id.
    pub fn parse(bytes: &[u8]) -> Result<Self, SignatureShapeError> {
        if bytes.len() != 65 {
            return Err(SignatureShapeError::InvalidLength);
        }
        let r_bytes = bytes
            .get(..32)
            .and_then(|part| <[u8; 32]>::try_from(part).ok())
            .ok_or(SignatureShapeError::InvalidLength)?;
        let s_bytes = bytes
            .get(32..64)
            .and_then(|part| <[u8; 32]>::try_from(part).ok())
            .ok_or(SignatureShapeError::InvalidLength)?;
        let raw_v = bytes
            .get(64)
            .copied()
            .ok_or(SignatureShapeError::InvalidLength)?;
        let parity = match raw_v {
            0 | 27 => false,
            1 | 28 => true,
            _ => return Err(SignatureShapeError::InvalidV),
        };
        Ok(Self {
            r: U256::from_be_bytes(r_bytes),
            s: U256::from_be_bytes(s_bytes),
            v: if parity { 28 } else { 27 },
        })
    }

    /// Whether `s` is canonical under EIP-2 (`s <= n/2`).
    #[must_use]
    pub fn is_low_s(&self) -> bool {
        self.s <= SECP256K1N_HALF
    }

    /// `v` normalised to 27 or 28.
    #[must_use]
    pub const fn normalised_v(&self) -> u8 {
        self.v
    }

    /// `r` as bytes32.
    #[must_use]
    pub fn r32(&self) -> B256 {
        B256::from(self.r.to_be_bytes::<32>())
    }

    /// `s` as bytes32.
    #[must_use]
    pub fn s32(&self) -> B256 {
        B256::from(self.s.to_be_bytes::<32>())
    }

    /// Canonical 65-byte encoding with `v` 27/28.
    #[must_use]
    pub fn normalised_bytes(&self) -> Bytes {
        let mut out = Vec::with_capacity(65);
        out.extend_from_slice(&self.r.to_be_bytes::<32>());
        out.extend_from_slice(&self.s.to_be_bytes::<32>());
        out.push(self.v);
        Bytes::from(out)
    }

    /// Recovers the signer address of `digest`.
    #[must_use]
    pub fn recover_address(&self, digest: &B256) -> Option<Address> {
        let signature = alloy_primitives::Signature::new(self.r, self.s, self.v == 28);
        signature.recover_address_from_prehash(digest).ok()
    }
}

/// ERC-6492 deployment wrapper.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Erc6492Signature {
    /// Factory called to deploy the counterfactual wallet.
    pub factory: Address,
    /// Factory calldata.
    pub factory_calldata: Bytes,
    /// Inner wallet signature.
    pub inner: Bytes,
}

/// Signature classification after removing any ERC-6492 wrapper.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClassifiedSignature {
    /// Plain 65-byte ECDSA.
    Ecdsa(EcdsaSignature),
    /// Opaque bytes interpreted by a deployed contract wallet.
    Contract(Bytes),
    /// ERC-6492 counterfactual deployment wrapper.
    Erc6492(Erc6492Signature),
}

/// Why signature structure parsing failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SignatureShapeError {
    /// A plain ECDSA signature was not 65 bytes long.
    #[error("ECDSA signature must be 65 bytes")]
    InvalidLength,
    /// The recovery id is not 0, 1, 27 or 28.
    #[error("ECDSA recovery id must be 0, 1, 27 or 28")]
    InvalidV,
    /// The ERC-6492 suffix is present but its ABI payload is malformed.
    #[error("malformed ERC-6492 signature wrapper")]
    MalformedErc6492,
}

/// Classifies signature bytes.
///
/// A 65-byte signature with a valid recovery id is an ECDSA candidate.
/// Every other unwrapped shape is opaque contract-defined bytes until the
/// payer's deployment status is known; in particular, a contract wallet may
/// use a 65-byte encoding whose final byte is not an ECDSA recovery id.
///
/// # Errors
///
/// [`SignatureShapeError::MalformedErc6492`] for a malformed ERC-6492 wrapper.
pub fn classify(bytes: &Bytes) -> Result<ClassifiedSignature, SignatureShapeError> {
    if has_erc6492_suffix(bytes) {
        let end = bytes.len().saturating_sub(32);
        let encoded = bytes
            .get(..end)
            .ok_or(SignatureShapeError::MalformedErc6492)?;
        let (factory, calldata, inner) = <(Address, Bytes, Bytes)>::abi_decode_params(encoded)
            .map_err(|_| SignatureShapeError::MalformedErc6492)?;
        return Ok(ClassifiedSignature::Erc6492(Erc6492Signature {
            factory,
            factory_calldata: calldata,
            inner,
        }));
    }
    if bytes.len() == 65
        && let Ok(signature) = EcdsaSignature::parse(bytes)
    {
        return Ok(ClassifiedSignature::Ecdsa(signature));
    }
    Ok(ClassifiedSignature::Contract(bytes.clone()))
}

#[cfg(feature = "facilitator")]
pub(crate) fn has_high_s_ecdsa_shape(bytes: &[u8]) -> bool {
    if bytes.len() != 65 {
        return false;
    }
    let Some(s_bytes) = bytes
        .get(32..64)
        .and_then(|part| <[u8; 32]>::try_from(part).ok())
    else {
        return false;
    };
    U256::from_be_bytes(s_bytes) > SECP256K1N_HALF
}

/// Whether the bytes end with the ERC-6492 magic suffix.
#[must_use]
pub fn has_erc6492_suffix(bytes: &[u8]) -> bool {
    bytes.len() >= 32 && bytes.ends_with(ERC6492_MAGIC.as_slice())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sig(v: u8) -> Vec<u8> {
        let mut out = vec![1; 64];
        out.push(v);
        out
    }

    /// req: CORE-128
    #[test]
    fn v_zero_one_twentyseven_twentyeight_are_normalised() {
        for (input, output) in [(0, 27), (1, 28), (27, 27), (28, 28)] {
            let parsed = EcdsaSignature::parse(&sig(input)).unwrap();
            assert_eq!(parsed.normalised_v(), output);
            assert_eq!(parsed.normalised_bytes().len(), 65);
        }
    }

    #[test]
    fn invalid_v_and_high_s_are_detected() {
        assert_eq!(
            EcdsaSignature::parse(&sig(2)),
            Err(SignatureShapeError::InvalidV)
        );
        let mut high = sig(27);
        for byte in high.iter_mut().take(64).skip(32) {
            *byte = 0xff;
        }
        assert!(!EcdsaSignature::parse(&high).unwrap().is_low_s());
    }

    #[test]
    fn sixty_four_byte_signature_is_contract_bytes() {
        assert_eq!(
            classify(&Bytes::from(vec![7; 64])).unwrap(),
            ClassifiedSignature::Contract(Bytes::from(vec![7; 64]))
        );
    }

    #[test]
    fn sixtyfive_byte_non_ecdsa_encoding_remains_contract_bytes() {
        let bytes = Bytes::from(sig(2));
        assert_eq!(
            classify(&bytes).unwrap(),
            ClassifiedSignature::Contract(bytes)
        );
    }

    #[test]
    fn erc6492_wrapper_decodes_and_malformed_wrapper_fails() {
        let factory = Address::ZERO;
        let calldata = Bytes::from(vec![1, 2, 3]);
        let inner = Bytes::from(vec![4; 65]);
        let mut encoded = (factory, calldata.clone(), inner.clone()).abi_encode_params();
        encoded.extend_from_slice(ERC6492_MAGIC.as_slice());
        assert_eq!(
            classify(&Bytes::from(encoded)).unwrap(),
            ClassifiedSignature::Erc6492(Erc6492Signature {
                factory,
                factory_calldata: calldata,
                inner,
            })
        );
        let mut malformed = vec![1, 2, 3];
        malformed.extend_from_slice(ERC6492_MAGIC.as_slice());
        assert_eq!(
            classify(&Bytes::from(malformed)),
            Err(SignatureShapeError::MalformedErc6492)
        );
    }
}

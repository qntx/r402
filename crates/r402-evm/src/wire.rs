//! Strict exact-EVM wire types.
//!
//! Payload decoding is guided by the asset transfer method resolved from the
//! server's authoritative requirements. Integers are decimal strings,
//! addresses follow viem's checksum rule (all-lower and all-upper accepted,
//! mixed case must be valid EIP-55), and serialisation is canonical: EIP-55
//! addresses, decimal integers without leading zeros and lowercase hex.
//! Unknown object keys are ignored.

use std::str::FromStr;

use alloy_primitives::{Address, B256, Bytes, U256, keccak256};
use alloy_sol_types::SolValue;
use r402_core::error::{ErrorCode, Rejection};
use serde_json::{Map, Value};

use crate::error::ExactEvmError;

/// Longest EIP-712 domain `name` or `version`.
///
/// Token domain strings are short human-readable values; 128 bytes leaves
/// ample room while keeping requirements decoding bounded.
pub const MAX_DOMAIN_BYTES: usize = 128;

/// Largest signature accepted in a payload, in bytes.
///
/// ERC-6492 wrappers carry factory calldata in addition to an inner
/// signature. 16 KiB covers realistic deployment calldata while bounding the
/// network-reachable allocation.
pub const MAX_SIGNATURE_BYTES: usize = 16 * 1024;

type Object = Map<String, Value>;

/// The asset transfer method of an exact EVM payment.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum AssetTransferMethod {
    /// EIP-3009 `transferWithAuthorization`.
    #[default]
    Eip3009,
    /// Permit2 through the canonical exact proxy.
    Permit2,
}

impl AssetTransferMethod {
    /// The wire string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Eip3009 => "eip3009",
            Self::Permit2 => "permit2",
        }
    }

    /// Parses a wire string.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "eip3009" => Some(Self::Eip3009),
            "permit2" => Some(Self::Permit2),
            _ => None,
        }
    }
}

/// The exact-EVM keys of `PaymentRequirements.extra`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExactEvmExtra {
    /// Explicit transfer method; absent means EIP-3009.
    pub asset_transfer_method: Option<AssetTransferMethod>,
    /// EIP-712 domain name.
    pub name: Option<String>,
    /// EIP-712 domain version.
    pub version: Option<String>,
}

impl ExactEvmExtra {
    /// Decodes the exact-EVM keys of a requirements `extra` object.
    ///
    /// # Errors
    ///
    /// A rejection with `invalid_payment_requirements` when a known key is
    /// wrongly typed, an unknown transfer method is present, or a domain
    /// string exceeds [`MAX_DOMAIN_BYTES`].
    pub fn decode(extra: Option<&Object>) -> Result<Self, Rejection> {
        let invalid = |message: &'static str| {
            Rejection::new(&ErrorCode::InvalidPaymentRequirements).with_message(message)
        };
        let Some(extra) = extra else {
            return Ok(Self::default());
        };
        let method = match extra.get("assetTransferMethod") {
            None | Some(Value::Null) => None,
            Some(Value::String(value)) => Some(
                AssetTransferMethod::parse(value)
                    .ok_or_else(|| invalid("unsupported assetTransferMethod"))?,
            ),
            Some(_) => return Err(invalid("assetTransferMethod must be a string")),
        };
        let text = |key: &'static str| -> Result<Option<String>, Rejection> {
            match extra.get(key) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::String(value)) if value.len() <= MAX_DOMAIN_BYTES => {
                    Ok(Some(value.clone()))
                }
                Some(Value::String(_)) => Err(invalid("EIP-712 domain string is too long")),
                Some(_) => Err(invalid("EIP-712 domain value must be a string")),
            }
        };
        Ok(Self {
            asset_transfer_method: method,
            name: text("name")?,
            version: text("version")?,
        })
    }

    /// The transfer method, defaulting to EIP-3009 when absent.
    #[must_use]
    pub fn method(&self) -> AssetTransferMethod {
        self.asset_transfer_method.unwrap_or_default()
    }

    /// Whether the EIP-712 domain required by EIP-3009 is complete.
    #[must_use]
    pub const fn has_eip712_domain(&self) -> bool {
        self.name.is_some() && self.version.is_some()
    }

    /// Canonical extra keys for serialisation.
    #[must_use]
    pub fn to_object(&self) -> Object {
        let mut out = Object::new();
        if let Some(method) = self.asset_transfer_method {
            out.insert(
                "assetTransferMethod".to_owned(),
                Value::String(method.as_str().to_owned()),
            );
        }
        if let Some(name) = &self.name {
            out.insert("name".to_owned(), Value::String(name.clone()));
        }
        if let Some(version) = &self.version {
            out.insert("version".to_owned(), Value::String(version.clone()));
        }
        out
    }
}

/// The upto-EVM keys of `PaymentRequirements.extra`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UptoEvmExtra {
    /// Explicit transfer method as written; absent means Permit2.
    pub asset_transfer_method: Option<String>,
    /// Facilitator account bound into the Permit2 witness.
    pub facilitator_address: Option<Address>,
    /// EIP-712 domain name, used by the EIP-2612 gas-sponsoring extension.
    pub name: Option<String>,
    /// EIP-712 domain version, used by the EIP-2612 gas-sponsoring extension.
    pub version: Option<String>,
}

#[cfg(any(feature = "client", feature = "server", feature = "facilitator"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UptoMethod {
    Permit2,
    Eip3009,
    Unknown,
}

impl UptoEvmExtra {
    /// Decodes the upto-EVM keys of a requirements `extra` object.
    ///
    /// An unknown transfer-method string is retained rather than rejected:
    /// it is a valid requirements object whose method the mechanism does not
    /// support, and verification must answer with the upto scheme error.
    /// Wrongly typed keys remain malformed requirements.
    ///
    /// # Errors
    ///
    /// A rejection with `invalid_payment_requirements` when a known key is
    /// wrongly typed, an address is malformed, or a domain string exceeds
    /// [`MAX_DOMAIN_BYTES`].
    pub fn decode(extra: Option<&Object>) -> Result<Self, Rejection> {
        let invalid = |message: &'static str| {
            Rejection::new(&ErrorCode::InvalidPaymentRequirements).with_message(message)
        };
        let Some(extra) = extra else {
            return Ok(Self::default());
        };
        let method = match extra.get("assetTransferMethod") {
            None | Some(Value::Null) => None,
            Some(Value::String(value)) => Some(value.clone()),
            Some(_) => return Err(invalid("assetTransferMethod must be a string")),
        };
        let facilitator_address = match extra.get("facilitatorAddress") {
            None | Some(Value::Null) => None,
            Some(Value::String(value)) => {
                Some(address(value).map_err(|_| invalid("facilitatorAddress must be an address"))?)
            }
            Some(_) => return Err(invalid("facilitatorAddress must be a string")),
        };
        let text = |key: &'static str| -> Result<Option<String>, Rejection> {
            match extra.get(key) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::String(value)) if value.len() <= MAX_DOMAIN_BYTES => {
                    Ok(Some(value.clone()))
                }
                Some(Value::String(_)) => Err(invalid("EIP-712 domain string is too long")),
                Some(_) => Err(invalid("EIP-712 domain value must be a string")),
            }
        };
        Ok(Self {
            asset_transfer_method: method,
            facilitator_address,
            name: text("name")?,
            version: text("version")?,
        })
    }

    /// The resolved transfer method, defaulting to Permit2 when absent.
    #[cfg(any(feature = "client", feature = "server", feature = "facilitator"))]
    pub(crate) fn method(&self) -> UptoMethod {
        match self.asset_transfer_method.as_deref() {
            None | Some("permit2") => UptoMethod::Permit2,
            Some("eip3009") => UptoMethod::Eip3009,
            Some(_) => UptoMethod::Unknown,
        }
    }

    /// Canonical extra keys for serialisation.
    #[must_use]
    pub fn to_object(&self) -> Object {
        let mut out = Object::new();
        if let Some(method) = &self.asset_transfer_method {
            out.insert(
                "assetTransferMethod".to_owned(),
                Value::String(method.clone()),
            );
        }
        if let Some(address) = self.facilitator_address {
            out.insert(
                "facilitatorAddress".to_owned(),
                Value::String(address.to_string()),
            );
        }
        if let Some(name) = &self.name {
            out.insert("name".to_owned(), Value::String(name.clone()));
        }
        if let Some(version) = &self.version {
            out.insert("version".to_owned(), Value::String(version.clone()));
        }
        out
    }
}

/// EIP-3009 authorization parameters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Eip3009Authorization {
    /// Payer.
    pub from: Address,
    /// Recipient.
    pub to: Address,
    /// Amount in atomic units.
    pub value: U256,
    /// Unix timestamp after which the authorization is valid.
    pub valid_after: U256,
    /// Unix timestamp at which the authorization expires.
    pub valid_before: U256,
    /// Random 32-byte replay nonce.
    pub nonce: B256,
}

/// An EIP-3009 payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Eip3009Payload {
    /// Signature bytes, possibly an ERC-6492 wrapper.
    pub signature: Bytes,
    /// Signed authorization.
    pub authorization: Eip3009Authorization,
}

/// Permit2 token permission.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TokenPermissions {
    /// Token contract.
    pub token: Address,
    /// Amount in atomic units.
    pub amount: U256,
}

/// Permit2 witness data binding the recipient.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Permit2Witness {
    /// Recipient.
    pub to: Address,
    /// Unix timestamp after which the payment is valid.
    pub valid_after: U256,
}

/// Permit2 authorization parameters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Permit2Authorization {
    /// Permitted token and amount.
    pub permitted: TokenPermissions,
    /// Payer.
    pub from: Address,
    /// Spender, which must be the exact proxy.
    pub spender: Address,
    /// Permit2 unordered nonce.
    pub nonce: U256,
    /// Expiry timestamp.
    pub deadline: U256,
    /// Receiver-binding witness.
    pub witness: Permit2Witness,
}

/// A Permit2 payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Permit2Payload {
    /// Signature bytes, possibly an ERC-6492 wrapper.
    pub signature: Bytes,
    /// Signed Permit2 authorization.
    pub permit2_authorization: Permit2Authorization,
}

/// A decoded exact-EVM payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExactEvmPayload {
    /// EIP-3009.
    Eip3009(Eip3009Payload),
    /// Permit2.
    Permit2(Permit2Payload),
}

impl ExactEvmPayload {
    /// Decodes `PaymentPayload.payload` for `method`.
    ///
    /// # Errors
    ///
    /// A rejection with `invalid_payload` for malformed or wrongly typed
    /// fields.
    pub fn decode(payload: &Object, method: AssetTransferMethod) -> Result<Self, Rejection> {
        match method {
            AssetTransferMethod::Eip3009 => decode_eip3009(payload).map(Self::Eip3009),
            AssetTransferMethod::Permit2 => decode_permit2(payload).map(Self::Permit2),
        }
    }

    /// The payer address.
    #[must_use]
    pub const fn payer(&self) -> Address {
        match self {
            Self::Eip3009(payload) => payload.authorization.from,
            Self::Permit2(payload) => payload.permit2_authorization.from,
        }
    }

    /// Canonical payload object.
    #[must_use]
    pub fn to_object(&self) -> Object {
        match self {
            Self::Eip3009(payload) => {
                let mut authorization = Object::new();
                authorization.insert(
                    "from".to_owned(),
                    Value::String(payload.authorization.from.to_string()),
                );
                authorization.insert(
                    "to".to_owned(),
                    Value::String(payload.authorization.to.to_string()),
                );
                authorization.insert(
                    "value".to_owned(),
                    Value::String(payload.authorization.value.to_string()),
                );
                authorization.insert(
                    "validAfter".to_owned(),
                    Value::String(payload.authorization.valid_after.to_string()),
                );
                authorization.insert(
                    "validBefore".to_owned(),
                    Value::String(payload.authorization.valid_before.to_string()),
                );
                authorization.insert(
                    "nonce".to_owned(),
                    Value::String(hex_lower(payload.authorization.nonce.as_slice())),
                );
                let mut out = Object::new();
                out.insert(
                    "signature".to_owned(),
                    Value::String(hex_lower(payload.signature.as_ref())),
                );
                out.insert("authorization".to_owned(), Value::Object(authorization));
                out
            }
            Self::Permit2(payload) => {
                let auth = &payload.permit2_authorization;
                let mut permitted = Object::new();
                permitted.insert(
                    "token".to_owned(),
                    Value::String(auth.permitted.token.to_string()),
                );
                permitted.insert(
                    "amount".to_owned(),
                    Value::String(auth.permitted.amount.to_string()),
                );
                let mut witness = Object::new();
                witness.insert("to".to_owned(), Value::String(auth.witness.to.to_string()));
                witness.insert(
                    "validAfter".to_owned(),
                    Value::String(auth.witness.valid_after.to_string()),
                );
                let mut authorization = Object::new();
                authorization.insert("permitted".to_owned(), Value::Object(permitted));
                authorization.insert("from".to_owned(), Value::String(auth.from.to_string()));
                authorization.insert(
                    "spender".to_owned(),
                    Value::String(auth.spender.to_string()),
                );
                authorization.insert("nonce".to_owned(), Value::String(auth.nonce.to_string()));
                authorization.insert(
                    "deadline".to_owned(),
                    Value::String(auth.deadline.to_string()),
                );
                authorization.insert("witness".to_owned(), Value::Object(witness));
                let mut out = Object::new();
                out.insert(
                    "signature".to_owned(),
                    Value::String(hex_lower(payload.signature.as_ref())),
                );
                out.insert(
                    "permit2Authorization".to_owned(),
                    Value::Object(authorization),
                );
                out
            }
        }
    }
}

/// Upto Permit2 witness data binding the recipient and settling facilitator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UptoPermit2Witness {
    /// Recipient.
    pub to: Address,
    /// Facilitator account exclusively authorised to settle.
    pub facilitator: Address,
    /// Unix timestamp after which the payment is valid.
    pub valid_after: U256,
}

/// Upto Permit2 authorization parameters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UptoPermit2Authorization {
    /// Permitted token and maximum amount.
    pub permitted: TokenPermissions,
    /// Payer.
    pub from: Address,
    /// Spender, which must be the upto proxy.
    pub spender: Address,
    /// Permit2 unordered nonce.
    pub nonce: U256,
    /// Expiry timestamp.
    pub deadline: U256,
    /// Recipient- and facilitator-binding witness.
    pub witness: UptoPermit2Witness,
}

/// An upto Permit2 payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UptoPermit2Payload {
    /// Signature bytes; an ERC-6492 envelope is never unwrapped.
    pub signature: Bytes,
    /// Signed Permit2 authorization.
    pub permit2_authorization: UptoPermit2Authorization,
}

impl UptoPermit2Payload {
    /// Decodes an upto Permit2 `PaymentPayload.payload`.
    ///
    /// # Errors
    ///
    /// A rejection with `invalid_payload` for malformed or wrongly typed
    /// fields. Permit2 integer fields are uint256 decimal strings.
    pub fn decode(payload: &Object) -> Result<Self, Rejection> {
        decode_upto_permit2(payload)
    }

    /// The payer address.
    #[must_use]
    pub const fn payer(&self) -> Address {
        self.permit2_authorization.from
    }

    /// Canonical payload object.
    #[must_use]
    pub fn to_object(&self) -> Object {
        let auth = &self.permit2_authorization;
        let mut permitted = Object::new();
        permitted.insert(
            "token".to_owned(),
            Value::String(auth.permitted.token.to_string()),
        );
        permitted.insert(
            "amount".to_owned(),
            Value::String(auth.permitted.amount.to_string()),
        );
        let mut witness = Object::new();
        witness.insert("to".to_owned(), Value::String(auth.witness.to.to_string()));
        witness.insert(
            "facilitator".to_owned(),
            Value::String(auth.witness.facilitator.to_string()),
        );
        witness.insert(
            "validAfter".to_owned(),
            Value::String(auth.witness.valid_after.to_string()),
        );
        let mut authorization = Object::new();
        authorization.insert("permitted".to_owned(), Value::Object(permitted));
        authorization.insert("from".to_owned(), Value::String(auth.from.to_string()));
        authorization.insert(
            "spender".to_owned(),
            Value::String(auth.spender.to_string()),
        );
        authorization.insert("nonce".to_owned(), Value::String(auth.nonce.to_string()));
        authorization.insert(
            "deadline".to_owned(),
            Value::String(auth.deadline.to_string()),
        );
        authorization.insert("witness".to_owned(), Value::Object(witness));
        let mut out = Object::new();
        out.insert(
            "signature".to_owned(),
            Value::String(hex_lower(self.signature.as_ref())),
        );
        out.insert(
            "permit2Authorization".to_owned(),
            Value::Object(authorization),
        );
        out
    }
}

fn decode_upto_permit2(payload: &Object) -> Result<UptoPermit2Payload, Rejection> {
    let signature = signature_bytes(string(payload, "signature")?)?;
    let authorization = object(payload, "permit2Authorization")?;
    let permitted = object(authorization, "permitted")?;
    let witness = object(authorization, "witness")?;
    Ok(UptoPermit2Payload {
        signature,
        permit2_authorization: UptoPermit2Authorization {
            permitted: TokenPermissions {
                token: address(string(permitted, "token")?)?,
                amount: uint256(string(permitted, "amount")?)?,
            },
            from: address(string(authorization, "from")?)?,
            spender: address(string(authorization, "spender")?)?,
            nonce: uint256(string(authorization, "nonce")?)?,
            deadline: uint256(string(authorization, "deadline")?)?,
            witness: UptoPermit2Witness {
                to: address(string(witness, "to")?)?,
                facilitator: address(string(witness, "facilitator")?)?,
                valid_after: uint256(string(witness, "validAfter")?)?,
            },
        },
    })
}

/// An upto EIP-3009 payload.
///
/// The authorization recipient is always the canonical upto ERC-3009 proxy;
/// the recipient, facilitator and chain are committed through the nonce
/// together with `salt`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UptoEip3009Payload {
    /// Signature bytes; ERC-6492 envelopes and compact signatures are
    /// rejected at verification, never unwrapped here.
    pub signature: Bytes,
    /// Signed `ReceiveWithAuthorization` authorization.
    pub authorization: Eip3009Authorization,
    /// Fresh random 32-byte salt committed through the nonce.
    pub salt: B256,
}

impl UptoEip3009Payload {
    /// Decodes an upto EIP-3009 `PaymentPayload.payload`.
    ///
    /// # Errors
    ///
    /// A rejection with `invalid_payload` for malformed or wrongly typed
    /// fields. Integer fields are uint256 decimal strings; `nonce` and `salt`
    /// are hex bytes32.
    pub fn decode(payload: &Object) -> Result<Self, Rejection> {
        decode_upto_eip3009(payload)
    }

    /// The payer address.
    #[must_use]
    pub const fn payer(&self) -> Address {
        self.authorization.from
    }

    /// Canonical payload object.
    #[must_use]
    pub fn to_object(&self) -> Object {
        let auth = &self.authorization;
        let mut authorization = Object::new();
        authorization.insert("from".to_owned(), Value::String(auth.from.to_string()));
        authorization.insert("to".to_owned(), Value::String(auth.to.to_string()));
        authorization.insert(
            "value".to_owned(),
            Value::String(auth.value.to_string()),
        );
        authorization.insert(
            "validAfter".to_owned(),
            Value::String(auth.valid_after.to_string()),
        );
        authorization.insert(
            "validBefore".to_owned(),
            Value::String(auth.valid_before.to_string()),
        );
        authorization.insert(
            "nonce".to_owned(),
            Value::String(hex_lower(auth.nonce.as_slice())),
        );
        let mut out = Object::new();
        out.insert(
            "signature".to_owned(),
            Value::String(hex_lower(self.signature.as_ref())),
        );
        out.insert("authorization".to_owned(), Value::Object(authorization));
        out.insert(
            "salt".to_owned(),
            Value::String(hex_lower(self.salt.as_slice())),
        );
        out
    }
}

fn decode_upto_eip3009(payload: &Object) -> Result<UptoEip3009Payload, Rejection> {
    let signature = signature_bytes(string(payload, "signature")?)?;
    let authorization = object(payload, "authorization")?;
    Ok(UptoEip3009Payload {
        signature,
        authorization: Eip3009Authorization {
            from: address(string(authorization, "from")?)?,
            to: address(string(authorization, "to")?)?,
            value: uint256(string(authorization, "value")?)?,
            valid_after: uint256(string(authorization, "validAfter")?)?,
            valid_before: uint256(string(authorization, "validBefore")?)?,
            nonce: bytes32(string(authorization, "nonce")?)?,
        },
        salt: bytes32(string(payload, "salt")?)?,
    })
}

/// The EIP-3009 upto nonce commitment of the reference proxy: the chain,
/// token, recipient and bound facilitator are hashed with the payload salt
/// so one authorization settles exactly one payment.
///
/// The typehash string is the contract's `NONCE_TYPEHASH`
/// (`x402UptoERC3009Nonce(uint256 chainId,address token,address payTo,address settler,bytes32 salt)`).
#[must_use]
pub fn upto_eip3009_nonce_commitment(
    chain_id: u64,
    token: Address,
    pay_to: Address,
    settler: Address,
    salt: B256,
) -> B256 {
    let typehash = keccak256(
        b"x402UptoERC3009Nonce(uint256 chainId,address token,address payTo,address settler,bytes32 salt)"
            .as_slice(),
    );
    let encoded = (
        typehash,
        U256::from(chain_id),
        token,
        pay_to,
        settler,
        salt,
    )
        .abi_encode_params();
    keccak256(&encoded)
}

/// A decoded upto-EVM payload.
#[cfg(any(feature = "client", feature = "server", feature = "facilitator"))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum UptoEvmPayload {
    /// EIP-3009 through the canonical upto ERC-3009 proxy.
    Eip3009(UptoEip3009Payload),
    /// Permit2 through the canonical upto Permit2 proxy.
    Permit2(UptoPermit2Payload),
}

#[cfg(any(feature = "client", feature = "server", feature = "facilitator"))]
impl UptoEvmPayload {
    /// Decodes `PaymentPayload.payload` for `method`.
    ///
    /// # Errors
    ///
    /// A rejection with `invalid_payload` for malformed or wrongly typed
    /// fields.
    pub(crate) fn decode(payload: &Object, method: UptoMethod) -> Result<Self, Rejection> {
        match method {
            UptoMethod::Eip3009 => decode_upto_eip3009(payload).map(Self::Eip3009),
            UptoMethod::Permit2 => decode_upto_permit2(payload).map(Self::Permit2),
            UptoMethod::Unknown => Err(invalid_payload("upto asset transfer method is unknown")),
        }
    }

    /// The payer address.
    #[must_use]
    pub(crate) const fn payer(&self) -> Address {
        match self {
            Self::Eip3009(payload) => payload.authorization.from,
            Self::Permit2(payload) => payload.permit2_authorization.from,
        }
    }

    /// Canonical payload object.
    #[must_use]
    #[cfg(test)]
    pub(crate) fn to_object(&self) -> Object {
        match self {
            Self::Eip3009(payload) => payload.to_object(),
            Self::Permit2(payload) => payload.to_object(),
        }
    }
}

fn invalid_payload(message: &'static str) -> Rejection {
    Rejection::new(&ErrorCode::InvalidPayload).with_message(message)
}

fn required<'a>(object: &'a Object, key: &'static str) -> Result<&'a Value, Rejection> {
    match object.get(key) {
        Some(Value::Null) | None => Err(invalid_payload("required payload field is absent")),
        Some(value) => Ok(value),
    }
}

fn object<'a>(object: &'a Object, key: &'static str) -> Result<&'a Object, Rejection> {
    match required(object, key)? {
        Value::Object(value) => Ok(value),
        _ => Err(invalid_payload("payload field must be an object")),
    }
}

fn string<'a>(object: &'a Object, key: &'static str) -> Result<&'a str, Rejection> {
    match required(object, key)? {
        Value::String(value) => Ok(value),
        _ => Err(invalid_payload("payload field must be a string")),
    }
}

fn decode_eip3009(payload: &Object) -> Result<Eip3009Payload, Rejection> {
    let signature = signature_bytes(string(payload, "signature")?)?;
    let authorization = object(payload, "authorization")?;
    Ok(Eip3009Payload {
        signature,
        authorization: Eip3009Authorization {
            from: address(string(authorization, "from")?)?,
            to: address(string(authorization, "to")?)?,
            value: uint256(string(authorization, "value")?)?,
            valid_after: uint256(string(authorization, "validAfter")?)?,
            valid_before: uint256(string(authorization, "validBefore")?)?,
            nonce: bytes32(string(authorization, "nonce")?)?,
        },
    })
}

fn decode_permit2(payload: &Object) -> Result<Permit2Payload, Rejection> {
    let signature = signature_bytes(string(payload, "signature")?)?;
    let authorization = object(payload, "permit2Authorization")?;
    let permitted = object(authorization, "permitted")?;
    let witness = object(authorization, "witness")?;
    Ok(Permit2Payload {
        signature,
        permit2_authorization: Permit2Authorization {
            permitted: TokenPermissions {
                token: address(string(permitted, "token")?)?,
                amount: uint256(string(permitted, "amount")?)?,
            },
            from: address(string(authorization, "from")?)?,
            spender: address(string(authorization, "spender")?)?,
            nonce: uint256(string(authorization, "nonce")?)?,
            deadline: uint256(string(authorization, "deadline")?)?,
            witness: Permit2Witness {
                to: address(string(witness, "to")?)?,
                valid_after: uint256(string(witness, "validAfter")?)?,
            },
        },
    })
}

/// Parses a viem-style address: `0x` plus 40 hex characters, all-lower and
/// all-upper accepted, mixed case checked as EIP-55.
///
/// # Errors
///
/// `invalid_payload` when the input is not such an address.
pub fn address(input: &str) -> Result<Address, Rejection> {
    let Some(body) = input.strip_prefix("0x") else {
        return Err(invalid_payload("address must start with 0x"));
    };
    if body.len() != 40 || !body.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(invalid_payload("address must be 20 hex bytes"));
    }
    let mut letters = body.bytes().filter(u8::is_ascii_alphabetic);
    let has_lower = letters.clone().any(|b| b.is_ascii_lowercase());
    let has_upper = letters.any(|b| b.is_ascii_uppercase());
    let lower = format!("0x{}", body.to_ascii_lowercase());
    let parsed = Address::from_str(&lower).map_err(|_| invalid_payload("invalid address"))?;
    if has_lower && has_upper && input != parsed.to_checksum(None) {
        return Err(invalid_payload("address has an invalid EIP-55 checksum"));
    }
    Ok(parsed)
}

/// Parses a decimal uint256 string of at most 78 digits.
///
/// # Errors
///
/// `invalid_payload` for signs, whitespace, hexadecimal, exponents, empty
/// strings or values above `uint256::MAX`.
pub fn uint256(input: &str) -> Result<U256, Rejection> {
    if input.is_empty() || input.len() > 78 || !input.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid_payload("integer must be decimal ASCII digits"));
    }
    U256::from_str(input).map_err(|_| invalid_payload("integer exceeds uint256"))
}

/// Parses a `0x`-prefixed 32-byte value.
///
/// # Errors
///
/// `invalid_payload` when the value is not exactly 32 bytes of hex.
pub fn bytes32(input: &str) -> Result<B256, Rejection> {
    if input.len() != 66 {
        return Err(invalid_payload("bytes32 must be exactly 32 bytes"));
    }
    let bytes = hex_bytes(input)?;
    Ok(B256::from_slice(bytes.as_ref()))
}

/// Parses a payload signature.
///
/// # Errors
///
/// `invalid_payload` for malformed hex, empty signatures or signatures
/// longer than [`MAX_SIGNATURE_BYTES`].
pub fn signature_bytes(input: &str) -> Result<Bytes, Rejection> {
    if input.len() > 2 + MAX_SIGNATURE_BYTES * 2 {
        return Err(invalid_payload(
            "signature length is outside the accepted bound",
        ));
    }
    let bytes = hex_bytes(input)?;
    if bytes.is_empty() {
        return Err(invalid_payload(
            "signature length is outside the accepted bound",
        ));
    }
    Ok(bytes)
}

fn hex_bytes(input: &str) -> Result<Bytes, Rejection> {
    let Some(body) = input.strip_prefix("0x") else {
        return Err(invalid_payload("hex value must start with 0x"));
    };
    if body.len() % 2 != 0 || !body.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(invalid_payload("malformed hex value"));
    }
    let mut out = Vec::with_capacity(body.len() / 2);
    for &[hi, lo] in body.as_bytes().as_chunks::<2>().0 {
        out.push((hex_value(hi)? << 4) | hex_value(lo)?);
    }
    Ok(Bytes::from(out))
}

fn hex_value(byte: u8) -> Result<u8, Rejection> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err(invalid_payload("malformed hex value")),
    }
}

fn hex_digit(nibble: u8) -> char {
    HEX_DIGITS
        .get(usize::from(nibble))
        .copied()
        .map_or('0', char::from)
}

const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(2 + bytes.len() * 2);
    out.push_str("0x");
    for byte in bytes {
        out.push(hex_digit(byte >> 4));
        out.push(hex_digit(byte & 0x0f));
    }
    out
}

/// Parses a requirements asset or recipient string as an address.
///
/// # Errors
///
/// `invalid_payment_requirements` when the value is not an address.
pub fn requirements_address(input: &str) -> Result<Address, Rejection> {
    address(input).map_err(|_| {
        Rejection::new(&ErrorCode::InvalidPaymentRequirements)
            .with_message("requirements address is invalid")
    })
}

/// Parses a requirements amount as a uint256.
///
/// # Errors
///
/// `invalid_payment_requirements` when the amount does not fit uint256.
pub fn requirements_uint256(input: &str) -> Result<U256, Rejection> {
    uint256(input).map_err(|_| {
        Rejection::new(&ErrorCode::InvalidPaymentRequirements)
            .with_message("requirements amount is not a uint256")
    })
}

/// The missing-domain rejection for EIP-3009 requirements.
#[must_use]
pub fn missing_domain() -> Rejection {
    Rejection::new(&ExactEvmError::MissingEip712Domain)
        .with_message("EIP-3009 requires extra.name and extra.version")
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn sample_eip3009() -> ExactEvmPayload {
        ExactEvmPayload::Eip3009(Eip3009Payload {
            signature: Bytes::from(vec![1; 65]),
            authorization: Eip3009Authorization {
                from: Address::ZERO,
                to: Address::ZERO,
                value: U256::from(10000),
                valid_after: U256::from(10),
                valid_before: U256::from(20),
                nonce: B256::ZERO,
            },
        })
    }

    /// req: SCHEME-EXACT-EVM-001
    /// req: SCHEME-EXACT-EVM-007
    #[test]
    fn method_defaults_and_rejects_unknown_values() {
        assert_eq!(
            ExactEvmExtra::decode(None).unwrap().method(),
            AssetTransferMethod::Eip3009
        );
        let mut extra = Object::new();
        extra.insert(
            "assetTransferMethod".to_owned(),
            Value::String("erc7710".to_owned()),
        );
        let err = ExactEvmExtra::decode(Some(&extra)).unwrap_err();
        assert_eq!(err.code(), "invalid_payment_requirements");
    }

    #[test]
    fn eip3009_domain_limit_and_presence() {
        let mut extra = Object::new();
        extra.insert("name".to_owned(), Value::String("x".repeat(129)));
        assert!(ExactEvmExtra::decode(Some(&extra)).is_err());
        assert!(!ExactEvmExtra::default().has_eip712_domain());
    }

    /// req: CORE-052
    /// req: CORE-053
    /// req: CORE-054
    /// req: CORE-055
    /// req: CORE-056
    /// req: CORE-057
    /// req: CORE-058
    /// req: CORE-059
    /// req: CORE-125
    #[test]
    fn eip3009_round_trip_is_canonical() {
        let payload = sample_eip3009();
        let object = payload.to_object();
        let decoded = ExactEvmPayload::decode(&object, AssetTransferMethod::Eip3009).unwrap();
        assert_eq!(decoded, payload);
        let authorization = object.get("authorization").unwrap().as_object().unwrap();
        assert_eq!(authorization.get("value").unwrap(), "10000");
        assert_eq!(
            authorization.get("nonce").unwrap(),
            &format!("0x{}", "00".repeat(32))
        );
    }

    /// req: SCHEME-EXACT-EVM-004, SCHEME-EXACT-EVM-005, SCHEME-EXACT-EVM-006
    /// req: CORE-052, CORE-053, CORE-054, CORE-055, CORE-056, CORE-057, CORE-058, CORE-059, CORE-125
    #[test]
    fn eip3009_payload_requires_every_field_and_a_32_byte_nonce() {
        let complete = sample_eip3009().to_object();
        assert!(
            ExactEvmPayload::decode(&complete, AssetTransferMethod::Eip3009).is_ok(),
            "complete payload must decode"
        );
        let mut missing_signature = complete.clone();
        missing_signature.remove("signature");
        assert!(ExactEvmPayload::decode(&missing_signature, AssetTransferMethod::Eip3009).is_err());
        let mut missing_authorization = complete.clone();
        missing_authorization.remove("authorization");
        assert!(
            ExactEvmPayload::decode(&missing_authorization, AssetTransferMethod::Eip3009).is_err()
        );
        for field in ["from", "to", "value", "validAfter", "validBefore", "nonce"] {
            let mut object = complete.clone();
            object
                .get_mut("authorization")
                .and_then(Value::as_object_mut)
                .unwrap()
                .remove(field);
            assert!(
                ExactEvmPayload::decode(&object, AssetTransferMethod::Eip3009).is_err(),
                "missing authorization.{field} must be rejected"
            );
        }
        let mut short_nonce = complete.clone();
        short_nonce
            .get_mut("authorization")
            .and_then(Value::as_object_mut)
            .unwrap()
            .insert(
                "nonce".to_owned(),
                Value::String(format!("0x{}", "11".repeat(31))),
            );
        assert!(
            ExactEvmPayload::decode(&short_nonce, AssetTransferMethod::Eip3009).is_err(),
            "a 31-byte nonce must be rejected"
        );
    }

    /// req: SCHEME-EXACT-EVM-023
    /// req: SCHEME-EXACT-EVM-024
    /// req: SCHEME-EXACT-EVM-025
    #[test]
    fn permit2_round_trip_is_canonical() {
        let payload = ExactEvmPayload::Permit2(Permit2Payload {
            signature: Bytes::from(vec![2; 65]),
            permit2_authorization: Permit2Authorization {
                permitted: TokenPermissions {
                    token: Address::ZERO,
                    amount: U256::from(3),
                },
                from: Address::ZERO,
                spender: crate::networks::EXACT_PERMIT2_PROXY,
                nonce: U256::from(4),
                deadline: U256::from(50),
                witness: Permit2Witness {
                    to: Address::ZERO,
                    valid_after: U256::from(2),
                },
            },
        });
        let object = payload.to_object();
        assert_eq!(
            ExactEvmPayload::decode(&object, AssetTransferMethod::Permit2).unwrap(),
            payload
        );
        for field in ["signature", "permit2Authorization"] {
            let mut missing = object.clone();
            missing.remove(field);
            assert!(
                ExactEvmPayload::decode(&missing, AssetTransferMethod::Permit2).is_err(),
                "missing permit2 {field} must be rejected"
            );
        }
    }

    fn sample_upto_permit2() -> UptoPermit2Payload {
        UptoPermit2Payload {
            signature: Bytes::from(vec![3; 65]),
            permit2_authorization: UptoPermit2Authorization {
                permitted: TokenPermissions {
                    token: Address::ZERO,
                    amount: U256::from(10_000_u64),
                },
                from: Address::ZERO,
                spender: crate::networks::UPTO_PERMIT2_PROXY,
                nonce: U256::from(7),
                deadline: U256::from(200),
                witness: UptoPermit2Witness {
                    to: Address::ZERO,
                    facilitator: Address::ZERO,
                    valid_after: U256::from(90),
                },
            },
        }
    }

    /// req: SCHEME-UPTO-EVM-112
    #[test]
    fn upto_method_defaults_to_permit2_and_unknown_methods_survive_decode() {
        assert_eq!(
            UptoEvmExtra::decode(None).unwrap().method(),
            UptoMethod::Permit2
        );
        let mut extra = Object::new();
        extra.insert(
            "assetTransferMethod".to_owned(),
            Value::String("erc7710".to_owned()),
        );
        let decoded = UptoEvmExtra::decode(Some(&extra)).unwrap();
        assert_eq!(decoded.method(), UptoMethod::Unknown);
        extra.insert(
            "assetTransferMethod".to_owned(),
            Value::String("eip3009".to_owned()),
        );
        assert_eq!(
            UptoEvmExtra::decode(Some(&extra)).unwrap().method(),
            UptoMethod::Eip3009
        );
        extra.insert("assetTransferMethod".to_owned(), Value::from(1));
        assert_eq!(
            UptoEvmExtra::decode(Some(&extra)).unwrap_err().code(),
            "invalid_payment_requirements"
        );
    }

    /// req: SCHEME-UPTO-EVM-110
    #[test]
    fn upto_facilitator_extra_validates_addresses_and_round_trips() {
        let facilitator = crate::networks::UPTO_PERMIT2_PROXY;
        let extra = UptoEvmExtra {
            asset_transfer_method: Some("permit2".to_owned()),
            facilitator_address: Some(facilitator),
            name: Some("USDC".to_owned()),
            version: Some("2".to_owned()),
        };
        assert_eq!(
            UptoEvmExtra::decode(Some(&extra.to_object())).unwrap(),
            extra
        );

        let mut bad = Object::new();
        bad.insert(
            "facilitatorAddress".to_owned(),
            Value::String("not-an-address".to_owned()),
        );
        assert_eq!(
            UptoEvmExtra::decode(Some(&bad)).unwrap_err().code(),
            "invalid_payment_requirements"
        );
    }

    /// req: SCHEME-UPTO-EVM-062, SCHEME-UPTO-EVM-063, SCHEME-UPTO-EVM-064
    #[test]
    fn upto_permit2_round_trip_is_canonical_and_complete() {
        let payload = sample_upto_permit2();
        let object = payload.to_object();
        assert_eq!(UptoPermit2Payload::decode(&object).unwrap(), payload);
        let witness = object
            .get("permit2Authorization")
            .and_then(|v| v.get("witness"))
            .and_then(Value::as_object)
            .unwrap();
        assert!(witness.contains_key("facilitator"));
        for field in ["signature", "permit2Authorization"] {
            let mut missing = object.clone();
            missing.remove(field);
            assert!(
                UptoPermit2Payload::decode(&missing).is_err(),
                "missing upto permit2 {field} must be rejected"
            );
        }
    }

    /// req: SCHEME-UPTO-EVM-062
    #[test]
    fn upto_permit2_integer_fields_are_strict_decimal_strings() {
        let mut object = sample_upto_permit2().to_object();
        object
            .get_mut("permit2Authorization")
            .and_then(Value::as_object_mut)
            .unwrap()
            .insert(
                "nonce".to_owned(),
                Value::String(format!("0x{}", "11".repeat(32))),
            );
        assert!(
            UptoPermit2Payload::decode(&object).is_err(),
            "a hex nonce is not the uint256 decimal wire form"
        );
    }

    fn sample_upto_eip3009() -> UptoEip3009Payload {
        UptoEip3009Payload {
            signature: Bytes::from(vec![5; 65]),
            authorization: Eip3009Authorization {
                from: Address::ZERO,
                to: crate::networks::UPTO_ERC3009_PROXY,
                value: U256::from(10_000_u64),
                valid_after: U256::from(90),
                valid_before: U256::from(200),
                nonce: B256::ZERO,
            },
            salt: B256::ZERO,
        }
    }

    /// req: SCHEME-UPTO-EVM-008, SCHEME-UPTO-EVM-011, SCHEME-UPTO-EVM-012
    #[test]
    fn upto_eip3009_round_trip_is_canonical_and_complete() {
        let payload = sample_upto_eip3009();
        let object = payload.to_object();
        assert_eq!(UptoEip3009Payload::decode(&object).unwrap(), payload);
        assert_eq!(
            object.get("salt").unwrap(),
            &format!("0x{}", "00".repeat(32))
        );
        for field in ["signature", "authorization", "salt"] {
            let mut missing = object.clone();
            missing.remove(field);
            assert!(
                UptoEip3009Payload::decode(&missing).is_err(),
                "missing upto eip3009 {field} must be rejected"
            );
        }
        for field in ["from", "to", "value", "validAfter", "validBefore", "nonce"] {
            let mut missing = object.clone();
            missing
                .get_mut("authorization")
                .and_then(Value::as_object_mut)
                .unwrap()
                .remove(field);
            assert!(
                UptoEip3009Payload::decode(&missing).is_err(),
                "missing authorization {field} must be rejected"
            );
        }
    }

    /// req: SCHEME-UPTO-EVM-012, SCHEME-UPTO-EVM-015
    #[test]
    fn upto_eip3009_salt_is_strictly_a_bytes32() {
        for bad in ["0x1234", "1234", &format!("0x{}", "00".repeat(33))] {
            let mut object = sample_upto_eip3009().to_object();
            object.insert("salt".to_owned(), Value::String(bad.to_owned()));
            assert!(
                UptoEip3009Payload::decode(&object).is_err(),
                "salt {bad} must be rejected"
            );
        }
    }

    /// req: SCHEME-UPTO-EVM-017, SCHEME-UPTO-EVM-027
    #[test]
    fn upto_eip3009_nonce_commitment_matches_the_contract_derivation() {
        // Independent foundry derivation (values in this test):
        // cast keccak 'x402UptoERC3009Nonce(uint256 chainId,address token,address payTo,address settler,bytes32 salt)'
        // cast abi-encode 'f(bytes32,uint256,address,address,address,bytes32)' \
        //   0x83c4aa9c6dbce85f98083be3c7d1a239e44782dbde261d32ca7f0c27e49bef11 \
        //   84532 \
        //   0x036CbD53842c5426634e7929541eC2318f3dCF7e \
        //   0x209693Bc6afc0C5328bA36FaF03C514EF312287C \
        //   0x70997970C51812dc3A010C7d01b50e0d17dc79C8 \
        //   0x7070707070707070707070707070707070707070707070707070707070707070
        // cast keccak <encoded>
        let nonce = upto_eip3009_nonce_commitment(
            84532,
            Address::from_str("0x036CbD53842c5426634e7929541eC2318f3dCF7e").unwrap(),
            Address::from_str("0x209693Bc6afc0C5328bA36FaF03C514EF312287C").unwrap(),
            Address::from_str("0x70997970C51812dc3A010C7d01b50e0d17dc79C8").unwrap(),
            B256::from([0x70; 32]),
        );
        assert_eq!(
            nonce,
            B256::from_str("0x71bbb6c94c3d82e1236733a4af842922b5055af874a94428a831f04776b08bcb")
                .unwrap()
        );
    }

    /// req: SCHEME-UPTO-EVM-027
    #[test]
    fn upto_eip3009_nonce_commitment_binds_every_field() {
        let base = upto_eip3009_nonce_commitment(
            84532,
            Address::ZERO,
            Address::ZERO,
            Address::ZERO,
            B256::ZERO,
        );
        for (chain, token, pay_to, settler, salt) in [
            (84531, Address::ZERO, Address::ZERO, Address::ZERO, B256::ZERO),
            (84532, Address::ZERO, Address::ZERO, Address::ZERO, B256::from([1; 32])),
        ] {
            assert_ne!(
                upto_eip3009_nonce_commitment(chain, token, pay_to, settler, salt),
                base,
                "changing one committed input must change the nonce"
            );
        }
        let one = Address::from([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        for (token, pay_to, settler) in [
            (one, Address::ZERO, Address::ZERO),
            (Address::ZERO, one, Address::ZERO),
            (Address::ZERO, Address::ZERO, one),
        ] {
            assert_ne!(
                upto_eip3009_nonce_commitment(84532, token, pay_to, settler, B256::ZERO),
                base,
                "the token, recipient and settler must each be bound"
            );
        }
    }

    /// req: SCHEME-EXACT-EVM-002
    #[test]
    fn spec_scheme_exact_evm_002_hand_repaired_permit2_example_decodes() {
        // SPEC-SCHEME-EXACT-EVM-002 is invalid JSON upstream: this copy removes
        // the inline comment, adds the comma after `accepted`, and removes the
        // trailing comma. No field values are changed.
        let repaired: Value = serde_json::from_str(r#"{
            "x402Version": 2,
            "accepted": {
                "scheme": "exact",
                "network": "eip155:84532",
                "amount": "10000",
                "payTo": "0x209693Bc6afc0C5328bA36FaF03C514EF312287C",
                "maxTimeoutSeconds": 60,
                "asset": "0x036CbD53842c5426634e7929541eC2318f3dCF7e",
                "extra": {
                    "assetTransferMethod": "permit2",
                    "name": "USDC",
                    "version": "2"
                }
            },
            "payload": {
                "signature": "0x2d6a7588d6acca505cbf0d9a4a227e0c52c6c34008c8e8986a1283259764173608a2ce6496642e377d6da8dbbf5836e9bd15092f9ecab05ded3d6293af148b571c",
                "permit2Authorization": {
                    "permitted": {
                        "token": "0x036CbD53842c5426634e7929541eC2318f3dCF7e",
                        "amount": "10000"
                    },
                    "from": "0x857b06519E91e3A54538791bDbb0E22373e36b66",
                    "spender": "0x402085c248EeA27D92E8b30b2C58ed07f9E20001",
                    "nonce": "33247007178036348590600198031289925668252061821958005840077069883511451257277",
                    "deadline": "1740672154",
                    "witness": {
                        "to": "0x209693Bc6afc0C5328bA36FaF03C514EF312287C",
                        "validAfter": "1740672089"
                    }
                }
            }
        }"#)
        .unwrap();
        assert_eq!(
            repaired["accepted"]["extra"]["assetTransferMethod"].as_str(),
            Some("permit2")
        );
        let payload_object = repaired["payload"].as_object().unwrap();
        let decoded =
            ExactEvmPayload::decode(payload_object, AssetTransferMethod::Permit2).unwrap();
        let ExactEvmPayload::Permit2(payload) = decoded else {
            panic!("not a Permit2 payload")
        };
        assert_eq!(
            payload.permit2_authorization.spender,
            crate::networks::EXACT_PERMIT2_PROXY
        );
        assert_eq!(
            payload.permit2_authorization.permitted.amount,
            U256::from(10000)
        );
        assert_eq!(
            payload.permit2_authorization.witness.to.to_string(),
            "0x209693Bc6afc0C5328bA36FaF03C514EF312287C"
        );
    }

    #[test]
    fn addresses_follow_viem_checksum_rules() {
        let checksummed = "0xd8dA6BF26964aF9D7eEd9e03E53415D37aA96045";
        assert!(address(checksummed).is_ok());
        assert!(address(&checksummed.to_ascii_lowercase()).is_ok());
        assert!(address(&checksummed.to_ascii_uppercase().replacen("0X", "0x", 1)).is_ok());
        assert!(address("0xd8dA6BF26964aF9D7eEd9e03E53415D37aA96046").is_err());
    }

    #[test]
    fn integer_and_hex_decoding_is_strict() {
        assert_eq!(uint256("0001").unwrap(), U256::from(1));
        for bad in ["", "+1", " 1", "0x10", "1e3", &"9".repeat(79)] {
            assert!(uint256(bad).is_err(), "{bad:?}");
        }
        assert!(bytes32(&format!("0x{}", "11".repeat(32))).is_ok());
        assert!(bytes32(&format!("0x{}", "11".repeat(31))).is_err());
        assert!(signature_bytes("0x").is_err());
        assert!(signature_bytes("0x0").is_err());
    }

    proptest! {
        #[test]
        fn integer_round_trip(value in proptest::num::u64::ANY) {
            let text = value.to_string();
            prop_assert_eq!(uint256(&text).unwrap(), U256::from(value));
        }

        #[test]
        fn payload_round_trip(value in proptest::num::u64::ANY, nonce in proptest::array::uniform32(proptest::num::u8::ANY)) {
            let payload = ExactEvmPayload::Eip3009(Eip3009Payload {
                signature: Bytes::from(vec![3; 65]),
                authorization: Eip3009Authorization {
                    from: Address::ZERO,
                    to: Address::ZERO,
                    value: U256::from(value),
                    valid_after: U256::from(value),
                    valid_before: U256::from(value),
                    nonce: B256::from(nonce),
                },
            });
            prop_assert_eq!(ExactEvmPayload::decode(&payload.to_object(), AssetTransferMethod::Eip3009).unwrap(), payload);
        }
    }
}

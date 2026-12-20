//! EIP-712 typed data for EIP-3009 and Permit2.
//!
//! Hashes are built with `alloy-sol-types` struct hashing. `to_json` emits
//! the `eth_signTypedData_v4` shape for remote wallets; unsigned integers are
//! decimal strings because several wallet implementations do not accept JSON
//! numbers above the IEEE-754 exact range.

use std::borrow::Cow;

use alloy_primitives::{Address, B256, U256};
use alloy_sol_types::{Eip712Domain, SolStruct};
use r402_core::network::Network;
use serde_json::{Map, Value, json};

use crate::networks;
use crate::wire::{Eip3009Authorization, Permit2Authorization, UptoPermit2Authorization};

mod abi {
    use alloy_sol_types::sol;

    sol! {
        struct TransferWithAuthorization {
            address from;
            address to;
            uint256 value;
            uint256 validAfter;
            uint256 validBefore;
            bytes32 nonce;
        }

        struct ReceiveWithAuthorization {
            address from;
            address to;
            uint256 value;
            uint256 validAfter;
            uint256 validBefore;
            bytes32 nonce;
        }

        struct TokenPermissions {
            address token;
            uint256 amount;
        }

        struct Witness {
            address to;
            uint256 validAfter;
        }

        struct PermitWitnessTransferFrom {
            TokenPermissions permitted;
            address spender;
            uint256 nonce;
            uint256 deadline;
            Witness witness;
        }

        struct Permit {
            address owner;
            address spender;
            uint256 value;
            uint256 nonce;
            uint256 deadline;
        }
    }
}

mod upto_abi {
    use alloy_sol_types::sol;

    sol! {
        struct TokenPermissions {
            address token;
            uint256 amount;
        }

        struct Witness {
            address to;
            address facilitator;
            uint256 validAfter;
        }

        struct PermitWitnessTransferFrom {
            TokenPermissions permitted;
            address spender;
            uint256 nonce;
            uint256 deadline;
            Witness witness;
        }
    }
}

/// One exact-EVM typed-data value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TypedData {
    /// EIP-3009 `TransferWithAuthorization`.
    Eip3009 {
        /// Typed-data domain.
        domain: Eip712Domain,
        /// Authorization message.
        message: Eip3009Authorization,
    },
    /// Permit2 `PermitWitnessTransferFrom`.
    Permit2 {
        /// Typed-data domain.
        domain: Eip712Domain,
        /// Permit2 message.
        message: Permit2Authorization,
    },
    /// Upto Permit2 `PermitWitnessTransferFrom` with a facilitator-bound witness.
    UptoPermit2 {
        /// Typed-data domain.
        domain: Eip712Domain,
        /// Permit2 message.
        message: UptoPermit2Authorization,
    },
    /// EIP-3009 `ReceiveWithAuthorization` used by the upto ERC-3009 method.
    UptoEip3009 {
        /// Typed-data domain.
        domain: Eip712Domain,
        /// Authorization message.
        message: Eip3009Authorization,
    },
    /// EIP-2612 `Permit` in the token domain, signed by buyers for the
    /// `eip2612GasSponsoring` extension.
    Eip2612Permit {
        /// Typed-data domain.
        domain: Eip712Domain,
        /// Permit message.
        message: Eip2612PermitMessage,
    },
}

/// The EIP-2612 `Permit` message: owner grants spender `value` by `deadline`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Eip2612PermitMessage {
    /// Token owner.
    pub owner: Address,
    /// Approved spender, always the canonical Permit2.
    pub spender: Address,
    /// Approval value.
    pub value: U256,
    /// Owner's current EIP-2612 nonce.
    pub nonce: U256,
    /// Expiry timestamp.
    pub deadline: U256,
}

impl TypedData {
    /// Builds EIP-3009 typed data.
    #[must_use]
    pub fn eip3009(
        name: String,
        version: String,
        chain_id: u64,
        asset: Address,
        message: &Eip3009Authorization,
    ) -> Self {
        Self::Eip3009 {
            domain: Eip712Domain::new(
                Some(Cow::Owned(name)),
                Some(Cow::Owned(version)),
                Some(U256::from(chain_id)),
                Some(asset),
                None,
            ),
            message: *message,
        }
    }

    /// Builds Permit2 typed data. The Permit2 domain has no version field.
    #[must_use]
    pub fn permit2(chain_id: u64, message: &Permit2Authorization) -> Self {
        Self::Permit2 {
            domain: Eip712Domain::new(
                Some(Cow::Borrowed("Permit2")),
                None,
                Some(U256::from(chain_id)),
                Some(networks::PERMIT2),
                None,
            ),
            message: *message,
        }
    }

    /// Builds upto Permit2 typed data. The Permit2 domain has no version field.
    #[must_use]
    pub fn upto_permit2(chain_id: u64, message: &UptoPermit2Authorization) -> Self {
        Self::UptoPermit2 {
            domain: Eip712Domain::new(
                Some(Cow::Borrowed("Permit2")),
                None,
                Some(U256::from(chain_id)),
                Some(networks::PERMIT2),
                None,
            ),
            message: *message,
        }
    }

    /// Builds EIP-3009 `ReceiveWithAuthorization` typed data in the token
    /// domain for the upto ERC-3009 method.
    #[must_use]
    pub fn upto_eip3009(
        name: String,
        version: String,
        chain_id: u64,
        asset: Address,
        message: &Eip3009Authorization,
    ) -> Self {
        Self::UptoEip3009 {
            domain: Eip712Domain::new(
                Some(Cow::Owned(name)),
                Some(Cow::Owned(version)),
                Some(U256::from(chain_id)),
                Some(asset),
                None,
            ),
            message: *message,
        }
    }

    /// Builds EIP-2612 `Permit` typed data in the token domain. The domain
    /// `name`/`version` come from the requirements `extra`; the verifying
    /// contract is the asset itself.
    #[must_use]
    pub fn eip2612_permit(
        name: String,
        version: String,
        chain_id: u64,
        asset: Address,
        message: &Eip2612PermitMessage,
    ) -> Self {
        Self::Eip2612Permit {
            domain: Eip712Domain::new(
                Some(Cow::Owned(name)),
                Some(Cow::Owned(version)),
                Some(U256::from(chain_id)),
                Some(asset),
                None,
            ),
            message: *message,
        }
    }

    /// The EIP-712 signing hash.
    #[must_use]
    pub fn signing_hash(&self) -> B256 {
        match self {
            Self::Eip3009 { domain, message } => {
                transfer_struct(message).eip712_signing_hash(domain)
            }
            Self::Permit2 { domain, message } => permit_struct(message).eip712_signing_hash(domain),
            Self::UptoPermit2 { domain, message } => {
                upto_permit_struct(message).eip712_signing_hash(domain)
            }
            Self::UptoEip3009 { domain, message } => {
                receive_struct(message).eip712_signing_hash(domain)
            }
            Self::Eip2612Permit { domain, message } => {
                eip2612_permit_struct(message).eip712_signing_hash(domain)
            }
        }
    }

    /// The `eth_signTypedData_v4` JSON representation.
    #[must_use]
    #[allow(
        clippy::too_many_lines,
        reason = "the JSON shape of each typed-data variant is kept linear and auditable in one function"
    )]
    pub fn to_json(&self) -> Value {
        match self {
            Self::Eip3009 { domain, message } => json!({
                "types": {
                    "EIP712Domain": [
                        {"name":"name","type":"string"},
                        {"name":"version","type":"string"},
                        {"name":"chainId","type":"uint256"},
                        {"name":"verifyingContract","type":"address"}
                    ],
                    "TransferWithAuthorization": [
                        {"name":"from","type":"address"},
                        {"name":"to","type":"address"},
                        {"name":"value","type":"uint256"},
                        {"name":"validAfter","type":"uint256"},
                        {"name":"validBefore","type":"uint256"},
                        {"name":"nonce","type":"bytes32"}
                    ]
                },
                "primaryType": "TransferWithAuthorization",
                "domain": domain_json(domain),
                "message": {
                    "from": message.from.to_string(),
                    "to": message.to.to_string(),
                    "value": message.value.to_string(),
                    "validAfter": message.valid_after.to_string(),
                    "validBefore": message.valid_before.to_string(),
                    "nonce": format!("{:#x}", message.nonce)
                }
            }),
            Self::Permit2 { domain, message } => json!({
                "types": {
                    "EIP712Domain": [
                        {"name":"name","type":"string"},
                        {"name":"chainId","type":"uint256"},
                        {"name":"verifyingContract","type":"address"}
                    ],
                    "PermitWitnessTransferFrom": [
                        {"name":"permitted","type":"TokenPermissions"},
                        {"name":"spender","type":"address"},
                        {"name":"nonce","type":"uint256"},
                        {"name":"deadline","type":"uint256"},
                        {"name":"witness","type":"Witness"}
                    ],
                    "TokenPermissions": [
                        {"name":"token","type":"address"},
                        {"name":"amount","type":"uint256"}
                    ],
                    "Witness": [
                        {"name":"to","type":"address"},
                        {"name":"validAfter","type":"uint256"}
                    ]
                },
                "primaryType": "PermitWitnessTransferFrom",
                "domain": domain_json(domain),
                "message": {
                    "permitted": {
                        "token": message.permitted.token.to_string(),
                        "amount": message.permitted.amount.to_string()
                    },
                    "spender": message.spender.to_string(),
                    "nonce": message.nonce.to_string(),
                    "deadline": message.deadline.to_string(),
                    "witness": {
                        "to": message.witness.to.to_string(),
                        "validAfter": message.witness.valid_after.to_string()
                    }
                }
            }),
            Self::UptoPermit2 { domain, message } => json!({
                "types": {
                    "EIP712Domain": [
                        {"name":"name","type":"string"},
                        {"name":"chainId","type":"uint256"},
                        {"name":"verifyingContract","type":"address"}
                    ],
                    "PermitWitnessTransferFrom": [
                        {"name":"permitted","type":"TokenPermissions"},
                        {"name":"spender","type":"address"},
                        {"name":"nonce","type":"uint256"},
                        {"name":"deadline","type":"uint256"},
                        {"name":"witness","type":"Witness"}
                    ],
                    "TokenPermissions": [
                        {"name":"token","type":"address"},
                        {"name":"amount","type":"uint256"}
                    ],
                    "Witness": [
                        {"name":"to","type":"address"},
                        {"name":"facilitator","type":"address"},
                        {"name":"validAfter","type":"uint256"}
                    ]
                },
                "primaryType": "PermitWitnessTransferFrom",
                "domain": domain_json(domain),
                "message": {
                    "permitted": {
                        "token": message.permitted.token.to_string(),
                        "amount": message.permitted.amount.to_string()
                    },
                    "spender": message.spender.to_string(),
                    "nonce": message.nonce.to_string(),
                    "deadline": message.deadline.to_string(),
                    "witness": {
                        "to": message.witness.to.to_string(),
                        "facilitator": message.witness.facilitator.to_string(),
                        "validAfter": message.witness.valid_after.to_string()
                    }
                }
            }),
            Self::UptoEip3009 { domain, message } => json!({
                "types": {
                    "EIP712Domain": [
                        {"name":"name","type":"string"},
                        {"name":"version","type":"string"},
                        {"name":"chainId","type":"uint256"},
                        {"name":"verifyingContract","type":"address"}
                    ],
                    "ReceiveWithAuthorization": [
                        {"name":"from","type":"address"},
                        {"name":"to","type":"address"},
                        {"name":"value","type":"uint256"},
                        {"name":"validAfter","type":"uint256"},
                        {"name":"validBefore","type":"uint256"},
                        {"name":"nonce","type":"bytes32"}
                    ]
                },
                "primaryType": "ReceiveWithAuthorization",
                "domain": domain_json(domain),
                "message": {
                    "from": message.from.to_string(),
                    "to": message.to.to_string(),
                    "value": message.value.to_string(),
                    "validAfter": message.valid_after.to_string(),
                    "validBefore": message.valid_before.to_string(),
                    "nonce": format!("{:#x}", message.nonce)
                }
            }),
            Self::Eip2612Permit { domain, message } => json!({
                "types": {
                    "EIP712Domain": [
                        {"name":"name","type":"string"},
                        {"name":"version","type":"string"},
                        {"name":"chainId","type":"uint256"},
                        {"name":"verifyingContract","type":"address"}
                    ],
                    "Permit": [
                        {"name":"owner","type":"address"},
                        {"name":"spender","type":"address"},
                        {"name":"value","type":"uint256"},
                        {"name":"nonce","type":"uint256"},
                        {"name":"deadline","type":"uint256"}
                    ]
                },
                "primaryType": "Permit",
                "domain": domain_json(domain),
                "message": {
                    "owner": message.owner.to_string(),
                    "spender": message.spender.to_string(),
                    "value": message.value.to_string(),
                    "nonce": message.nonce.to_string(),
                    "deadline": message.deadline.to_string()
                }
            }),
        }
    }
}

const fn transfer_struct(message: &Eip3009Authorization) -> abi::TransferWithAuthorization {
    abi::TransferWithAuthorization {
        from: message.from,
        to: message.to,
        value: message.value,
        validAfter: message.valid_after,
        validBefore: message.valid_before,
        nonce: message.nonce,
    }
}

const fn receive_struct(message: &Eip3009Authorization) -> abi::ReceiveWithAuthorization {
    abi::ReceiveWithAuthorization {
        from: message.from,
        to: message.to,
        value: message.value,
        validAfter: message.valid_after,
        validBefore: message.valid_before,
        nonce: message.nonce,
    }
}

const fn permit_struct(message: &Permit2Authorization) -> abi::PermitWitnessTransferFrom {
    abi::PermitWitnessTransferFrom {
        permitted: abi::TokenPermissions {
            token: message.permitted.token,
            amount: message.permitted.amount,
        },
        spender: message.spender,
        nonce: message.nonce,
        deadline: message.deadline,
        witness: abi::Witness {
            to: message.witness.to,
            validAfter: message.witness.valid_after,
        },
    }
}

const fn eip2612_permit_struct(message: &Eip2612PermitMessage) -> abi::Permit {
    abi::Permit {
        owner: message.owner,
        spender: message.spender,
        value: message.value,
        nonce: message.nonce,
        deadline: message.deadline,
    }
}

const fn upto_permit_struct(
    message: &UptoPermit2Authorization,
) -> upto_abi::PermitWitnessTransferFrom {
    upto_abi::PermitWitnessTransferFrom {
        permitted: upto_abi::TokenPermissions {
            token: message.permitted.token,
            amount: message.permitted.amount,
        },
        spender: message.spender,
        nonce: message.nonce,
        deadline: message.deadline,
        witness: upto_abi::Witness {
            to: message.witness.to,
            facilitator: message.witness.facilitator,
            validAfter: message.witness.valid_after,
        },
    }
}

fn domain_json(domain: &Eip712Domain) -> Value {
    let mut out = Map::new();
    if let Some(name) = &domain.name {
        out.insert("name".to_owned(), Value::String(name.to_string()));
    }
    if let Some(version) = &domain.version {
        out.insert("version".to_owned(), Value::String(version.to_string()));
    }
    if let Some(chain_id) = domain.chain_id {
        out.insert("chainId".to_owned(), Value::String(chain_id.to_string()));
    }
    if let Some(contract) = domain.verifying_contract {
        out.insert(
            "verifyingContract".to_owned(),
            Value::String(contract.to_string()),
        );
    }
    if let Some(salt) = domain.salt {
        out.insert("salt".to_owned(), Value::String(format!("{salt:#x}")));
    }
    Value::Object(out)
}

/// Builds EIP-3009 typed data from wire values and a network chain id.
///
/// Returns `None` when the network is not a representable `eip155` chain.
#[must_use]
pub fn eip3009_typed_data(
    name: String,
    version: String,
    network: &Network,
    asset: Address,
    authorization: &Eip3009Authorization,
) -> Option<TypedData> {
    networks::chain_id(network)
        .map(|chain_id| TypedData::eip3009(name, version, chain_id, asset, authorization))
}

/// Builds Permit2 typed data from wire values and a network chain id.
///
/// Returns `None` when the network is not a representable `eip155` chain.
#[must_use]
pub fn permit2_typed_data(
    network: &Network,
    authorization: &Permit2Authorization,
) -> Option<TypedData> {
    networks::chain_id(network).map(|chain_id| TypedData::permit2(chain_id, authorization))
}

/// Builds upto Permit2 typed data from wire values and a network chain id.
///
/// Returns `None` when the network is not a representable `eip155` chain.
#[must_use]
pub fn upto_permit2_typed_data(
    network: &Network,
    authorization: &UptoPermit2Authorization,
) -> Option<TypedData> {
    networks::chain_id(network).map(|chain_id| TypedData::upto_permit2(chain_id, authorization))
}

#[cfg(test)]
mod tests {
    use alloy_primitives::{address, b256};

    use super::*;
    use crate::wire::{
        Permit2Witness, TokenPermissions, UptoPermit2Authorization, UptoPermit2Witness,
    };

    fn authorization() -> Eip3009Authorization {
        Eip3009Authorization {
            from: address!("f39Fd6e51aad88F6F4ce6aB8827279cffFb92266"),
            to: address!("209693Bc6afc0C5328bA36FaF03C514EF312287C"),
            value: U256::from(10000),
            valid_after: U256::from(90),
            valid_before: U256::from(200),
            nonce: b256!("f3746613c2d920b5fdabc0856f2aeb2d4f88ee6037b8cc5d04a71a4462f13480"),
        }
    }

    /// req: SCHEME-EXACT-EVM-009, SCHEME-EXACT-EVM-011
    #[test]
    fn eip3009_signing_hash_matches_independent_vector() {
        // Independent foundry derivation (values in this test):
        // cast keccak 'EIP712Domain(string name,string version,uint256 chainId,address verifyingContract)'
        // cast abi-encode 'f(bytes32,bytes32,bytes32,uint256,address)' \
        //   0x8b73c3c69bb8fe3d512ecc4cf759cc79239f7b179b0ffacaa9a75d522b39400f \
        //   $(cast keccak USDC) $(cast keccak 2) 84532 \
        //   0x036CbD53842c5426634e7929541eC2318f3dCF7e
        // cast abi-encode 'f(bytes32,address,address,uint256,uint256,uint256,bytes32)' \
        //   0x7c7c6cdb67a18743f49ec6fa9b35f50d52ed05cbed4cc592e13b44501c1a2267 \
        //   0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266 \
        //   0x209693Bc6afc0C5328bA36FaF03C514EF312287C 10000 90 200 \
        //   0xf3746613c2d920b5fdabc0856f2aeb2d4f88ee6037b8cc5d04a71a4462f13480
        // cast keccak 0x1901<domain-separator><message-hash>
        // The signature in verify.rs was independently produced with:
        // cast wallet sign --data --from-file typed.json \
        //   --private-key 0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80
        let typed = TypedData::eip3009(
            "USDC".to_owned(),
            "2".to_owned(),
            84532,
            address!("036CbD53842c5426634e7929541eC2318f3dCF7e"),
            &authorization(),
        );
        assert_eq!(
            typed.signing_hash(),
            b256!("b98375175f160fc632118b44abede5fc279742220287d128302afb14834a0254")
        );
    }

    /// req: SCHEME-UPTO-EVM-062, SCHEME-UPTO-EVM-063, SCHEME-UPTO-EVM-064
    #[test]
    fn upto_permit2_signing_hash_matches_independent_vector() {
        let message = UptoPermit2Authorization {
            permitted: TokenPermissions {
                token: address!("036CbD53842c5426634e7929541eC2318f3dCF7e"),
                amount: U256::from(10000),
            },
            from: address!("f39Fd6e51aad88F6F4ce6aB8827279cffFb92266"),
            spender: networks::UPTO_PERMIT2_PROXY,
            nonce: U256::from(7),
            deadline: U256::from(200),
            witness: UptoPermit2Witness {
                to: address!("209693Bc6afc0C5328bA36FaF03C514EF312287C"),
                facilitator: address!("70997970C51812dc3A010C7d01b50e0d17dc79C8"),
                valid_after: U256::from(90),
            },
        };
        // Independent derivation with the EIP-712 type strings:
        // Witness(address to,address facilitator,uint256 validAfter)
        // PermitWitnessTransferFrom(TokenPermissions permitted,address spender,uint256 nonce,uint256 deadline,Witness witness)TokenPermissions(address token,uint256 amount)Witness(address to,address facilitator,uint256 validAfter)
        // digest = keccak256(0x1901 || Permit2-domain-separator || message-hash).
        let typed = TypedData::upto_permit2(84532, &message);
        assert_eq!(
            typed.signing_hash(),
            b256!("5987c415586e10cd1b8ece9f97fb331065f4f7d5e80bef93d42afd53c348320e")
        );
        let text = typed.to_json().to_string();
        assert!(!text.contains("null"));
        assert!(text.contains(r#"{"name":"facilitator","type":"address"}"#));
    }

    /// req: SCHEME-UPTO-EVM-005, SCHEME-UPTO-EVM-008, SCHEME-UPTO-EVM-029, SCHEME-UPTO-EVM-145
    #[test]
    fn upto_eip3009_signing_hash_matches_independent_vector() {
        // Independent foundry derivation (values in this test):
        // cast keccak 'ReceiveWithAuthorization(address from,address to,uint256 value,uint256 validAfter,uint256 validBefore,bytes32 nonce)'
        //   = 0xd099cc98ef71107a616c4f0f941f04c322d8e254fe26b3c6668db87aae413de8
        // domain separator over USDC/2/84532/0x036CbD53842c5426634e7929541eC2318f3dCF7e
        //   = 0x71f17a3b2ff373b803d70a5a07c046c1a2bc8e89c09ef722fcb047abe94c9818
        // digest = keccak256(0x1901 || domain-separator || message-hash).
        let message = Eip3009Authorization {
            from: address!("f39Fd6e51aad88F6F4ce6aB8827279cffFb92266"),
            to: networks::UPTO_ERC3009_PROXY,
            value: U256::from(10000),
            valid_after: U256::from(90),
            valid_before: U256::from(200),
            nonce: b256!("71bbb6c94c3d82e1236733a4af842922b5055af874a94428a831f04776b08bcb"),
        };
        let typed = TypedData::upto_eip3009(
            "USDC".to_owned(),
            "2".to_owned(),
            84532,
            address!("036CbD53842c5426634e7929541eC2318f3dCF7e"),
            &message,
        );
        assert_eq!(
            typed.signing_hash(),
            b256!("f64c2dd28721cde026535013fafaff5dac3cb3e6dc068c409399b067cb85aabb")
        );
        let text = typed.to_json().to_string();
        assert!(!text.contains("null"));
        assert!(text.contains("ReceiveWithAuthorization"));
        assert!(!text.contains("TransferWithAuthorization"));
        let json = typed.to_json();
        let surface = &json["message"];
        assert_eq!(
            surface["to"].as_str(),
            Some(networks::UPTO_ERC3009_PROXY.to_string().as_str()),
            "the signing surface displays the proxy as the recipient"
        );
        assert_eq!(
            surface["value"].as_str(),
            Some("10000"),
            "the signing surface displays the signed maximum"
        );
    }

    #[test]
    fn permit2_type_shape_and_json_never_emit_null() {
        let message = Permit2Authorization {
            permitted: TokenPermissions {
                token: address!("036CbD53842c5426634e7929541eC2318f3dCF7e"),
                amount: U256::from(10000),
            },
            from: address!("857b06519E91e3A54538791bDbb0E22373e36b66"),
            spender: networks::EXACT_PERMIT2_PROXY,
            nonce: U256::from(7),
            deadline: U256::from(1_740_672_154_u64),
            witness: Permit2Witness {
                to: address!("209693Bc6afc0C5328bA36FaF03C514EF312287C"),
                valid_after: U256::from(1_740_672_089_u64),
            },
        };
        let typed = TypedData::permit2(84532, &message);
        // Independent foundry derivation (values in this test):
        // cast keccak 'EIP712Domain(string name,uint256 chainId,address verifyingContract)'
        // cast keccak 'TokenPermissions(address token,uint256 amount)'
        // cast keccak 'Witness(address to,uint256 validAfter)'
        // cast keccak 'PermitWitnessTransferFrom(TokenPermissions permitted,address spender,uint256 nonce,uint256 deadline,Witness witness)TokenPermissions(address token,uint256 amount)Witness(address to,uint256 validAfter)'
        // cast abi-encode 'f(bytes32,bytes32,address,uint256,uint256,bytes32)' ...
        // cast keccak 0x1901<domain-separator><message-hash>
        assert_eq!(
            typed.signing_hash(),
            b256!("872519ba3ad93fcacb74a774fe07bd6bfac307b3fece8b02fa87c596ed336b43")
        );
        let text = typed.to_json().to_string();
        assert!(!text.contains("null"));
        assert!(text.contains("PermitWitnessTransferFrom"));
    }
}

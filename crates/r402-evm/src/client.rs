//! Buyer-side exact-EVM payload construction.

use alloy_primitives::{Address, B256, U256};
use r402_core::BoxFuture;
use r402_core::entropy::Entropy;
use r402_core::flow::PaymentFlow;
use r402_core::mechanism::{ClientMechanism, CreatePayloadError, PayloadContext, SchemePayload};
use r402_core::scheme::Scheme;
use r402_core::wire::PaymentRequirements;
#[cfg(feature = "local-signer")]
use zeroize::Zeroizing;

use crate::eip712::TypedData;
use crate::networks::EXACT_PERMIT2_PROXY;
use crate::wire::{
    AssetTransferMethod, Eip3009Authorization, Eip3009Payload, ExactEvmExtra, ExactEvmPayload,
    Permit2Authorization, Permit2Payload, Permit2Witness, TokenPermissions,
};

/// An EIP-712 typed-data signer. Implementations sign only the exact typed
/// data they are shown; transaction signing is deliberately not part of this
/// buyer trait.
pub trait Signer: Send + Sync {
    /// Signer address.
    fn address(&self) -> Address;
    /// Signs typed data and returns the 65-byte ECDSA signature.
    fn sign_typed_data<'a>(
        &'a self,
        typed_data: &'a TypedData,
    ) -> BoxFuture<'a, Result<[u8; 65], Box<dyn std::error::Error + Send + Sync>>>;
}

/// The exact-EVM client mechanism.
pub struct ExactEvmClient<S, E> {
    signer: S,
    entropy: E,
    gas_sponsoring: Option<std::sync::Arc<dyn crate::provider::Provider>>,
}

impl<S: std::fmt::Debug, E: std::fmt::Debug> std::fmt::Debug for ExactEvmClient<S, E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExactEvmClient")
            .field("signer", &self.signer)
            .field("entropy", &self.entropy)
            .field("gas_sponsoring", &self.gas_sponsoring.is_some())
            .finish()
    }
}

impl<S, E> ExactEvmClient<S, E> {
    /// A client using `signer` and `entropy`.
    #[must_use]
    pub const fn new(signer: S, entropy: E) -> Self {
        Self {
            signer,
            entropy,
            gas_sponsoring: None,
        }
    }
}

impl<S: Signer, E: Entropy> ExactEvmClient<S, E> {
    /// Enables the `eip2612GasSponsoring` extension: when the server
    /// declares it and the Permit2 allowance is insufficient, the client
    /// signs an EIP-2612 permit over the payment amount and adds it under
    /// the extension key. Without this capability the client behaves
    /// exactly as before.
    #[must_use]
    pub fn with_eip2612_gas_sponsoring(
        mut self,
        provider: std::sync::Arc<dyn crate::provider::Provider>,
    ) -> Self {
        self.gas_sponsoring = Some(provider);
        self
    }
}

fn unsupported(reason: impl Into<String>) -> CreatePayloadError {
    CreatePayloadError::Unsupported {
        reason: reason.into(),
    }
}

fn address(text: &str, field: &str) -> Result<Address, CreatePayloadError> {
    crate::wire::address(text).map_err(|_| unsupported(format!("invalid {field}")))
}

fn entropy32<E: Entropy>(entropy: &E) -> Result<[u8; 32], CreatePayloadError> {
    let mut bytes = [0_u8; 32];
    entropy
        .fill(&mut bytes)
        .map_err(|e| unsupported(format!("entropy unavailable: {e}")))?;
    Ok(bytes)
}

fn supported_flow(requirements: &PaymentRequirements) -> bool {
    requirements
        .payment_flow()
        .is_ok_and(|flow| matches!(flow, PaymentFlow::Authorization | PaymentFlow::Upfront))
}

impl<S: Signer, E: Entropy> ClientMechanism for ExactEvmClient<S, E> {
    fn scheme(&self) -> &Scheme {
        static SCHEME: std::sync::OnceLock<Scheme> = std::sync::OnceLock::new();
        SCHEME.get_or_init(|| "exact".parse().unwrap_or_else(|_| unreachable!()))
    }

    fn supports(&self, requirements: &PaymentRequirements) -> bool {
        if requirements.scheme.as_str() != "exact"
            || crate::networks::chain_id(&requirements.network).is_none()
        {
            return false;
        }
        if !supported_flow(requirements) {
            return false;
        }
        let Ok(extra) = ExactEvmExtra::decode(requirements.extra.as_ref()) else {
            return false;
        };
        match extra.method() {
            AssetTransferMethod::Eip3009 => extra.has_eip712_domain(),
            AssetTransferMethod::Permit2 => true,
        }
    }

    fn create_payload<'a>(
        &'a self,
        requirements: &'a PaymentRequirements,
        ctx: &'a PayloadContext<'a>,
    ) -> BoxFuture<'a, Result<SchemePayload, CreatePayloadError>> {
        Box::pin(async move {
            if requirements.scheme.as_str() != "exact" {
                return Err(unsupported("scheme is not exact"));
            }
            if !supported_flow(requirements) {
                return Err(unsupported("payment flow is not supported"));
            }
            if !requirements.network.as_str().starts_with("eip155:") {
                return Err(unsupported("network is not eip155"));
            }
            let Some(chain_id) = crate::networks::chain_id(&requirements.network) else {
                return Err(unsupported("network is not a canonical eip155 chain"));
            };
            let extra = ExactEvmExtra::decode(requirements.extra.as_ref())
                .map_err(|_| unsupported("invalid exact EVM extra data"))?;
            let method = extra.method();
            let asset = address(&requirements.asset, "asset")?;
            let pay_to = address(&requirements.pay_to, "payTo")?;
            let amount = crate::wire::uint256(requirements.amount.as_str())
                .map_err(|_| unsupported("invalid amount"))?;
            let payer = self.signer.address();
            let now = ctx.now.as_secs();
            let valid_after = U256::from(now.saturating_sub(600));
            let valid_before = U256::from(now.saturating_add(requirements.max_timeout_seconds));
            if method == AssetTransferMethod::Eip3009 && !extra.has_eip712_domain() {
                return Err(unsupported("EIP-3009 requirements lack the EIP-712 domain"));
            }
            let payload = match method {
                AssetTransferMethod::Eip3009 => {
                    let authorization = Eip3009Authorization {
                        from: payer,
                        to: pay_to,
                        value: amount,
                        valid_after,
                        valid_before,
                        nonce: B256::from(entropy32(&self.entropy)?),
                    };
                    let typed = TypedData::eip3009(
                        extra.name.clone().unwrap_or_default(),
                        extra.version.clone().unwrap_or_default(),
                        chain_id,
                        asset,
                        &authorization,
                    );
                    let signature = self
                        .signer
                        .sign_typed_data(&typed)
                        .await
                        .map_err(CreatePayloadError::Signer)?;
                    ExactEvmPayload::Eip3009(Eip3009Payload {
                        signature: alloy_primitives::Bytes::copy_from_slice(&signature),
                        authorization,
                    })
                }
                AssetTransferMethod::Permit2 => {
                    let nonce = U256::from_be_bytes(entropy32(&self.entropy)?);
                    let authorization = Permit2Authorization {
                        permitted: TokenPermissions {
                            token: asset,
                            amount,
                        },
                        from: payer,
                        spender: EXACT_PERMIT2_PROXY,
                        nonce,
                        deadline: valid_before,
                        witness: Permit2Witness {
                            to: pay_to,
                            valid_after,
                        },
                    };
                    let typed = TypedData::permit2(chain_id, &authorization);
                    let signature = self
                        .signer
                        .sign_typed_data(&typed)
                        .await
                        .map_err(CreatePayloadError::Signer)?;
                    ExactEvmPayload::Permit2(Permit2Payload {
                        signature: alloy_primitives::Bytes::copy_from_slice(&signature),
                        permit2_authorization: authorization,
                    })
                }
            };
            let mut extensions = None;
            if let (ExactEvmPayload::Permit2(_), Some(provider)) =
                (&payload, self.gas_sponsoring.as_ref())
            {
                extensions = crate::client_sponsoring::eip2612_overlay(
                    &self.signer,
                    provider.as_ref(),
                    ctx.extensions,
                    extra.name.clone(),
                    extra.version.clone(),
                    chain_id,
                    asset,
                    amount,
                    valid_before,
                )
                .await;
            }
            Ok(SchemePayload {
                payload: payload.to_object(),
                extensions,
            })
        })
    }
}

/// A local buyer signer backed by a secp256k1 key. The input key copy owned by
/// this type zeroizes on drop; the type has no `Debug` or `Display`.
#[cfg(feature = "local-signer")]
pub struct LocalSigner {
    key: Zeroizing<[u8; 32]>,
    address: Address,
}

#[cfg(feature = "local-signer")]
impl LocalSigner {
    /// A signer from exactly 32 secret bytes.
    ///
    /// # Errors
    /// [`crate::error::AccountKeyError`] for invalid scalar bytes; input is never echoed.
    pub fn from_bytes(bytes: [u8; 32]) -> Result<Self, crate::error::AccountKeyError> {
        let signer = alloy_signer_local::PrivateKeySigner::from_slice(&bytes)
            .map_err(|_| crate::error::AccountKeyError)?;
        Ok(Self {
            key: Zeroizing::new(bytes),
            address: signer.address(),
        })
    }

    /// A signer from hex, with or without `0x`.
    ///
    /// # Errors
    /// [`crate::error::AccountKeyError`] for malformed or invalid input; input is never echoed.
    pub fn from_hex(hex: &str) -> Result<Self, crate::error::AccountKeyError> {
        let hex = hex.strip_prefix("0x").unwrap_or(hex);
        if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(crate::error::AccountKeyError);
        }
        let mut bytes = [0_u8; 32];
        for (i, byte) in bytes.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16)
                .map_err(|_| crate::error::AccountKeyError)?;
        }
        Self::from_bytes(bytes)
    }
}

#[cfg(feature = "local-signer")]
impl std::fmt::Debug for LocalSigner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalSigner")
            .field("address", &self.address)
            .finish_non_exhaustive()
    }
}

#[cfg(feature = "local-signer")]
impl Signer for LocalSigner {
    fn address(&self) -> Address {
        self.address
    }

    fn sign_typed_data<'a>(
        &'a self,
        typed_data: &'a TypedData,
    ) -> BoxFuture<'a, Result<[u8; 65], Box<dyn std::error::Error + Send + Sync>>> {
        Box::pin(async move {
            use alloy_signer::SignerSync;
            let signer = alloy_signer_local::PrivateKeySigner::from_slice(&*self.key)
                .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { Box::new(e) })?;
            let signature = signer
                .sign_hash_sync(&typed_data.signing_hash())
                .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { Box::new(e) })?;
            Ok(signature.as_bytes())
        })
    }
}

#[cfg(test)]
mod tests {
    use futures_executor::block_on;
    use r402_core::error::Fault;
    use r402_core::time::UnixTime;

    use super::*;

    struct FixedEntropy(u8);
    impl Entropy for FixedEntropy {
        fn fill(&self, out: &mut [u8]) -> Result<(), Fault> {
            out.fill(self.0);
            Ok(())
        }
    }

    fn requirements(method: Option<&str>) -> PaymentRequirements {
        let extra = method.map(|method| {
            let mut object = r402_core::wire::Object::new();
            object.insert(
                "assetTransferMethod".to_owned(),
                serde_json::Value::String(method.to_owned()),
            );
            object.insert(
                "name".to_owned(),
                serde_json::Value::String("USDC".to_owned()),
            );
            object.insert(
                "version".to_owned(),
                serde_json::Value::String("2".to_owned()),
            );
            object
        });
        PaymentRequirements {
            scheme: "exact".parse().unwrap(),
            network: "eip155:84532".parse().unwrap(),
            amount: 10_000_u64.into(),
            asset: "0x036CbD53842c5426634e7929541eC2318f3dCF7e".to_owned(),
            pay_to: "0x209693Bc6afc0C5328bA36FaF03C514EF312287C".to_owned(),
            max_timeout_seconds: 60,
            extra,
        }
    }

    #[cfg(feature = "local-signer")]
    fn client() -> ExactEvmClient<LocalSigner, FixedEntropy> {
        let mut key = [0_u8; 32];
        key[31] = 2;
        ExactEvmClient::new(LocalSigner::from_bytes(key).unwrap(), FixedEntropy(7))
    }

    #[cfg(feature = "local-signer")]
    #[test]
    fn eip3009_payload_uses_injected_window_entropy_and_signer() {
        let payload = block_on(client().create_payload(
            &requirements(Some("eip3009")),
            &PayloadContext {
                now: UnixTime::from_secs(10_000),
                extensions: None,
            },
        ))
        .unwrap()
        .payload;
        let auth = payload.get("authorization").unwrap().as_object().unwrap();
        assert_eq!(auth.get("validAfter").unwrap(), "9400");
        assert_eq!(auth.get("validBefore").unwrap(), "10060");
        assert_eq!(
            auth.get("nonce").unwrap(),
            "0x0707070707070707070707070707070707070707070707070707070707070707"
        );
        assert_eq!(
            auth.get("from").unwrap(),
            &client().signer.address().to_string()
        );
    }

    #[cfg(feature = "local-signer")]
    #[test]
    fn permit2_payload_uses_proxy_deadline_and_random_nonce() {
        let payload = block_on(client().create_payload(
            &requirements(Some("permit2")),
            &PayloadContext {
                now: UnixTime::from_secs(10_000),
                extensions: None,
            },
        ))
        .unwrap()
        .payload;
        let auth = payload
            .get("permit2Authorization")
            .unwrap()
            .as_object()
            .unwrap();
        assert_eq!(
            auth.get("spender").unwrap(),
            &EXACT_PERMIT2_PROXY.to_string()
        );
        assert_eq!(auth.get("deadline").unwrap(), "10060");
        assert_eq!(
            auth.get("witness").unwrap().get("validAfter").unwrap(),
            "9400"
        );
    }

    #[cfg(feature = "local-signer")]
    #[test]
    fn supports_only_implemented_methods_on_canonical_evm_networks() {
        let client = client();
        assert!(client.supports(&requirements(Some("eip3009"))));
        assert!(client.supports(&requirements(Some("permit2"))));

        let mut upfront = requirements(Some("eip3009"));
        upfront
            .extra
            .as_mut()
            .unwrap()
            .insert("paymentFlow".to_owned(), serde_json::Value::from("upfront"));
        assert!(client.supports(&upfront));

        let mut permit2_without_domain = requirements(Some("permit2"));
        let extra = permit2_without_domain.extra.as_mut().unwrap();
        extra.remove("name");
        extra.remove("version");
        assert!(client.supports(&permit2_without_domain));

        for method in ["erc7710", "transaction-proof"] {
            assert!(
                !client.supports(&requirements(Some(method))),
                "{method} is not implemented"
            );
        }

        let mut missing_domain = requirements(Some("eip3009"));
        let extra = missing_domain.extra.as_mut().unwrap();
        extra.remove("name");
        assert!(!client.supports(&missing_domain));

        let mut escrow = requirements(Some("eip3009"));
        escrow
            .extra
            .as_mut()
            .unwrap()
            .insert("paymentFlow".to_owned(), serde_json::Value::from("escrow"));
        assert!(!client.supports(&escrow));

        let mut leading_zero = requirements(Some("eip3009"));
        leading_zero.network = "eip155:084532".parse().unwrap();
        assert!(!client.supports(&leading_zero));
        let mut wrong_network = requirements(Some("eip3009"));
        wrong_network.network = "solana:EtWTRABZaYq6iMfeYKouRu166VU2xqa1".parse().unwrap();
        assert!(!client.supports(&wrong_network));
        let mut wrong_scheme = requirements(Some("eip3009"));
        wrong_scheme.scheme = "upto".parse().unwrap();
        assert!(!client.supports(&wrong_scheme));
    }

    #[cfg(feature = "local-signer")]
    #[test]
    fn client_refuses_wrong_scheme_network_method_and_missing_domain() {
        let mut bad = requirements(None);
        bad.scheme = "upto".parse().unwrap();
        assert!(
            block_on(client().create_payload(
                &bad,
                &PayloadContext {
                    now: UnixTime::from_secs(1),
                    extensions: None,
                },
            ))
            .is_err()
        );
        let mut bad = requirements(None);
        bad.network = "other:1".parse().unwrap();
        assert!(
            block_on(client().create_payload(
                &bad,
                &PayloadContext {
                    now: UnixTime::from_secs(1),
                    extensions: None,
                },
            ))
            .is_err()
        );
        let mut bad = requirements(Some("eip3009"));
        bad.extra
            .as_mut()
            .unwrap()
            .insert("paymentFlow".to_owned(), serde_json::Value::from("escrow"));
        assert!(
            block_on(client().create_payload(
                &bad,
                &PayloadContext {
                    now: UnixTime::from_secs(1),
                    extensions: None,
                },
            ))
            .is_err()
        );
    }
}

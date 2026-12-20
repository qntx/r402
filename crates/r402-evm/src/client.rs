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
    // -- eip2612GasSponsoring client behavior --

    #[cfg(feature = "local-signer")]
    mod gas_sponsoring {
        use std::collections::BTreeMap;
        use std::sync::Mutex;

        use alloy_primitives::{Address, Bytes, U256, address};
        use r402_core::wire::Extensions;

        use super::*;
        use crate::networks::PERMIT2;
        use crate::provider::{CallOutcome, CallRequest, Provider};
        use crate::signature::EcdsaSignature;

        const ASSET: Address = address!("036CbD53842c5426634e7929541eC2318f3dCF7e");

        struct StubProvider {
            words: Mutex<BTreeMap<[u8; 4], U256>>,
        }

        impl StubProvider {
            fn new(allowance: U256, nonce: U256) -> Self {
                let mut words = BTreeMap::new();
                words.insert(
                    crate::encode::selector("allowance(address,address)"),
                    allowance,
                );
                words.insert(crate::encode::selector("nonces(address)"), nonce);
                Self {
                    words: Mutex::new(words),
                }
            }
        }

        impl Provider for StubProvider {
            fn call<'a>(
                &'a self,
                request: &'a CallRequest,
            ) -> r402_core::BoxFuture<'a, Result<CallOutcome, Fault>> {
                let selector: &[u8] = request.data.get(..4).unwrap_or(&[]);
                let key: [u8; 4] = selector.try_into().unwrap_or([0; 4]);
                let word = self
                    .words
                    .lock()
                    .unwrap()
                    .get(&key)
                    .copied()
                    .unwrap_or(U256::ZERO);
                let bytes = Bytes::from(word.to_be_bytes::<32>().to_vec());
                Box::pin(std::future::ready(Ok(CallOutcome::Success(bytes))))
            }

            fn code(&self, _: Address) -> r402_core::BoxFuture<'_, Result<Bytes, Fault>> {
                Box::pin(std::future::ready(Ok(Bytes::from(vec![1_u8]))))
            }

            fn estimate_gas<'a>(
                &'a self,
                _: &'a CallRequest,
            ) -> r402_core::BoxFuture<'a, Result<Result<u64, Bytes>, Fault>> {
                Box::pin(std::future::ready(Ok(Ok(1))))
            }

            fn fees(&self) -> r402_core::BoxFuture<'_, Result<crate::provider::FeeData, Fault>> {
                Box::pin(std::future::ready(Err(Fault::bare(
                    r402_core::error::FaultKind::Network,
                ))))
            }

            fn nonce(&self, _: Address, _: bool) -> r402_core::BoxFuture<'_, Result<u64, Fault>> {
                Box::pin(std::future::ready(Ok(0)))
            }

            fn send_raw<'a>(
                &'a self,
                _: &'a Bytes,
            ) -> r402_core::BoxFuture<'a, Result<crate::provider::SendOutcome, Fault>> {
                Box::pin(std::future::ready(Ok(
                    crate::provider::SendOutcome::Accepted,
                )))
            }

            fn transaction_input(
                &self,
                _: alloy_primitives::B256,
            ) -> r402_core::BoxFuture<'_, Result<Option<(Address, Bytes)>, Fault>> {
                Box::pin(std::future::ready(Ok(None)))
            }

            fn receipt(
                &self,
                _: alloy_primitives::B256,
            ) -> r402_core::BoxFuture<'_, Result<Option<crate::provider::Receipt>, Fault>>
            {
                Box::pin(std::future::ready(Ok(None)))
            }

            fn block_number(&self) -> r402_core::BoxFuture<'_, Result<u64, Fault>> {
                Box::pin(std::future::ready(Ok(0)))
            }

            fn chain_id(&self) -> r402_core::BoxFuture<'_, Result<u64, Fault>> {
                Box::pin(std::future::ready(Ok(84532)))
            }

            fn balance(&self, _: Address) -> r402_core::BoxFuture<'_, Result<U256, Fault>> {
                Box::pin(std::future::ready(Ok(U256::ZERO)))
            }
        }

        fn declaration() -> Extensions {
            let mut outer = r402_core::wire::Object::new();
            outer.insert(
                "eip2612GasSponsoring".to_owned(),
                serde_json::json!({"info": {"version": "1"}, "schema": {}}),
            );
            Extensions(outer)
        }

        fn gasless_client(
            allowance: U256,
            nonce: U256,
        ) -> ExactEvmClient<LocalSigner, FixedEntropy> {
            client().with_eip2612_gas_sponsoring(std::sync::Arc::new(StubProvider::new(
                allowance, nonce,
            )))
        }

        fn extension_info(
            payload: &r402_core::wire::Extensions,
        ) -> &serde_json::Map<String, serde_json::Value> {
            payload
                .0
                .get("eip2612GasSponsoring")
                .and_then(|entry| entry.get("info"))
                .and_then(serde_json::Value::as_object)
                .expect("extension info")
        }

        /// req: EXT-EIP2612GAS-001
        #[test]
        fn declared_extension_with_insufficient_allowance_produces_signed_overlay() {
            let client = gasless_client(U256::ZERO, U256::from(5_u64));
            let payer = {
                let mut key = [0_u8; 32];
                key[31] = 2;
                LocalSigner::from_bytes(key).unwrap().address()
            };
            let output = block_on(client.create_payload(
                &requirements(Some("permit2")),
                &PayloadContext {
                    now: UnixTime::from_secs(10_000),
                    extensions: Some(&declaration()),
                },
            ))
            .unwrap();
            let overlay = output.extensions.expect("overlay produced");
            let info = extension_info(&overlay);
            for key in [
                "from",
                "asset",
                "spender",
                "amount",
                "nonce",
                "deadline",
                "signature",
                "version",
            ] {
                assert!(info.contains_key(key), "missing {key}");
            }
            assert_eq!(info["from"].as_str().unwrap(), payer.to_string());
            assert_eq!(info["asset"].as_str().unwrap(), ASSET.to_string());
            assert_eq!(info["spender"].as_str().unwrap(), PERMIT2.to_string());
            assert_eq!(info["amount"].as_str().unwrap(), "10000");
            assert_eq!(info["nonce"].as_str().unwrap(), "5");
            assert_eq!(info["version"].as_str().unwrap(), "1");
            // The deadline equals the Permit2 authorization deadline.
            let deadline: u64 = info["deadline"].as_str().unwrap().parse().unwrap();
            assert_eq!(deadline, 10_000 + 60);

            // The signature recovers to the payer over the independently
            // rebuilt typed-data hash.
            let signature_text = info["signature"].as_str().unwrap();
            let signature_bytes = alloy_primitives::hex::decode(
                signature_text.strip_prefix("0x").unwrap_or(signature_text),
            )
            .unwrap();
            let signature = EcdsaSignature::parse(&signature_bytes).unwrap();
            let message = crate::eip712::Eip2612PermitMessage {
                owner: payer,
                spender: PERMIT2,
                value: U256::from(10_000_u64),
                nonce: U256::from(5_u64),
                deadline: U256::from(deadline),
            };
            let typed = crate::eip712::TypedData::eip2612_permit(
                "USDC".to_owned(),
                "2".to_owned(),
                84532,
                ASSET,
                &message,
            );
            let hash = typed.signing_hash();
            assert_eq!(signature.recover_address(&hash), Some(payer));
        }

        /// req: EXT-EIP2612GAS-001
        #[test]
        fn no_overlay_when_undeclared_sufficient_or_domainless() {
            // Undeclared: no overlay even with zero allowance.
            let client = gasless_client(U256::ZERO, U256::ZERO);
            let output = block_on(client.create_payload(
                &requirements(Some("permit2")),
                &PayloadContext {
                    now: UnixTime::from_secs(10_000),
                    extensions: None,
                },
            ))
            .unwrap();
            assert!(output.extensions.is_none());

            // Sufficient allowance: no overlay even when declared.
            let client = gasless_client(U256::from(10_000_u64), U256::ZERO);
            let output = block_on(client.create_payload(
                &requirements(Some("permit2")),
                &PayloadContext {
                    now: UnixTime::from_secs(10_000),
                    extensions: Some(&declaration()),
                },
            ))
            .unwrap();
            assert!(output.extensions.is_none());

            // Missing domain fields: no overlay.
            let mut requirements = requirements(Some("permit2"));
            requirements.extra.as_mut().unwrap().remove("version");
            let client = gasless_client(U256::ZERO, U256::ZERO);
            let output = block_on(client.create_payload(
                &requirements,
                &PayloadContext {
                    now: UnixTime::from_secs(10_000),
                    extensions: Some(&declaration()),
                },
            ))
            .unwrap();
            assert!(output.extensions.is_none());
        }

        /// Without the capability configured, declared requirements produce no overlay.
        #[test]
        fn no_capability_means_no_overlay() {
            let output = block_on(client().create_payload(
                &requirements(Some("permit2")),
                &PayloadContext {
                    now: UnixTime::from_secs(10_000),
                    extensions: Some(&declaration()),
                },
            ))
            .unwrap();
            assert!(output.extensions.is_none());
        }
    }
}

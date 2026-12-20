//! Buyer-side upto-EVM payload construction for the Permit2 and EIP-3009
//! asset-transfer methods.

use alloy_primitives::{Address, B256, U256};
use r402_core::BoxFuture;
use r402_core::entropy::Entropy;
use r402_core::flow::PaymentFlow;
use r402_core::mechanism::{ClientMechanism, CreatePayloadError, PayloadContext, SchemePayload};
use r402_core::scheme::Scheme;
use r402_core::wire::PaymentRequirements;

use crate::client::Signer;
use crate::networks::{UPTO_ERC3009_PROXY, UPTO_PERMIT2_PROXY};
use crate::wire::{
    Eip3009Authorization, TokenPermissions, UptoEip3009Payload, UptoEvmExtra, UptoMethod,
    UptoPermit2Authorization, UptoPermit2Payload, UptoPermit2Witness,
    upto_eip3009_nonce_commitment,
};

/// The upto-EVM client mechanism, supporting the Permit2 and EIP-3009
/// asset-transfer methods of the authorization flow.
pub struct UptoEvmClient<S, E> {
    signer: S,
    entropy: E,
    gas_sponsoring: Option<std::sync::Arc<dyn crate::provider::Provider>>,
}

impl<S: std::fmt::Debug, E: std::fmt::Debug> std::fmt::Debug for UptoEvmClient<S, E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UptoEvmClient")
            .field("signer", &self.signer)
            .field("entropy", &self.entropy)
            .field("gas_sponsoring", &self.gas_sponsoring.is_some())
            .finish()
    }
}

impl<S, E> UptoEvmClient<S, E> {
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

impl<S: Signer, E: Entropy> UptoEvmClient<S, E> {
    /// Enables the `eip2612GasSponsoring` extension: when the server
    /// declares it and the Permit2 allowance is insufficient, the client
    /// signs an EIP-2612 permit over the signed maximum and adds it under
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
        .is_ok_and(|flow| flow == PaymentFlow::Authorization)
}

fn supported_method(extra: &UptoEvmExtra) -> bool {
    if extra.facilitator_address.is_none() {
        return false;
    }
    match extra.method() {
        UptoMethod::Permit2 => true,
        // The token EIP-712 domain is required to sign a
        // ReceiveWithAuthorization message.
        UptoMethod::Eip3009 => extra.name.is_some() && extra.version.is_some(),
        UptoMethod::Unknown => false,
    }
}

impl<S: Signer, E: Entropy> ClientMechanism for UptoEvmClient<S, E> {
    fn scheme(&self) -> &Scheme {
        static SCHEME: std::sync::OnceLock<Scheme> = std::sync::OnceLock::new();
        SCHEME.get_or_init(|| "upto".parse().unwrap_or_else(|_| unreachable!()))
    }

    fn supports(&self, requirements: &PaymentRequirements) -> bool {
        if requirements.scheme.as_str() != "upto"
            || crate::networks::chain_id(&requirements.network).is_none()
            || !supported_flow(requirements)
        {
            return false;
        }
        let Ok(extra) = UptoEvmExtra::decode(requirements.extra.as_ref()) else {
            return false;
        };
        supported_method(&extra)
    }

    fn create_payload<'a>(
        &'a self,
        requirements: &'a PaymentRequirements,
        ctx: &'a PayloadContext<'a>,
    ) -> BoxFuture<'a, Result<SchemePayload, CreatePayloadError>> {
        Box::pin(async move {
            if requirements.scheme.as_str() != "upto" {
                return Err(unsupported("scheme is not upto"));
            }
            if !supported_flow(requirements) {
                return Err(unsupported("payment flow is not authorization"));
            }
            let Some(chain_id) = crate::networks::chain_id(&requirements.network) else {
                return Err(unsupported("network is not a canonical eip155 chain"));
            };
            let extra = UptoEvmExtra::decode(requirements.extra.as_ref())
                .map_err(|_| unsupported("invalid upto EVM extra data"))?;
            if !supported_method(&extra) {
                return Err(unsupported(
                    "upto asset transfer method, facilitatorAddress or EIP-712 domain is unsupported or absent",
                ));
            }
            let facilitator = extra
                .facilitator_address
                .ok_or_else(|| unsupported("facilitatorAddress is absent"))?;
            let asset = address(&requirements.asset, "asset")?;
            let pay_to = address(&requirements.pay_to, "payTo")?;
            let amount = crate::wire::uint256(requirements.amount.as_str())
                .map_err(|_| unsupported("amount exceeds uint256"))?;
            let entropy_bytes = entropy32(&self.entropy)?;
            let now = ctx.now.as_secs();
            let valid_after = now.saturating_sub(600);
            let valid_before = now.saturating_add(requirements.max_timeout_seconds);
            let permit2_method = matches!(extra.method(), UptoMethod::Permit2);
            let payload = match extra.method() {
                UptoMethod::Permit2 => self
                    .permit2_payload(
                        chain_id,
                        asset,
                        pay_to,
                        amount,
                        facilitator,
                        entropy_bytes,
                        valid_after,
                        valid_before,
                    )
                    .await?
                    .to_object(),
                UptoMethod::Eip3009 => self
                    .eip3009_payload(
                        &extra,
                        chain_id,
                        asset,
                        pay_to,
                        amount,
                        facilitator,
                        entropy_bytes,
                        valid_after,
                        valid_before,
                    )
                    .await?
                    .to_object(),
                UptoMethod::Unknown => {
                    return Err(unsupported("upto asset transfer method is unknown"));
                }
            };
            let mut extensions = None;
            if permit2_method && let Some(provider) = self.gas_sponsoring.as_ref() {
                extensions = crate::client_sponsoring::eip2612_overlay(
                    &self.signer,
                    provider.as_ref(),
                    ctx.extensions,
                    extra.name.clone(),
                    extra.version.clone(),
                    chain_id,
                    asset,
                    amount,
                    U256::from(valid_before),
                )
                .await;
            }
            Ok(SchemePayload {
                payload,
                extensions,
            })
        })
    }
}

impl<S: Signer, E: Entropy> UptoEvmClient<S, E> {
    #[allow(
        clippy::too_many_arguments,
        reason = "each argument is a distinct signed field"
    )]
    async fn permit2_payload(
        &self,
        chain_id: u64,
        asset: Address,
        pay_to: Address,
        amount: U256,
        facilitator: Address,
        nonce_bytes: [u8; 32],
        valid_after: u64,
        deadline: u64,
    ) -> Result<UptoPermit2Payload, CreatePayloadError> {
        let authorization = UptoPermit2Authorization {
            permitted: TokenPermissions {
                token: asset,
                amount,
            },
            from: self.signer.address(),
            spender: UPTO_PERMIT2_PROXY,
            nonce: U256::from_be_bytes(nonce_bytes),
            deadline: U256::from(deadline),
            witness: UptoPermit2Witness {
                to: pay_to,
                facilitator,
                valid_after: U256::from(valid_after),
            },
        };
        let typed = crate::eip712::TypedData::upto_permit2(chain_id, &authorization);
        let signature = self
            .signer
            .sign_typed_data(&typed)
            .await
            .map_err(CreatePayloadError::Signer)?;
        Ok(UptoPermit2Payload {
            signature: alloy_primitives::Bytes::copy_from_slice(&signature),
            permit2_authorization: authorization,
        })
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "each argument is a distinct signed field"
    )]
    async fn eip3009_payload(
        &self,
        extra: &UptoEvmExtra,
        chain_id: u64,
        asset: Address,
        pay_to: Address,
        amount: U256,
        facilitator: Address,
        salt_bytes: [u8; 32],
        valid_after: u64,
        valid_before: u64,
    ) -> Result<UptoEip3009Payload, CreatePayloadError> {
        let (Some(name), Some(version)) = (extra.name.clone(), extra.version.clone()) else {
            return Err(unsupported(
                "eip3009 requires the token EIP-712 domain name and version",
            ));
        };
        let salt = B256::from(salt_bytes);
        let authorization = Eip3009Authorization {
            from: self.signer.address(),
            to: UPTO_ERC3009_PROXY,
            value: amount,
            valid_after: U256::from(valid_after),
            valid_before: U256::from(valid_before),
            nonce: upto_eip3009_nonce_commitment(chain_id, asset, pay_to, facilitator, salt),
        };
        let typed =
            crate::eip712::TypedData::upto_eip3009(name, version, chain_id, asset, &authorization);
        let signature = self
            .signer
            .sign_typed_data(&typed)
            .await
            .map_err(CreatePayloadError::Signer)?;
        Ok(UptoEip3009Payload {
            signature: alloy_primitives::Bytes::copy_from_slice(&signature),
            authorization,
            salt,
        })
    }
}

#[cfg(test)]
mod tests {
    use futures_executor::block_on;
    use r402_core::error::Fault;
    use r402_core::time::UnixTime;

    use super::*;
    use crate::client::LocalSigner;

    struct FixedEntropy(u8);
    impl Entropy for FixedEntropy {
        fn fill(&self, out: &mut [u8]) -> Result<(), Fault> {
            out.fill(self.0);
            Ok(())
        }
    }

    fn facilitator() -> Address {
        "0x70997970C51812dc3A010C7d01b50e0d17dc79C8"
            .parse()
            .unwrap()
    }

    fn requirements(method: Option<&str>) -> PaymentRequirements {
        let mut extra = r402_core::wire::Object::new();
        if let Some(method) = method {
            extra.insert(
                "assetTransferMethod".to_owned(),
                serde_json::Value::String(method.to_owned()),
            );
        }
        extra.insert(
            "facilitatorAddress".to_owned(),
            serde_json::Value::String(facilitator().to_string()),
        );
        PaymentRequirements {
            scheme: "upto".parse().unwrap(),
            network: "eip155:84532".parse().unwrap(),
            amount: 10_000_u64.into(),
            asset: "0x036CbD53842c5426634e7929541eC2318f3dCF7e".to_owned(),
            pay_to: "0x209693Bc6afc0C5328bA36FaF03C514EF312287C".to_owned(),
            max_timeout_seconds: 60,
            extra: Some(extra),
        }
    }

    fn client() -> UptoEvmClient<LocalSigner, FixedEntropy> {
        let mut key = [0_u8; 32];
        key[31] = 2;
        UptoEvmClient::new(LocalSigner::from_bytes(key).unwrap(), FixedEntropy(7))
    }

    fn ctx() -> PayloadContext<'static> {
        PayloadContext {
            now: UnixTime::from_secs(10_000),
            extensions: None,
        }
    }

    /// req: SCHEME-UPTO-007, SCHEME-UPTO-015, SCHEME-UPTO-EVM-062, SCHEME-UPTO-EVM-063, SCHEME-UPTO-EVM-064, SCHEME-UPTO-EVM-065, SCHEME-UPTO-EVM-108, SCHEME-UPTO-EVM-109
    #[test]
    fn permit2_payload_binds_the_facilitator_window_nonce_and_proxy() {
        let client = client();
        let payload = block_on(client.create_payload(&requirements(Some("permit2")), &ctx()))
            .unwrap()
            .payload;
        let decoded = UptoPermit2Payload::decode(&payload).unwrap();
        let auth = decoded.permit2_authorization;
        assert_eq!(auth.spender, UPTO_PERMIT2_PROXY);
        assert_eq!(
            auth.witness.to.to_string(),
            "0x209693Bc6afc0C5328bA36FaF03C514EF312287C"
        );
        assert_eq!(auth.witness.facilitator, facilitator());
        assert_eq!(auth.witness.valid_after, U256::from(9_400_u64));
        assert_eq!(auth.deadline, U256::from(10_060_u64));
        assert_eq!(auth.nonce, U256::from_be_bytes([7; 32]));
        assert_eq!(auth.from, client.signer.address());
        assert_eq!(auth.permitted.amount, U256::from(10_000_u64));
        let nonce = payload
            .get("permit2Authorization")
            .and_then(|v| v.get("nonce"))
            .and_then(|v| v.as_str())
            .unwrap();
        assert!(nonce.bytes().all(|b| b.is_ascii_digit()));
        assert_eq!(decoded.to_object(), payload, "wire round trip is canonical");
    }

    /// req: SCHEME-UPTO-001, SCHEME-UPTO-EVM-001, SCHEME-UPTO-EVM-004, SCHEME-UPTO-EVM-006, SCHEME-UPTO-EVM-114
    #[test]
    fn supports_permit2_and_eip3009_authorization_with_complete_extra() {
        let client = client();
        assert!(client.supports(&requirements(None)));
        assert!(client.supports(&requirements(Some("permit2"))));
        assert!(!client.supports(&requirements(Some("erc7710"))));

        let mut eip3009 = requirements(Some("eip3009"));
        assert!(
            !client.supports(&eip3009),
            "eip3009 without the token domain cannot be signed"
        );
        eip3009
            .extra
            .as_mut()
            .unwrap()
            .insert("name".to_owned(), serde_json::Value::from("USDC"));
        eip3009
            .extra
            .as_mut()
            .unwrap()
            .insert("version".to_owned(), serde_json::Value::from("2"));
        assert!(client.supports(&eip3009));

        let mut missing = requirements(None);
        missing.extra.as_mut().unwrap().remove("facilitatorAddress");
        assert!(!client.supports(&missing));

        let mut upfront = requirements(None);
        upfront
            .extra
            .as_mut()
            .unwrap()
            .insert("paymentFlow".to_owned(), serde_json::Value::from("upfront"));
        assert!(!client.supports(&upfront));

        let mut wrong_scheme = requirements(None);
        wrong_scheme.scheme = "exact".parse().unwrap();
        assert!(!client.supports(&wrong_scheme));
        let mut wrong_network = requirements(None);
        wrong_network.network = "solana:EtWTRABZaYq6iMfeYKouRu166VU2xqa1".parse().unwrap();
        assert!(!client.supports(&wrong_network));
    }

    /// req: SCHEME-UPTO-001, SCHEME-UPTO-EVM-004, SCHEME-UPTO-EVM-114
    #[test]
    fn create_payload_refuses_unsupported_methods_flows_and_missing_facilitator() {
        assert!(block_on(client().create_payload(&requirements(Some("erc7710")), &ctx())).is_err());
        let mut unsigned_eip3009 = requirements(Some("eip3009"));
        unsigned_eip3009
            .extra
            .as_mut()
            .unwrap()
            .insert("name".to_owned(), serde_json::Value::from("USDC"));
        assert!(
            block_on(client().create_payload(&unsigned_eip3009, &ctx())).is_err(),
            "eip3009 without a complete token domain is refused"
        );
        let mut missing = requirements(None);
        missing.extra.as_mut().unwrap().remove("facilitatorAddress");
        assert!(block_on(client().create_payload(&missing, &ctx())).is_err());
        let mut escrow = requirements(None);
        escrow
            .extra
            .as_mut()
            .unwrap()
            .insert("paymentFlow".to_owned(), serde_json::Value::from("escrow"));
        assert!(block_on(client().create_payload(&escrow, &ctx())).is_err());
    }

    fn eip3009_requirements() -> PaymentRequirements {
        let mut requirements = requirements(Some("eip3009"));
        let extra = requirements.extra.as_mut().unwrap();
        extra.insert("name".to_owned(), serde_json::Value::from("USDC"));
        extra.insert("version".to_owned(), serde_json::Value::from("2"));
        requirements
    }

    /// req: SCHEME-UPTO-007, SCHEME-UPTO-EVM-001, SCHEME-UPTO-EVM-013, SCHEME-UPTO-EVM-014, SCHEME-UPTO-EVM-015, SCHEME-UPTO-EVM-016, SCHEME-UPTO-EVM-017, SCHEME-UPTO-EVM-136, SCHEME-UPTO-EVM-146
    #[test]
    fn eip3009_payload_binds_the_proxy_window_salt_and_committed_nonce() {
        let client = client();
        let payload = block_on(client.create_payload(&eip3009_requirements(), &ctx()))
            .unwrap()
            .payload;
        let decoded = UptoEip3009Payload::decode(&payload).unwrap();
        let auth = decoded.authorization;
        assert_eq!(auth.to, UPTO_ERC3009_PROXY);
        assert_eq!(auth.from, client.signer.address());
        assert_eq!(auth.value, U256::from(10_000_u64));
        assert_eq!(auth.valid_after, U256::from(9_400_u64));
        assert_eq!(auth.valid_before, U256::from(10_060_u64));
        assert_eq!(decoded.salt, B256::from([7; 32]));
        assert_eq!(
            auth.nonce,
            upto_eip3009_nonce_commitment(
                84532,
                address(&requirements(None).asset, "asset").unwrap(),
                address(&requirements(None).pay_to, "payTo").unwrap(),
                facilitator(),
                decoded.salt,
            ),
            "the nonce is the hash commitment to chain, token, recipient, facilitator and salt"
        );
        assert_eq!(decoded.to_object(), payload, "wire round trip is canonical");
        let salt = payload.get("salt").and_then(|v| v.as_str()).unwrap();
        assert!(salt.starts_with("0x") && salt.len() == 66);
    }

    /// req: SCHEME-UPTO-EVM-008, SCHEME-UPTO-EVM-029
    #[test]
    fn eip3009_payload_signature_recovers_the_signer_over_receive_typed_data() {
        let client = client();
        let payload = block_on(client.create_payload(&eip3009_requirements(), &ctx()))
            .unwrap()
            .payload;
        let decoded = UptoEip3009Payload::decode(&payload).unwrap();
        assert_eq!(decoded.signature.len(), 65);
        let typed = crate::eip712::TypedData::upto_eip3009(
            "USDC".to_owned(),
            "2".to_owned(),
            84532,
            address(&requirements(None).asset, "asset").unwrap(),
            &decoded.authorization,
        );
        let digest = typed.signing_hash();
        let signature = crate::signature::EcdsaSignature::parse(&decoded.signature).unwrap();
        assert_eq!(
            signature.recover_address(&digest),
            Some(client.signer.address()),
            "the signature is over ReceiveWithAuthorization in the token domain"
        );
    }
    // -- eip2612GasSponsoring client behavior --

    #[cfg(feature = "local-signer")]
    mod gas_sponsoring {
        use std::collections::BTreeMap;
        use std::sync::Mutex;

        use alloy_primitives::Bytes;
        use r402_core::wire::Extensions;

        use super::*;
        use crate::networks::PERMIT2;
        use crate::provider::{CallOutcome, CallRequest, Provider};

        struct StubProvider {
            words: Mutex<BTreeMap<[u8; 4], U256>>,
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

        fn stub(allowance: u64) -> std::sync::Arc<StubProvider> {
            let mut words = BTreeMap::new();
            words.insert(
                crate::encode::selector("allowance(address,address)"),
                U256::from(allowance),
            );
            words.insert(crate::encode::selector("nonces(address)"), U256::ZERO);
            std::sync::Arc::new(StubProvider {
                words: Mutex::new(words),
            })
        }

        /// req: EXT-EIP2612GAS-001
        #[test]
        fn upto_overlay_uses_the_signed_maximum_as_permit_value() {
            let mut requirements = requirements(Some("permit2"));
            let extra = requirements.extra.as_mut().unwrap();
            extra.insert(
                "name".to_owned(),
                serde_json::Value::String("USDC".to_owned()),
            );
            extra.insert(
                "version".to_owned(),
                serde_json::Value::String("2".to_owned()),
            );
            let client = client().with_eip2612_gas_sponsoring(stub(0));
            let declaration = {
                let mut outer = r402_core::wire::Object::new();
                outer.insert(
                    "eip2612GasSponsoring".to_owned(),
                    serde_json::json!({"info": {"version": "1"}}),
                );
                Extensions(outer)
            };
            let output = block_on(client.create_payload(
                &requirements,
                &PayloadContext {
                    now: UnixTime::from_secs(10_000),
                    extensions: Some(&declaration),
                },
            ))
            .unwrap();
            let overlay = output.extensions.expect("overlay produced");
            let info = overlay
                .0
                .get("eip2612GasSponsoring")
                .and_then(|entry| entry.get("info"))
                .and_then(serde_json::Value::as_object)
                .expect("extension info");
            assert_eq!(info["amount"].as_str().unwrap(), "10000");
            assert_eq!(info["spender"].as_str().unwrap(), PERMIT2.to_string());
            assert_eq!(info["deadline"].as_str().unwrap(), "10060");
        }

        /// Sufficient allowance: no overlay.
        #[test]
        fn upto_sufficient_allowance_produces_no_overlay() {
            let mut requirements = requirements(Some("permit2"));
            requirements.extra.as_mut().unwrap().insert(
                "name".to_owned(),
                serde_json::Value::String("USDC".to_owned()),
            );
            requirements.extra.as_mut().unwrap().insert(
                "version".to_owned(),
                serde_json::Value::String("2".to_owned()),
            );
            let client = client().with_eip2612_gas_sponsoring(stub(10_000));
            let declaration = {
                let mut outer = r402_core::wire::Object::new();
                outer.insert(
                    "eip2612GasSponsoring".to_owned(),
                    serde_json::json!({"info": {"version": "1"}}),
                );
                Extensions(outer)
            };
            let output = block_on(client.create_payload(
                &requirements,
                &PayloadContext {
                    now: UnixTime::from_secs(10_000),
                    extensions: Some(&declaration),
                },
            ))
            .unwrap();
            assert!(output.extensions.is_none());
        }
    }
}

//! Buyer-side upto-EVM Permit2 payload construction.

use alloy_primitives::{Address, U256};
use r402_core::BoxFuture;
use r402_core::flow::PaymentFlow;
use r402_core::mechanism::{ClientMechanism, CreatePayloadError, PayloadContext, SchemePayload};
use r402_core::scheme::Scheme;
use r402_core::wire::PaymentRequirements;

use crate::client::Signer;
use crate::entropy::Entropy;
use crate::networks::UPTO_PERMIT2_PROXY;
use crate::wire::{
    TokenPermissions, UptoEvmExtra, UptoMethod, UptoPermit2Authorization, UptoPermit2Payload,
    UptoPermit2Witness,
};

/// The upto-EVM client mechanism. This lane supports Permit2 authorization
/// payments only.
#[derive(Debug)]
pub struct UptoEvmClient<S, E> {
    signer: S,
    entropy: E,
}

impl<S, E> UptoEvmClient<S, E> {
    /// A client using `signer` and `entropy`.
    #[must_use]
    pub const fn new(signer: S, entropy: E) -> Self {
        Self { signer, entropy }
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
    extra.method() == UptoMethod::Permit2 && extra.facilitator_address.is_some()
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
                    "upto asset transfer method is not permit2 or facilitatorAddress is absent",
                ));
            }
            let facilitator = extra
                .facilitator_address
                .ok_or_else(|| unsupported("facilitatorAddress is absent"))?;
            let asset = address(&requirements.asset, "asset")?;
            let pay_to = address(&requirements.pay_to, "payTo")?;
            let amount = crate::wire::uint256(requirements.amount.as_str())
                .map_err(|_| unsupported("amount exceeds uint256"))?;
            let nonce_bytes = entropy32(&self.entropy)?;
            let now = ctx.now.as_secs();
            let valid_after = now.saturating_sub(600);
            let deadline = now.saturating_add(requirements.max_timeout_seconds);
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
            let payload = UptoPermit2Payload {
                signature: alloy_primitives::Bytes::copy_from_slice(&signature),
                permit2_authorization: authorization,
            };
            Ok(SchemePayload {
                payload: payload.to_object(),
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use futures_executor::block_on;
    use r402_core::time::UnixTime;

    use super::*;
    use crate::client::LocalSigner;

    struct FixedEntropy(u8);
    impl Entropy for FixedEntropy {
        fn fill(&self, out: &mut [u8]) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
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

    /// req: SCHEME-UPTO-001, SCHEME-UPTO-EVM-004, SCHEME-UPTO-EVM-114
    #[test]
    fn supports_only_permit2_authorization_with_a_facilitator_address() {
        let client = client();
        assert!(client.supports(&requirements(None)));
        assert!(client.supports(&requirements(Some("permit2"))));
        for method in ["eip3009", "erc7710"] {
            assert!(!client.supports(&requirements(Some(method))), "{method}");
        }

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
        for bad in [requirements(Some("eip3009")), requirements(Some("erc7710"))] {
            assert!(
                block_on(client().create_payload(&bad, &ctx())).is_err(),
                "{bad:?}"
            );
        }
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
}

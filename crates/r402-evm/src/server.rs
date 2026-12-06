//! Resource-server pricing and requirements completion.

use std::collections::BTreeMap;

use r402_core::flow::{FlowDeclaration, MethodFlows, PaymentFlow};
use r402_core::mechanism::{RequirementsError, ServerMechanism};
use r402_core::network::Network;
use r402_core::price::{AssetAmount, Price, PriceError};
use r402_core::scheme::Scheme;
use r402_core::wire::{PaymentRequirements, SupportedKind};

use crate::networks::{DefaultAsset, network_row};
use crate::wire::{AssetTransferMethod, ExactEvmExtra};

/// Exact-EVM server mechanism.
#[derive(Debug)]
pub struct ExactEvmServer {
    flows: FlowDeclaration,
    assets: BTreeMap<Network, DefaultAsset>,
}

impl Default for ExactEvmServer {
    fn default() -> Self {
        Self::new()
    }
}

impl ExactEvmServer {
    /// A server supporting authorization and upfront payment for both exact
    /// EVM asset transfer methods. EIP-3009 is the default method.
    #[must_use]
    pub fn new() -> Self {
        let flows = FlowDeclaration::new(
            "eip3009",
            vec![
                MethodFlows {
                    method: "eip3009",
                    supported: &[PaymentFlow::Authorization, PaymentFlow::Upfront],
                    default: PaymentFlow::Authorization,
                },
                MethodFlows {
                    method: "permit2",
                    supported: &[PaymentFlow::Authorization, PaymentFlow::Upfront],
                    default: PaymentFlow::Authorization,
                },
            ],
        )
        .unwrap_or_else(|_| unreachable!());
        Self {
            flows,
            assets: BTreeMap::new(),
        }
    }

    /// Overrides the default asset of one network.
    #[must_use]
    pub fn with_asset(mut self, network: Network, asset: DefaultAsset) -> Self {
        self.assets.insert(network, asset);
        self
    }

    fn default_asset(&self, network: &Network) -> Option<DefaultAsset> {
        self.assets
            .get(network)
            .copied()
            .or_else(|| network_row(network).map(|row| row.default_asset))
    }
}

fn invalid(reason: impl Into<String>) -> RequirementsError {
    RequirementsError::Invalid {
        reason: reason.into(),
    }
}

impl ServerMechanism for ExactEvmServer {
    fn scheme(&self) -> &Scheme {
        static SCHEME: std::sync::OnceLock<Scheme> = std::sync::OnceLock::new();
        SCHEME.get_or_init(|| "exact".parse().unwrap_or_else(|_| unreachable!()))
    }

    fn flows(&self) -> &FlowDeclaration {
        &self.flows
    }

    fn parse_price(&self, price: &Price, network: &Network) -> Result<AssetAmount, PriceError> {
        match price {
            Price::Money(money) => {
                let asset = self
                    .default_asset(network)
                    .ok_or_else(|| PriceError::Unsupported {
                        reason: format!("no exact EVM default asset for {network}"),
                    })?;
                Ok(AssetAmount {
                    asset: asset.address.to_string(),
                    amount: money.to_atomic(asset.decimals)?,
                })
            }
            Price::Asset(asset) => {
                crate::wire::address(&asset.asset).map_err(|_| PriceError::Unsupported {
                    reason: "asset is not a valid EVM address".to_owned(),
                })?;
                Ok(asset.clone())
            }
        }
    }

    fn finish_requirements(
        &self,
        mut draft: PaymentRequirements,
        kind: &SupportedKind,
    ) -> Result<PaymentRequirements, RequirementsError> {
        if draft.network != kind.network || draft.scheme != kind.scheme {
            return Err(invalid("draft does not match the supported kind"));
        }
        let mut extra = ExactEvmExtra::decode(draft.extra.as_ref())
            .map_err(|e| invalid(e.message().unwrap_or("invalid exact EVM extra data")))?;
        let kind_extra = ExactEvmExtra::decode(kind.extra.as_ref())
            .map_err(|_| invalid("supported kind has invalid exact EVM extra data"))?;
        if extra.asset_transfer_method.is_none() {
            extra.asset_transfer_method = kind_extra.asset_transfer_method;
        }
        let method = extra.method();
        let asset = crate::wire::address(&draft.asset)
            .map_err(|_| invalid("asset is not a valid EVM address"))?;
        let known = self
            .default_asset(&draft.network)
            .filter(|default| default.address == asset);
        if let Some(default) = known {
            if extra.name.is_none() {
                extra.name = Some(default.name.to_owned());
            }
            if extra.version.is_none() {
                extra.version = Some(default.version.to_owned());
            }
            if method == AssetTransferMethod::Permit2 {
                extra.asset_transfer_method = Some(AssetTransferMethod::Permit2);
            }
        } else if method == AssetTransferMethod::Eip3009 {
            if extra.name.is_none() {
                return Err(RequirementsError::MissingKindData { field: "name" });
            }
            if extra.version.is_none() {
                return Err(RequirementsError::MissingKindData { field: "version" });
            }
        }
        let object = extra.to_object();
        draft.extra = (!object.is_empty()).then_some(object);
        Ok(draft)
    }
}

#[cfg(test)]
mod tests {
    use r402_core::flow::resolve_flow;
    use r402_core::price::Money;
    use r402_core::version::X402Version;

    use super::*;

    fn network() -> Network {
        "eip155:84532".parse().unwrap()
    }

    fn server() -> ExactEvmServer {
        ExactEvmServer::new()
    }

    #[test]
    fn money_price_uses_the_usdc_default_asset() {
        let amount = server()
            .parse_price(&Price::Money("0.01".parse::<Money>().unwrap()), &network())
            .unwrap();
        assert_eq!(amount.amount.as_str(), "10000");
        assert_eq!(amount.asset, "0x036CbD53842c5426634e7929541eC2318f3dCF7e");
    }

    #[test]
    fn price_rejects_too_precise_and_unknown_network() {
        let precise = Price::Money("0.0000001".parse::<Money>().unwrap());
        assert!(matches!(
            server().parse_price(&precise, &network()),
            Err(PriceError::TooPrecise { decimals: 6 })
        ));
        let unknown: Network = "eip155:999999".parse().unwrap();
        assert!(matches!(
            server().parse_price(&Price::Money("1".parse().unwrap()), &unknown),
            Err(PriceError::Unsupported { .. })
        ));
    }

    #[test]
    fn explicit_asset_passes_through_after_validation() {
        let price = Price::Asset(AssetAmount {
            asset: "0x036CbD53842c5426634e7929541eC2318f3dCF7e".to_owned(),
            amount: 7_u64.into(),
        });
        let Price::Asset(expected) = &price else {
            unreachable!()
        };
        assert_eq!(server().parse_price(&price, &network()).unwrap(), *expected);
        let bad = Price::Asset(AssetAmount {
            asset: "not-an-address".to_owned(),
            amount: 7_u64.into(),
        });
        assert!(server().parse_price(&bad, &network()).is_err());
    }

    #[test]
    fn finish_requirements_fills_domain_and_method() {
        let draft = PaymentRequirements {
            scheme: "exact".parse().unwrap(),
            network: network(),
            amount: 1_u64.into(),
            asset: "0x036CbD53842c5426634e7929541eC2318f3dCF7e".to_owned(),
            pay_to: "0x209693Bc6afc0C5328bA36FaF03C514EF312287C".to_owned(),
            max_timeout_seconds: 60,
            extra: None,
        };
        let kind = SupportedKind {
            x402_version: X402Version,
            scheme: "exact".parse().unwrap(),
            network: network(),
            extra: None,
        };
        let finished = server().finish_requirements(draft, &kind).unwrap();
        let extra = finished.extra.unwrap();
        assert_eq!(extra.get("name").unwrap(), "USDC");
        assert_eq!(extra.get("version").unwrap(), "2");
    }

    /// req: SCHEME-EXACT-EVM-026, SCHEME-EXACT-EVM-027, SCHEME-EXACT-EVM-028, SCHEME-EXACT-EVM-029, SCHEME-EXACT-EVM-030
    #[test]
    fn permit2_domain_fields_are_conditional_and_filled_when_known() {
        let method = r402_core::wire::Object::from_iter([(
            "assetTransferMethod".to_owned(),
            serde_json::Value::String("permit2".to_owned()),
        )]);
        let kind = SupportedKind {
            x402_version: X402Version,
            scheme: "exact".parse().unwrap(),
            network: network(),
            extra: Some(method),
        };
        let draft = PaymentRequirements {
            scheme: "exact".parse().unwrap(),
            network: network(),
            amount: 1_u64.into(),
            asset: "0x036CbD53842c5426634e7929541eC2318f3dCF7e".to_owned(),
            pay_to: "0x209693Bc6afc0C5328bA36FaF03C514EF312287C".to_owned(),
            max_timeout_seconds: 60,
            extra: None,
        };
        let finished = server().finish_requirements(draft, &kind).unwrap();
        let extra = finished.extra.unwrap();
        assert_eq!(extra.get("assetTransferMethod").unwrap(), "permit2");
        assert_eq!(extra.get("name").unwrap(), "USDC");
        assert_eq!(extra.get("version").unwrap(), "2");

        let unknown = PaymentRequirements {
            scheme: "exact".parse().unwrap(),
            network: network(),
            amount: 1_u64.into(),
            asset: "0x1000000000000000000000000000000000000000".to_owned(),
            pay_to: "0x209693Bc6afc0C5328bA36FaF03C514EF312287C".to_owned(),
            max_timeout_seconds: 60,
            extra: None,
        };
        let finished = server().finish_requirements(unknown, &kind).unwrap();
        let extra = finished.extra.unwrap();
        assert_eq!(extra.get("assetTransferMethod").unwrap(), "permit2");
        assert!(!extra.contains_key("name"));
        assert!(!extra.contains_key("version"));
    }

    #[test]
    fn unknown_eip3009_asset_requires_domain_data() {
        let draft = PaymentRequirements {
            scheme: "exact".parse().unwrap(),
            network: network(),
            amount: 1_u64.into(),
            asset: "0x1000000000000000000000000000000000000000".to_owned(),
            pay_to: "0x209693Bc6afc0C5328bA36FaF03C514EF312287C".to_owned(),
            max_timeout_seconds: 60,
            extra: None,
        };
        let kind = SupportedKind {
            x402_version: X402Version,
            scheme: "exact".parse().unwrap(),
            network: network(),
            extra: None,
        };
        assert_eq!(
            server().finish_requirements(draft, &kind),
            Err(RequirementsError::MissingKindData { field: "name" })
        );
    }

    #[test]
    fn flows_resolve_through_the_core_resolver() {
        let server = server();
        let requirements = PaymentRequirements {
            scheme: "exact".parse().unwrap(),
            network: network(),
            amount: 1_u64.into(),
            asset: "0x036CbD53842c5426634e7929541eC2318f3dCF7e".to_owned(),
            pay_to: "0x209693Bc6afc0C5328bA36FaF03C514EF312287C".to_owned(),
            max_timeout_seconds: 60,
            extra: None,
        };
        let resolved = resolve_flow(&requirements, server.flows()).unwrap();
        assert_eq!(resolved.method, "eip3009");
        assert_eq!(resolved.flow, PaymentFlow::Authorization);
    }
}

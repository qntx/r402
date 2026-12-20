//! Resource-server pricing and upto requirements completion.

use std::collections::BTreeMap;

use r402_core::flow::{FlowDeclaration, MethodFlows, PaymentFlow};
use r402_core::mechanism::{AmountRule, RequirementsError, ServerMechanism};
use r402_core::network::Network;
use r402_core::price::{AssetAmount, Price, PriceError};
use r402_core::scheme::Scheme;
use r402_core::wire::{PaymentRequirements, SupportedKind};

use crate::networks::{DefaultAsset, network_row};
use crate::wire::{AssetTransferMethod, UptoEvmExtra, UptoMethod};

/// Upto-EVM server mechanism serving authorization payments through the
/// Permit2 and EIP-3009 asset-transfer methods. Permit2 is the default.
#[derive(Debug)]
pub struct UptoEvmServer {
    flows: FlowDeclaration,
    assets: BTreeMap<Network, DefaultAsset>,
}

impl Default for UptoEvmServer {
    fn default() -> Self {
        Self::new()
    }
}

impl UptoEvmServer {
    /// A server supporting authorization payment through Permit2 and
    /// EIP-3009.
    #[must_use]
    pub fn new() -> Self {
        let flows = FlowDeclaration::new(
            "permit2",
            vec![
                MethodFlows {
                    method: "permit2",
                    supported: &[PaymentFlow::Authorization],
                    default: PaymentFlow::Authorization,
                },
                MethodFlows {
                    method: "eip3009",
                    supported: &[PaymentFlow::Authorization],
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

impl ServerMechanism for UptoEvmServer {
    fn scheme(&self) -> &Scheme {
        static SCHEME: std::sync::OnceLock<Scheme> = std::sync::OnceLock::new();
        SCHEME.get_or_init(|| "upto".parse().unwrap_or_else(|_| unreachable!()))
    }

    fn flows(&self) -> &FlowDeclaration {
        &self.flows
    }

    fn amount_rule(&self) -> AmountRule {
        AmountRule::UpTo
    }

    fn parse_price(&self, price: &Price, network: &Network) -> Result<AssetAmount, PriceError> {
        match price {
            Price::Money(money) => {
                let asset = self
                    .default_asset(network)
                    .ok_or_else(|| PriceError::Unsupported {
                        reason: format!("no upto EVM default asset for {network}"),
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
        let mut extra = UptoEvmExtra::decode(draft.extra.as_ref())
            .map_err(|e| invalid(e.message().unwrap_or("invalid upto EVM extra data")))?;
        let kind_extra = UptoEvmExtra::decode(kind.extra.as_ref())
            .map_err(|_| invalid("supported kind has invalid upto EVM extra data"))?;
        if extra.asset_transfer_method.is_none() {
            extra.asset_transfer_method = kind_extra
                .asset_transfer_method
                .clone()
                .or_else(|| Some(AssetTransferMethod::Permit2.as_str().to_owned()));
        }
        let method = extra.method();
        if method == UptoMethod::Unknown {
            return Err(invalid("upto EVM asset transfer method is unsupported"));
        }
        if extra.facilitator_address.is_none() {
            extra.facilitator_address = kind_extra.facilitator_address;
        }
        if extra.facilitator_address.is_none() {
            return Err(RequirementsError::MissingKindData {
                field: "facilitatorAddress",
            });
        }
        let asset = crate::wire::address(&draft.asset)
            .map_err(|_| invalid("asset is not a valid EVM address"))?;
        if let Some(default) = self
            .default_asset(&draft.network)
            .filter(|default| default.address == asset)
        {
            if extra.name.is_none() {
                extra.name = Some(default.name.to_owned());
            }
            if extra.version.is_none() {
                extra.version = Some(default.version.to_owned());
            }
        }
        // The EIP-3009 signing domain is mandatory: without a known token
        // domain the client cannot produce a signature at all.
        if method == UptoMethod::Eip3009 {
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

    fn facilitator() -> UptoEvmExtra {
        UptoEvmExtra {
            facilitator_address: Some(
                crate::wire::address("0x70997970C51812dc3A010C7d01b50e0d17dc79C8").unwrap(),
            ),
            ..UptoEvmExtra::default()
        }
    }

    fn draft() -> PaymentRequirements {
        PaymentRequirements {
            scheme: "upto".parse().unwrap(),
            network: network(),
            amount: 1_u64.into(),
            asset: "0x036CbD53842c5426634e7929541eC2318f3dCF7e".to_owned(),
            pay_to: "0x209693Bc6afc0C5328bA36FaF03C514EF312287C".to_owned(),
            max_timeout_seconds: 60,
            extra: None,
        }
    }

    fn kind(extra: UptoEvmExtra) -> SupportedKind {
        SupportedKind {
            x402_version: X402Version,
            scheme: "upto".parse().unwrap(),
            network: network(),
            extra: Some(extra.to_object()),
        }
    }

    /// req: SCHEME-UPTO-EVM-003, SCHEME-UPTO-EVM-104, SCHEME-UPTO-EVM-105, SCHEME-UPTO-EVM-107, SCHEME-UPTO-EVM-110, SCHEME-UPTO-EVM-112, SCHEME-UPTO-EVM-113
    #[test]
    fn finish_requirements_defaults_permit2_and_fills_facilitator_and_domain() {
        let finished = UptoEvmServer::new()
            .finish_requirements(draft(), &kind(facilitator()))
            .unwrap();
        let extra = finished.extra.unwrap();
        assert_eq!(extra.get("assetTransferMethod").unwrap(), "permit2");
        assert_eq!(
            extra.get("facilitatorAddress").unwrap(),
            "0x70997970C51812dc3A010C7d01b50e0d17dc79C8"
        );
        assert_eq!(extra.get("name").unwrap(), "USDC");
        assert_eq!(extra.get("version").unwrap(), "2");
    }

    #[test]
    fn seller_pinned_facilitator_is_preserved() {
        let pinned = UptoEvmExtra {
            facilitator_address: Some(
                crate::wire::address("0x3C44CdDdB6a900fa2b585dd299e03d12FA4293BC").unwrap(),
            ),
            ..UptoEvmExtra::default()
        };
        let mut draft = draft();
        draft.extra = Some(pinned.to_object());
        let finished = UptoEvmServer::new()
            .finish_requirements(draft, &kind(facilitator()))
            .unwrap();
        assert_eq!(
            finished.extra.unwrap().get("facilitatorAddress").unwrap(),
            "0x3C44CdDdB6a900fa2b585dd299e03d12FA4293BC"
        );
    }

    /// req: SCHEME-UPTO-EVM-003
    #[test]
    fn missing_kind_facilitator_and_unknown_methods_are_rejected() {
        let empty = SupportedKind {
            x402_version: X402Version,
            scheme: "upto".parse().unwrap(),
            network: network(),
            extra: None,
        };
        assert_eq!(
            UptoEvmServer::new().finish_requirements(draft(), &empty),
            Err(RequirementsError::MissingKindData {
                field: "facilitatorAddress"
            })
        );

        let mut draft = draft();
        draft.extra = Some(
            UptoEvmExtra {
                asset_transfer_method: Some("erc7710".to_owned()),
                ..UptoEvmExtra::default()
            }
            .to_object(),
        );
        assert!(matches!(
            UptoEvmServer::new().finish_requirements(draft, &kind(facilitator())),
            Err(RequirementsError::Invalid { .. })
        ));
    }

    /// req: SCHEME-UPTO-EVM-001, SCHEME-UPTO-EVM-006, SCHEME-UPTO-EVM-111
    #[test]
    fn finish_requirements_publishes_eip3009_with_the_token_domain() {
        let mut draft = draft();
        draft.extra = Some(
            UptoEvmExtra {
                asset_transfer_method: Some("eip3009".to_owned()),
                ..UptoEvmExtra::default()
            }
            .to_object(),
        );
        let finished = UptoEvmServer::new()
            .finish_requirements(draft, &kind(facilitator()))
            .unwrap();
        let extra = finished.extra.unwrap();
        assert_eq!(extra.get("assetTransferMethod").unwrap(), "eip3009");
        assert_eq!(extra.get("name").unwrap(), "USDC");
        assert_eq!(extra.get("version").unwrap(), "2");
        assert_eq!(
            extra.get("facilitatorAddress").unwrap(),
            "0x70997970C51812dc3A010C7d01b50e0d17dc79C8"
        );
    }

    /// req: SCHEME-UPTO-EVM-006, SCHEME-UPTO-EVM-111
    #[test]
    fn eip3009_without_a_known_token_domain_is_rejected() {
        let mut draft = draft();
        draft.asset = "0x15d4c048f83bd7e37d49ea4c83a07267ec4203da".to_owned();
        draft.extra = Some(
            UptoEvmExtra {
                asset_transfer_method: Some("eip3009".to_owned()),
                ..UptoEvmExtra::default()
            }
            .to_object(),
        );
        assert_eq!(
            UptoEvmServer::new().finish_requirements(draft, &kind(facilitator())),
            Err(RequirementsError::MissingKindData { field: "name" })
        );
    }

    /// req: SCHEME-UPTO-EVM-001, SCHEME-UPTO-EVM-006
    #[test]
    fn kind_advertised_eip3009_is_inherited_by_an_unpinned_seller() {
        let mut kind_extra = facilitator();
        kind_extra.asset_transfer_method = Some("eip3009".to_owned());
        let finished = UptoEvmServer::new()
            .finish_requirements(draft(), &kind(kind_extra))
            .unwrap();
        assert_eq!(
            finished.extra.unwrap().get("assetTransferMethod").unwrap(),
            "eip3009"
        );
    }

    /// req: SCHEME-UPTO-001, SCHEME-UPTO-EVM-001, SCHEME-UPTO-EVM-004, SCHEME-UPTO-EVM-114
    #[test]
    fn amount_rule_and_flows_are_upto_authorization() {
        let server = UptoEvmServer::new();
        assert_eq!(server.amount_rule(), AmountRule::UpTo);
        let resolved = resolve_flow(&draft(), server.flows()).unwrap();
        assert_eq!(resolved.method, "permit2");
        assert_eq!(resolved.flow, PaymentFlow::Authorization);

        let mut eip3009 = draft();
        eip3009.extra = Some(
            UptoEvmExtra {
                asset_transfer_method: Some("eip3009".to_owned()),
                ..UptoEvmExtra::default()
            }
            .to_object(),
        );
        let resolved = resolve_flow(&eip3009, server.flows()).unwrap();
        assert_eq!(resolved.method, "eip3009");
        assert_eq!(resolved.flow, PaymentFlow::Authorization);
    }

    #[test]
    fn money_price_uses_the_usdc_default_asset() {
        let amount = UptoEvmServer::new()
            .parse_price(&Price::Money("0.01".parse::<Money>().unwrap()), &network())
            .unwrap();
        assert_eq!(amount.amount.as_str(), "10000");
        assert_eq!(amount.asset, "0x036CbD53842c5426634e7929541eC2318f3dCF7e");
    }
}

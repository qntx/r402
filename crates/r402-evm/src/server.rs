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
        if method == AssetTransferMethod::Permit2 {
            if extra.asset_transfer_method.is_none() {
                extra.asset_transfer_method = Some(AssetTransferMethod::Permit2);
            }
        }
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

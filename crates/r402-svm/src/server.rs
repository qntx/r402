//! Resource-server side of Solana `exact`.

use std::str::FromStr;

use r402_core::flow::{FlowDeclaration, MethodFlows, PaymentFlow};
use r402_core::mechanism::{RequirementsError, ServerMechanism};
use r402_core::network::Network;
use r402_core::price::{AssetAmount, Price, PriceError};
use r402_core::scheme::Scheme;
use r402_core::wire::{PaymentRequirements, SupportedKind};
use serde_json::Value;
use solana_address::Address;

use crate::networks::default_asset;

/// Solana exact server mechanism.
#[derive(Debug)]
pub struct ExactSvmServer {
    scheme: Scheme,
    flows: FlowDeclaration,
}

impl ExactSvmServer {
    /// Creates the server mechanism.
    #[must_use]
    #[allow(
        clippy::unreachable,
        reason = "the exact scheme and flow table literals are valid"
    )]
    pub fn new() -> Self {
        let flows = FlowDeclaration::new(
            "default",
            vec![MethodFlows {
                method: "default",
                supported: &[PaymentFlow::Authorization, PaymentFlow::Upfront],
                default: PaymentFlow::Authorization,
            }],
        );
        Self {
            scheme: Scheme::from_str("exact").unwrap_or_else(|_| unreachable!()),
            flows: flows.unwrap_or_else(|_| unreachable!()),
        }
    }
}

impl Default for ExactSvmServer {
    fn default() -> Self {
        Self::new()
    }
}

fn invalid(reason: impl Into<String>) -> RequirementsError {
    RequirementsError::Invalid {
        reason: reason.into(),
    }
}

impl ServerMechanism for ExactSvmServer {
    fn scheme(&self) -> &Scheme {
        &self.scheme
    }

    fn flows(&self) -> &FlowDeclaration {
        &self.flows
    }

    fn parse_price(&self, price: &Price, network: &Network) -> Result<AssetAmount, PriceError> {
        match price {
            Price::Asset(asset) => {
                Address::from_str(&asset.asset).map_err(|_| PriceError::Unsupported {
                    reason: "asset is not a Solana address".to_owned(),
                })?;
                Ok(asset.clone())
            }
            Price::Money(money) => {
                let default = default_asset(network).ok_or_else(|| PriceError::Unsupported {
                    reason: "unknown Solana network".to_owned(),
                })?;
                Ok(AssetAmount {
                    asset: default.mint.to_owned(),
                    amount: money.to_atomic(default.decimals)?,
                })
            }
        }
    }

    fn finish_requirements(
        &self,
        mut draft: PaymentRequirements,
        kind: &SupportedKind,
    ) -> Result<PaymentRequirements, RequirementsError> {
        if kind.scheme != draft.scheme || kind.network != draft.network {
            return Err(invalid("kind does not match the requirements"));
        }
        let extra = kind
            .extra
            .as_ref()
            .ok_or_else(|| invalid("kind extra is missing"))?;
        let fee_payer = extra
            .get("feePayer")
            .and_then(Value::as_str)
            .ok_or(RequirementsError::MissingKindData { field: "feePayer" })?;
        Address::from_str(fee_payer).map_err(|_| invalid("feePayer is not a Solana address"))?;
        let versions = extra
            .get("transactionVersions")
            .cloned()
            .unwrap_or_else(|| Value::Array(vec![Value::from(0)]));
        let max_splits = extra.get("maxSplits").and_then(Value::as_u64).unwrap_or(0);
        let sponsored = extra.get("ataCreationSponsored") == Some(&Value::Bool(true));
        let draft_extra = draft.extra.clone().unwrap_or_default();
        let split_count = draft_extra
            .get("splits")
            .and_then(Value::as_array)
            .map_or(0, Vec::len) as u64;
        if split_count > max_splits {
            return Err(invalid("splits exceed the facilitator maximum"));
        }
        let split_marked = draft_extra
            .get("splits")
            .and_then(Value::as_array)
            .is_some_and(|splits| {
                splits
                    .iter()
                    .any(|split| split.get("ataCreationRequired") == Some(&Value::Bool(true)))
            });
        let primary_marked = draft_extra.get("ataCreationRequired") == Some(&Value::Bool(true));
        if (split_marked || primary_marked) && !sponsored {
            return Err(invalid("ATA creation is not sponsor-funded"));
        }
        let mut out = draft.extra.unwrap_or_default();
        out.insert("feePayer".to_owned(), Value::String(fee_payer.to_owned()));
        out.insert("transactionVersions".to_owned(), versions);
        draft.extra = Some(out);
        Ok(draft)
    }
}

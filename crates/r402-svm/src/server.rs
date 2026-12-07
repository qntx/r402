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
use crate::wire::{KindExtra, parse_split_terms};

/// Solana exact server mechanism.
#[derive(Debug)]
pub struct ExactSvmServer {
    scheme: Scheme,
    flows: FlowDeclaration,
}

/// Invalid server-mechanism configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    /// The fixed scheme literal failed core validation.
    #[error("invalid exact scheme literal")]
    Scheme,
    /// The fixed flow declaration is inconsistent.
    #[error("invalid flow declaration")]
    Flows,
}

impl ExactSvmServer {
    /// Creates the server mechanism.
    ///
    /// # Errors
    /// Returns [`ConfigError`] if the fixed scheme or flow declaration is invalid.
    pub fn new() -> Result<Self, ConfigError> {
        let flows = FlowDeclaration::new(
            "default",
            vec![MethodFlows {
                method: "default",
                supported: &[PaymentFlow::Authorization, PaymentFlow::Upfront],
                default: PaymentFlow::Authorization,
            }],
        )
        .map_err(|_| ConfigError::Flows)?;
        Ok(Self {
            scheme: Scheme::from_str("exact").map_err(|_| ConfigError::Scheme)?,
            flows,
        })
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
        let extra = KindExtra::parse(kind.extra.as_ref()).map_err(|rejection| {
            if rejection.is(&crate::error::SvmErrorCode::MissingFeePayer) {
                RequirementsError::MissingKindData { field: "feePayer" }
            } else {
                invalid("kind extra is malformed")
            }
        })?;
        let draft_extra = draft.extra.clone().unwrap_or_default();
        let split_terms = parse_split_terms(&draft_extra).map_err(|_| invalid("invalid splits"))?;
        if split_terms.splits.len() > usize::from(extra.max_splits) {
            return Err(invalid("splits exceed the facilitator maximum"));
        }
        let split_marked = split_terms
            .splits
            .iter()
            .any(|split| split.ata_creation_required);
        if (split_marked || split_terms.ata_creation_required) && !extra.ata_creation_sponsored {
            return Err(invalid("ATA creation is not sponsor-funded"));
        }
        let mut out = draft.extra.unwrap_or_default();
        out.insert(
            "feePayer".to_owned(),
            Value::String(extra.fee_payer.to_string()),
        );
        out.insert(
            "transactionVersions".to_owned(),
            extra.transaction_versions.to_value(),
        );
        draft.extra = Some(out);
        Ok(draft)
    }
}

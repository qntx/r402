//! Facilitator mechanism object for Solana `exact`.

use std::str::FromStr;
use std::sync::Arc;

use r402_core::error::Fault;
use r402_core::mechanism::{FacilitatorMechanism, Verified, VerifyContext};
use r402_core::network::{Network, NetworkPattern};
use r402_core::scheme::Scheme;
use r402_core::settlement::Settlement;
use r402_core::time::Clock;
use r402_core::wire::{Object, PaymentRequest};

use crate::provider::{Commitment, Provider, Submitter};
use crate::settle::ExactSvmSettlement;
use crate::verify::{Policy, Verifier};
use crate::wire::{KindExtra, TransactionVersions};

/// Facilitator policy and chain-observation configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FacilitatorConfig {
    /// Maximum compute units.
    pub max_compute_units: u32,
    /// Maximum micro-lamports per compute unit.
    pub max_compute_unit_price: u64,
    /// Maximum required signatures.
    pub max_signers: u8,
    /// Maximum split count.
    pub max_splits: u8,
    /// Whether recipient ATA creation is sponsor-funded.
    pub ata_creation_sponsored: bool,
    /// Optional preflight tuples.
    pub preflight: Vec<crate::inspect::InstructionTuple>,
    /// Optional postflight tuples.
    pub postflight: Vec<crate::inspect::InstructionTuple>,
    /// Commitment required for a successful status.
    pub commitment: Commitment,
}

impl Default for FacilitatorConfig {
    fn default() -> Self {
        Self {
            max_compute_units: 400_000,
            max_compute_unit_price: 5_000_000,
            max_signers: 2,
            max_splits: 0,
            ata_creation_sponsored: false,
            preflight: Vec::new(),
            postflight: Vec::new(),
            commitment: Commitment::Confirmed,
        }
    }
}

/// Invalid facilitator configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    /// More than the protocol's eight splits.
    #[error("max_splits exceeds 8")]
    MaxSplits,
    /// A configured tuple is empty.
    #[error("instruction tuple is empty")]
    EmptyTuple,
    /// A tuple identity has an empty discriminator.
    #[error("instruction discriminator is empty")]
    EmptyDiscriminator,
    /// The submitter manages no fee payer.
    #[error("no fee payer")]
    NoFeePayers,
    /// The network is not in the Solana namespace.
    #[error("network namespace is not solana")]
    NotSolana,
}

/// The Solana exact facilitator mechanism.
pub struct ExactSvmFacilitator {
    scheme: Scheme,
    family: NetworkPattern,
    network: Network,
    verifier: Arc<Verifier>,
    settlement: ExactSvmSettlement,
    max_splits: u8,
    ata_creation_sponsored: bool,
}

impl ExactSvmFacilitator {
    /// Creates the facilitator mechanism.
    ///
    /// # Errors
    /// Returns [`ConfigError`] for inconsistent policy or network data.
    pub fn new(
        network: Network,
        provider: Arc<dyn Provider>,
        submitter: Arc<dyn Submitter>,
        clock: Arc<dyn Clock>,
        config: FacilitatorConfig,
    ) -> Result<Self, ConfigError> {
        if network.namespace() != "solana" {
            return Err(ConfigError::NotSolana);
        }
        if config.max_splits > 8 {
            return Err(ConfigError::MaxSplits);
        }
        for tuple in config.preflight.iter().chain(&config.postflight) {
            if tuple.is_empty() {
                return Err(ConfigError::EmptyTuple);
            }
            if tuple
                .iter()
                .any(|identity| identity.discriminator.is_empty())
            {
                return Err(ConfigError::EmptyDiscriminator);
            }
        }
        let fee_payers = submitter.fee_payers().to_vec();
        if fee_payers.is_empty() {
            return Err(ConfigError::NoFeePayers);
        }
        let policy = Policy {
            max_compute_units: config.max_compute_units,
            max_compute_unit_price: config.max_compute_unit_price,
            max_signers: config.max_signers,
            max_splits: config.max_splits,
            ata_creation_sponsored: config.ata_creation_sponsored,
            preflight: config.preflight,
            postflight: config.postflight,
        };
        let verifier = Arc::new(Verifier::new(
            network.clone(),
            Arc::clone(&provider),
            fee_payers,
            policy,
        ));
        let settlement = ExactSvmSettlement::new(
            Arc::clone(&verifier),
            provider,
            submitter,
            clock,
            config.commitment,
        );
        Ok(Self {
            scheme: Scheme::from_str("exact").map_err(|_| ConfigError::NotSolana)?,
            family: NetworkPattern::from_str("solana:*").map_err(|_| ConfigError::NotSolana)?,
            network,
            verifier,
            settlement,
            max_splits: config.max_splits,
            ata_creation_sponsored: config.ata_creation_sponsored,
        })
    }
}

impl FacilitatorMechanism for ExactSvmFacilitator {
    fn scheme(&self) -> &Scheme {
        &self.scheme
    }

    fn family(&self) -> &NetworkPattern {
        &self.family
    }

    fn kind_extra(&self, network: &Network) -> Option<Object> {
        if network != &self.network {
            return None;
        }
        let fee_payer = *self.verifier.fee_payers.first()?;
        Some(
            KindExtra {
                fee_payer,
                transaction_versions: TransactionVersions::V0,
                max_splits: self.max_splits,
                ata_creation_sponsored: self.ata_creation_sponsored,
            }
            .to_object(),
        )
    }

    fn signers(&self, network: &Network) -> Vec<String> {
        if network != &self.network {
            return Vec::new();
        }
        self.verifier
            .fee_payers
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    fn verify<'a>(
        &'a self,
        request: &'a PaymentRequest,
        _ctx: &'a VerifyContext,
    ) -> r402_core::BoxFuture<'a, Result<Result<Verified, r402_core::error::Rejection>, Fault>>
    {
        Box::pin(async move {
            match self.verifier.check(request).await? {
                Ok(checked) => Ok(Ok(Verified {
                    payer: Some(checked.payer.to_string()),
                })),
                Err(rejection) => Ok(Err(rejection)),
            }
        })
    }

    fn settlement(&self) -> &dyn Settlement {
        &self.settlement
    }
}

impl std::fmt::Debug for ExactSvmFacilitator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExactSvmFacilitator")
            .field("scheme", &self.scheme)
            .field("network", &self.network)
            .finish_non_exhaustive()
    }
}

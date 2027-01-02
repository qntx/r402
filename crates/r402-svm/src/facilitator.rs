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
    /// Static sponsor policy.
    pub policy: Policy,
    /// Commitment required for a successful status.
    pub commitment: Commitment,
}
impl Default for FacilitatorConfig {
    fn default() -> Self {
        Self {
            policy: Policy::default(),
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
    /// A static or smart-wallet compute-unit ceiling is zero.
    #[error("compute-unit ceilings must be positive")]
    ZeroComputeUnits,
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
    smart_wallet_supported: bool,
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
        if config.policy.max_splits > 8 {
            return Err(ConfigError::MaxSplits);
        }
        if config.policy.max_compute_units == Some(0)
            || config
                .policy
                .smart_wallet
                .as_ref()
                .is_some_and(|policy| policy.max_compute_units == 0)
        {
            return Err(ConfigError::ZeroComputeUnits);
        }
        for tuple in config
            .policy
            .preflight
            .iter()
            .chain(&config.policy.postflight)
        {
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
        let max_splits = config.policy.max_splits;
        let ata_creation_sponsored = config.policy.ata_creation_sponsored;
        let smart_wallet_supported = config.policy.smart_wallet.is_some();
        let policy = config.policy;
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
            max_splits,
            ata_creation_sponsored,
            smart_wallet_supported,
        })
    }

    /// Configures the per-payer sponsorship allowance of the settlement.
    #[must_use]
    pub fn sponsor_budget(mut self, budget: Arc<dyn crate::sponsor::SponsorBudget>) -> Self {
        self.settlement.set_sponsor_budget(budget);
        self
    }

    /// Configures the observer of sponsorship decisions.
    #[must_use]
    pub fn sponsor_observer(mut self, observer: Arc<dyn crate::sponsor::SponsorObserver>) -> Self {
        self.settlement.set_sponsor_observer(observer);
        self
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
                smart_wallet_supported: self.smart_wallet_supported,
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

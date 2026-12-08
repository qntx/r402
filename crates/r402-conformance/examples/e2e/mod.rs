#![allow(
    dead_code,
    unreachable_pub,
    clippy::unnecessary_wraps,
    clippy::panic,
    clippy::panic_in_result_fn,
    reason = "each harness binary uses one role of the shared process module"
)]

use std::process::ExitCode;
use std::sync::Arc;

use r402_core::mechanism::{ClientMechanism, FacilitatorMechanism, ServerMechanism};
use r402_core::network::Network;
use r402_core::time::Clock;
use r402_server::Offer;

pub mod evm;
pub mod fake;
pub mod svm;

pub enum Mechanism {
    Fake,
    Evm,
    Svm,
}

impl Mechanism {
    pub fn from_env() -> Result<Self, ExitCode> {
        match std::env::var("R402_E2E_MECHANISM")
            .as_deref()
            .unwrap_or("fake")
        {
            "fake" => Ok(Self::Fake),
            "evm" => Ok(Self::Evm),
            "svm" => Ok(Self::Svm),
            _ => {
                eprintln!("mechanism family not available in this build");
                Err(ExitCode::FAILURE)
            }
        }
    }

    pub fn facilitator(
        &self,
        clock: Arc<dyn Clock>,
    ) -> Result<(Network, Arc<dyn FacilitatorMechanism>), ExitCode> {
        match self {
            Self::Fake => fake::facilitator(clock),
            Self::Evm => evm::facilitator(clock),
            Self::Svm => svm::facilitator(clock),
        }
    }

    pub fn server(&self) -> Result<(Arc<dyn ServerMechanism>, Offer), ExitCode> {
        match self {
            Self::Fake => fake::server(),
            Self::Evm => evm::server(),
            Self::Svm => svm::server(),
        }
    }

    pub async fn client(&self) -> Result<Arc<dyn ClientMechanism>, ExitCode> {
        match self {
            Self::Fake => fake::client(),
            Self::Evm => evm::client(),
            Self::Svm => svm::client().await,
        }
    }
}

pub fn required(variable: &str) -> Result<String, ExitCode> {
    std::env::var(variable).map_err(|_| {
        eprintln!("required environment variable {variable} is not set");
        ExitCode::FAILURE
    })
}

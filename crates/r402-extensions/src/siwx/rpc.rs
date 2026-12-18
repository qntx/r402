//! EVM provider construction for on-chain signature verification
//! (EIP-1271 / ERC-6492).

use alloy_provider::{DynProvider, Provider, ProviderBuilder};
use alloy_transport_http::reqwest;
use siwx::evm::Evm;

use crate::siwx::SiwxError;

/// Builds an [`Evm`] verifier with one injected HTTP provider per chain.
///
/// `timeout`, when `Some`, bounds each provider's HTTP round trip — siwx
/// applies no transport timeouts itself.
///
/// # Errors
///
/// [`SiwxError::VerifierError`] when an RPC URL fails to parse or the HTTP
/// client cannot be built.
pub fn evm_with_rpc_map(
    map: impl IntoIterator<Item = (u64, impl Into<String>)>,
    timeout: Option<std::time::Duration>,
) -> Result<Evm, SiwxError> {
    let mut evm = Evm::new();
    for (chain_id, raw) in map {
        let url: reqwest::Url = raw.into().parse().map_err(|_| SiwxError::VerifierError)?;
        let mut builder = reqwest::Client::builder();
        if let Some(timeout) = timeout {
            builder = builder.timeout(timeout);
        }
        let client = builder.build().map_err(|_| SiwxError::VerifierError)?;
        let provider: DynProvider =
            Provider::erased(ProviderBuilder::new().connect_reqwest(client, url));
        evm = evm.with_provider(chain_id, provider);
    }
    Ok(evm)
}

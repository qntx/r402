use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use r402_core::amount::Amount;
use r402_core::mechanism::{ClientMechanism, FacilitatorMechanism, ServerMechanism};
use r402_core::network::Network;
use r402_core::price::{AssetAmount, Price};
use r402_core::time::Clock;
use r402_http::runtime::TokioRuntime;
use r402_server::Offer;
use zeroize::Zeroizing;

use super::required;

pub fn facilitator(
    _clock: Arc<dyn Clock>,
) -> Result<(Network, Arc<dyn FacilitatorMechanism>), ExitCode> {
    use r402_evm::entropy::OsEntropy;
    use r402_evm::rpc::RpcConfig;
    use r402_evm::rpc::RpcProvider;
    use r402_evm::submitter::{AccountSubmitter, FacilitatorAccount, FeePolicy};
    use r402_evm::verify::{ChainConfig, ExactEvmFacilitator};
    use r402_transport::{Endpoint, ReqwestTransport};

    let network: Network = required("EVM_NETWORK")?
        .parse()
        .expect("EVM_NETWORK must be a CAIP-2 network");
    let url = required("EVM_RPC_URL")?;
    let key = Zeroizing::new(required("FACILITATOR_EVM_PRIVATE_KEY")?);
    let endpoint = Endpoint::parse(&url).expect("EVM_RPC_URL must be an HTTP URL");
    let rpc = Arc::new(
        RpcProvider::new(
            &network,
            vec![endpoint],
            Arc::new(ReqwestTransport::new().expect("evm rpc transport")),
            RpcConfig {
                timeout: Duration::from_secs(10),
                retries: 2,
                backoff_initial: Duration::from_millis(100),
                backoff_max: Duration::from_secs(1),
                max_response_bytes: 1024 * 1024,
                sleeper: Arc::new(TokioRuntime),
                entropy: Arc::new(OsEntropy),
            },
        )
        .expect("evm rpc provider"),
    );
    let provider: Arc<dyn r402_evm::provider::Provider> = rpc;
    let account = FacilitatorAccount::from_hex(&key).expect("invalid facilitator evm key");
    let policy = FeePolicy {
        max_fee_per_gas: 100_000_000_000,
        max_priority_fee_per_gas: 2_000_000_000,
        legacy: false,
    };
    let submitter = Arc::new(
        AccountSubmitter::new(vec![account], Arc::clone(&provider), policy, &network)
            .expect("evm account submitter"),
    );
    let mechanism = ExactEvmFacilitator::new(
        network.clone(),
        ChainConfig {
            provider,
            confirmations: 1,
            legacy: false,
            max_fee_per_gas: policy.max_fee_per_gas,
            max_priority_fee_per_gas: policy.max_priority_fee_per_gas,
            gas_cap: 2_000_000,
        },
        submitter,
    )
    .expect("evm facilitator mechanism");
    Ok((network, Arc::new(mechanism)))
}

pub fn server() -> Result<(Arc<dyn ServerMechanism>, Offer), ExitCode> {
    use r402_evm::networks::network_row;
    use r402_evm::server::ExactEvmServer;

    let network: Network = required("EVM_NETWORK")?
        .parse()
        .expect("EVM_NETWORK must be a CAIP-2 network");
    let pay_to = required("SERVER_EVM_ADDRESS")?;
    let default = network_row(&network).map(|row| row.default_asset);
    let asset = std::env::var("EVM_ASSET").unwrap_or_else(|_| {
        default
            .unwrap_or_else(|| panic!("EVM_ASSET is not set and {network} has no default asset"))
            .address
            .to_string()
    });
    let amount: u128 = std::env::var("EVM_AMOUNT")
        .as_deref()
        .unwrap_or("1000")
        .parse()
        .expect("EVM_AMOUNT must be decimal atomic units");
    let is_default = default.is_some_and(|asset_row| asset_row.address.to_string() == asset);
    let extra = if is_default {
        None
    } else {
        let name = required("EVM_ASSET_NAME")?;
        let version = required("EVM_ASSET_VERSION")?;
        Some(
            serde_json::json!({"name": name, "version": version})
                .as_object()
                .unwrap()
                .clone(),
        )
    };
    let mechanism = ExactEvmServer::new();
    let offer = Offer {
        scheme: "exact".parse().expect("exact scheme"),
        network,
        price: Price::Asset(AssetAmount {
            asset,
            amount: Amount::from(amount),
        }),
        pay_to,
        max_timeout_seconds: 60,
        extra,
    };
    Ok((Arc::new(mechanism), offer))
}

pub fn client() -> Result<Arc<dyn ClientMechanism>, ExitCode> {
    use r402_evm::client::{ExactEvmClient, LocalSigner};
    use r402_evm::entropy::OsEntropy;

    let key = Zeroizing::new(required("CLIENT_EVM_PRIVATE_KEY")?);
    let signer = LocalSigner::from_hex(&key).expect("invalid client evm key");
    Ok(Arc::new(ExactEvmClient::new(signer, OsEntropy)))
}

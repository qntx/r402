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

use super::{FacilitatorRegistrations, HarnessRoute, ServerHarness, required};

pub fn facilitator(_clock: Arc<dyn Clock>) -> Result<FacilitatorRegistrations, ExitCode> {
    use r402_core::entropy::OsEntropy;
    use r402_evm::rpc::{RpcConfig, RpcProvider};
    use r402_evm::submitter::{AccountSubmitter, FacilitatorAccount, FeePolicy, Submitter};
    use r402_evm::upto::verify::UptoEvmFacilitator;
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
    let submitter: Arc<dyn Submitter> = Arc::new(
        AccountSubmitter::new(vec![account], Arc::clone(&provider), policy, &network)
            .expect("evm account submitter"),
    );
    let chain = |chain_provider: Arc<dyn r402_evm::provider::Provider>| ChainConfig {
        provider: chain_provider,
        confirmations: 1,
        legacy: false,
        max_fee_per_gas: policy.max_fee_per_gas,
        max_priority_fee_per_gas: policy.max_priority_fee_per_gas,
        gas_cap: 2_000_000,
    };
    let exact = ExactEvmFacilitator::new(
        network.clone(),
        chain(Arc::clone(&provider)),
        Arc::clone(&submitter),
    )
    .expect("exact evm facilitator mechanism");
    let upto = UptoEvmFacilitator::new(network.clone(), chain(provider), submitter)
        .expect("upto evm facilitator mechanism");
    let exact_mechanism: Arc<dyn FacilitatorMechanism> = Arc::new(exact);
    let upto_mechanism: Arc<dyn FacilitatorMechanism> = Arc::new(upto);
    Ok(vec![
        (network.clone(), exact_mechanism),
        (network, upto_mechanism),
    ])
}

pub fn server() -> Result<ServerHarness, ExitCode> {
    use r402_evm::networks::network_row;
    use r402_evm::server::ExactEvmServer;
    use r402_evm::upto::server::UptoEvmServer;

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
    let exact_extra = if is_default {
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
    let exact_offer = Offer {
        scheme: "exact".parse().expect("exact scheme"),
        network: network.clone(),
        price: Price::Asset(AssetAmount {
            asset: asset.clone(),
            amount: Amount::from(amount),
        }),
        pay_to: pay_to.clone(),
        max_timeout_seconds: 60,
        extra: exact_extra,
    };

    let upto_asset = std::env::var("EVM_PERMIT2_ASSET").unwrap_or_else(|_| asset.clone());
    let upto_name = std::env::var("EVM_ASSET_NAME").unwrap_or_else(|_| "USDC".to_owned());
    let upto_version = std::env::var("EVM_ASSET_VERSION").unwrap_or_else(|_| "2".to_owned());
    let upto_extra = serde_json::json!({
        "assetTransferMethod": "permit2",
        "name": upto_name,
        "version": upto_version,
    })
    .as_object()
    .unwrap()
    .clone();
    let upto_offer = Offer {
        scheme: "upto".parse().expect("upto scheme"),
        network: network.clone(),
        price: Price::Asset(AssetAmount {
            asset: upto_asset.clone(),
            amount: Amount::from(2_000_u128),
        }),
        pay_to: pay_to.clone(),
        max_timeout_seconds: 60,
        extra: Some(upto_extra),
    };
    let upto_eip3009_extra = serde_json::json!({
        "assetTransferMethod": "eip3009",
        "name": upto_name,
        "version": upto_version,
    })
    .as_object()
    .unwrap()
    .clone();
    let upto_eip3009_offer = Offer {
        scheme: "upto".parse().expect("upto scheme"),
        network,
        price: Price::Asset(AssetAmount {
            asset: upto_asset,
            amount: Amount::from(2_000_u128),
        }),
        pay_to,
        max_timeout_seconds: 60,
        extra: Some(upto_eip3009_extra),
    };

    let exact_mechanism: Arc<dyn ServerMechanism> = Arc::new(ExactEvmServer::new());
    let upto_mechanism: Arc<dyn ServerMechanism> = Arc::new(UptoEvmServer::new());
    Ok(ServerHarness {
        mechanisms: vec![exact_mechanism, upto_mechanism],
        routes: vec![
            HarnessRoute {
                path: "/protected",
                offer: exact_offer,
                settle_amount: None,
            },
            HarnessRoute {
                path: "/upto/evm/permit2",
                offer: upto_offer,
                settle_amount: Some(Amount::from(1_000_u128)),
            },
            HarnessRoute {
                path: "/upto/evm/eip3009",
                offer: upto_eip3009_offer,
                settle_amount: Some(Amount::from(1_000_u128)),
            },
        ],
    })
}

pub fn client() -> Result<Vec<Arc<dyn ClientMechanism>>, ExitCode> {
    use r402_core::entropy::OsEntropy;
    use r402_evm::client::{ExactEvmClient, LocalSigner};
    use r402_evm::upto::client::UptoEvmClient;

    let key = Zeroizing::new(required("CLIENT_EVM_PRIVATE_KEY")?);
    let exact_signer = LocalSigner::from_hex(&key).expect("invalid client evm key");
    let upto_signer = LocalSigner::from_hex(&key).expect("invalid client evm key");
    let exact_mechanism: Arc<dyn ClientMechanism> =
        Arc::new(ExactEvmClient::new(exact_signer, OsEntropy));
    let upto_mechanism: Arc<dyn ClientMechanism> =
        Arc::new(UptoEvmClient::new(upto_signer, OsEntropy));
    Ok(vec![exact_mechanism, upto_mechanism])
}

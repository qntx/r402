use std::process::ExitCode;
use std::sync::Arc;

use r402_core::amount::Amount;
use r402_core::mechanism::ClientMechanism;
use r402_core::network::Network;
use r402_core::price::{AssetAmount, Price};
use r402_core::time::Clock;
use r402_server::Offer;
use zeroize::Zeroizing;

use super::{FacilitatorRegistrations, HarnessRoute, ServerHarness, required};

fn svm_rpc_config() -> r402_svm::rpc::RpcConfig {
    r402_svm::rpc::RpcConfig {
        timeout: std::time::Duration::from_secs(10),
        read_retries: 2,
        max_response_bytes: 1024 * 1024,
        sleeper: Arc::new(r402_http::runtime::TokioRuntime),
        entropy: Arc::new(r402_core::entropy::OsEntropy),
    }
}

pub fn facilitator(clock: Arc<dyn Clock>) -> Result<FacilitatorRegistrations, ExitCode> {
    use r402_svm::facilitator::{ExactSvmFacilitator, FacilitatorConfig};
    use r402_svm::rpc::{RpcClient, RpcSubmitter};
    use r402_svm::signer::LocalSigner;
    use r402_transport::{Endpoint, ReqwestTransport};

    let network: Network = required("SVM_NETWORK")?
        .parse()
        .expect("SVM_NETWORK must be a CAIP-2 network");
    let url = required("SVM_RPC_URL")?;
    let key = Zeroizing::new(required("FACILITATOR_SVM_PRIVATE_KEY")?);
    let signer: Arc<dyn r402_svm::signer::Signer> = Arc::new(
        LocalSigner::from_base58(&key)
            .expect("FACILITATOR_SVM_PRIVATE_KEY must be a base58 keypair"),
    );
    let rpc = Arc::new(
        RpcClient::new(
            &network,
            vec![Endpoint::parse(&url).expect("svm rpc endpoint")],
            Arc::new(ReqwestTransport::new().expect("svm rpc transport")),
            svm_rpc_config(),
        )
        .expect("svm rpc client"),
    );
    let submitter = Arc::new(RpcSubmitter::new(Arc::clone(&rpc), vec![signer]));
    let mechanism = ExactSvmFacilitator::new(
        network.clone(),
        rpc,
        submitter,
        clock,
        FacilitatorConfig::default(),
    )
    .expect("svm facilitator mechanism");
    Ok(vec![(network, Arc::new(mechanism))])
}

pub fn server() -> Result<ServerHarness, ExitCode> {
    use r402_svm::networks::default_asset;
    use r402_svm::server::ExactSvmServer;

    let network: Network = required("SVM_NETWORK")?
        .parse()
        .expect("SVM_NETWORK must be a CAIP-2 network");
    let pay_to = required("SERVER_SVM_ADDRESS")?;
    let asset = std::env::var("SVM_ASSET").unwrap_or_else(|_| {
        default_asset(&network)
            .unwrap_or_else(|| panic!("SVM_ASSET is not set and {network} has no default asset"))
            .mint
            .to_owned()
    });
    let amount: u128 = std::env::var("SVM_AMOUNT")
        .as_deref()
        .unwrap_or("1000")
        .parse()
        .expect("SVM_AMOUNT must be decimal atomic units");
    let mechanism = ExactSvmServer::new().expect("svm server mechanism");
    let offer = Offer {
        scheme: "exact".parse().expect("exact scheme"),
        network,
        price: Price::Asset(AssetAmount {
            asset,
            amount: Amount::from(amount),
        }),
        pay_to,
        max_timeout_seconds: 60,
        extra: None,
    };
    Ok(ServerHarness {
        mechanisms: vec![Arc::new(mechanism)],
        routes: vec![HarnessRoute {
            path: "/protected",
            offer,
            settle_amount: None,
        }],
    })
}

/// Derives the network the configured RPC serves from its genesis hash:
/// `solana:` plus the first 32 characters, the CAIP-2 reference. Error
/// messages never carry the endpoint URL.
async fn derive_network(url: &str) -> Result<Network, ExitCode> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|_| {
            eprintln!("cannot build the genesis probe client");
            ExitCode::FAILURE
        })?;
    let request = serde_json::json!({"jsonrpc":"2.0","id":1,"method":"getGenesisHash","params":[]});
    let failure = || {
        eprintln!("svm rpc did not answer getGenesisHash");
        ExitCode::FAILURE
    };
    let response = client
        .post(url)
        .json(&request)
        .send()
        .await
        .map_err(|_| failure())?;
    let body: serde_json::Value = response.json().await.map_err(|_| failure())?;
    let hash = body
        .get("result")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(failure)?;
    let reference: String = hash.chars().take(32).collect();
    if reference.chars().count() != 32 {
        return Err(failure());
    }
    format!("solana:{reference}").parse().map_err(|_| failure())
}

pub async fn client() -> Result<Vec<Arc<dyn ClientMechanism>>, ExitCode> {
    use r402_svm::client::{ClientConfig, ExactSvmClient};
    use r402_svm::rpc::RpcClient;
    use r402_svm::signer::LocalSigner;
    use r402_transport::{Endpoint, ReqwestTransport};

    let url = required("SVM_RPC_URL")?;
    let network: Network = match std::env::var("SVM_NETWORK") {
        Ok(text) => text.parse().expect("SVM_NETWORK must be a CAIP-2 network"),
        Err(_) => derive_network(&url).await?,
    };
    let key = Zeroizing::new(required("CLIENT_SVM_PRIVATE_KEY")?);
    let signer: Arc<dyn r402_svm::signer::Signer> = Arc::new(
        LocalSigner::from_base58(&key).expect("CLIENT_SVM_PRIVATE_KEY must be a base58 keypair"),
    );
    let provider = Arc::new(
        RpcClient::new(
            &network,
            vec![Endpoint::parse(&url).expect("svm rpc endpoint")],
            Arc::new(ReqwestTransport::new().expect("svm rpc transport")),
            svm_rpc_config(),
        )
        .expect("svm rpc client"),
    );
    let mechanism = ExactSvmClient::new(
        signer,
        provider,
        Arc::new(r402_core::entropy::OsEntropy),
        ClientConfig::default(),
    )
    .expect("svm client mechanism");
    Ok(vec![Arc::new(mechanism)])
}

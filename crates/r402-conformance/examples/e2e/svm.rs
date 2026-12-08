use std::process::ExitCode;
use std::sync::Arc;

use r402_core::amount::Amount;
use r402_core::mechanism::{ClientMechanism, FacilitatorMechanism, ServerMechanism};
use r402_core::network::Network;
use r402_core::price::{AssetAmount, Price};
use r402_core::time::Clock;
use r402_server::Offer;
use zeroize::Zeroizing;

use super::required;

pub fn facilitator(
    clock: Arc<dyn Clock>,
) -> Result<(Network, Arc<dyn FacilitatorMechanism>), ExitCode> {
    use r402_svm::facilitator::{ExactSvmFacilitator, FacilitatorConfig};
    use r402_svm::rpc::{RpcClient, RpcConfig, RpcSubmitter};
    use r402_svm::signer::LocalSigner;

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
            vec![r402_svm::rpc::RpcEndpoint::parse(&url).expect("svm rpc endpoint")],
            RpcConfig::default(),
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
    Ok((network, Arc::new(mechanism)))
}

pub fn server() -> Result<(Arc<dyn ServerMechanism>, Offer), ExitCode> {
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
    Ok((Arc::new(mechanism), offer))
}

pub fn client() -> Result<Arc<dyn ClientMechanism>, ExitCode> {
    use r402_svm::client::{ClientConfig, ExactSvmClient};
    use r402_svm::rpc::{RpcClient, RpcConfig};
    use r402_svm::signer::LocalSigner;

    let network: Network = required("SVM_NETWORK")?
        .parse()
        .expect("SVM_NETWORK must be a CAIP-2 network");
    let url = required("SVM_RPC_URL")?;
    let key = Zeroizing::new(required("CLIENT_SVM_PRIVATE_KEY")?);
    let signer: Arc<dyn r402_svm::signer::Signer> = Arc::new(
        LocalSigner::from_base58(&key).expect("CLIENT_SVM_PRIVATE_KEY must be a base58 keypair"),
    );
    let provider = Arc::new(
        RpcClient::new(
            &network,
            vec![r402_svm::rpc::RpcEndpoint::parse(&url).expect("svm rpc endpoint")],
            RpcConfig::default(),
        )
        .expect("svm rpc client"),
    );
    let mechanism = ExactSvmClient::new(signer, provider, ClientConfig::default())
        .expect("svm client mechanism");
    Ok(Arc::new(mechanism))
}

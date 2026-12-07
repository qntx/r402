use std::collections::BTreeMap;
use std::process::ExitCode;
use std::sync::Arc;

use r402_core::amount::Amount;
use r402_core::mechanism::{ClientMechanism, FacilitatorMechanism, ServerMechanism};
use r402_core::network::Network;
use r402_core::price::{AssetAmount, Price};
use r402_core::time::Clock;
use r402_server::Offer;
use r402_testkit::fake::{FakeClient, FakeMechanism, FakeServer};

pub fn facilitator(
    _clock: Arc<dyn Clock>,
) -> Result<(Network, Arc<dyn FacilitatorMechanism>), ExitCode> {
    Ok((
        "fake:1".parse().expect("fake network"),
        Arc::new(FakeMechanism::new(BTreeMap::default()).expect("fake mechanism")),
    ))
}

pub fn server() -> Result<(Arc<dyn ServerMechanism>, Offer), ExitCode> {
    Ok((
        Arc::new(FakeServer::new().expect("fake server mechanism")),
        Offer {
            scheme: "fake".parse().expect("fake scheme"),
            network: "fake:1".parse().expect("fake network"),
            price: Price::Asset(AssetAmount {
                asset: "FAKE".to_owned(),
                amount: Amount::from(1000_u128),
            }),
            pay_to: "merchant".to_owned(),
            max_timeout_seconds: 60,
            extra: None,
        },
    ))
}

pub fn client() -> Result<Arc<dyn ClientMechanism>, ExitCode> {
    Ok(Arc::new(FakeClient::new().expect("fake client mechanism")))
}

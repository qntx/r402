use std::collections::BTreeMap;
use std::process::ExitCode;
use std::sync::Arc;

use r402_core::amount::Amount;
use r402_core::mechanism::ClientMechanism;
use r402_core::price::{AssetAmount, Price};
use r402_core::time::Clock;
use r402_server::Offer;
use r402_testkit::fake::{FakeClient, FakeMechanism, FakeServer};

use super::{FacilitatorRegistrations, HarnessRoute, ServerHarness};

pub fn facilitator(_clock: Arc<dyn Clock>) -> Result<FacilitatorRegistrations, ExitCode> {
    Ok(vec![(
        "fake:1".parse().expect("fake network"),
        Arc::new(FakeMechanism::new(BTreeMap::default()).expect("fake mechanism")),
    )])
}

pub fn server() -> Result<ServerHarness, ExitCode> {
    Ok(ServerHarness {
        mechanisms: vec![Arc::new(FakeServer::new().expect("fake server mechanism"))],
        routes: vec![HarnessRoute {
            path: "/protected",
            offer: Offer {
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
            settle_amount: None,
        }],
    })
}

pub fn client() -> Result<Vec<Arc<dyn ClientMechanism>>, ExitCode> {
    Ok(vec![Arc::new(
        FakeClient::new().expect("fake client mechanism"),
    )])
}

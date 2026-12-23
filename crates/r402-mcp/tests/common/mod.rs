//! Fixtures shared by the MCP transport integration tests.

#![allow(
    dead_code,
    clippy::clone_on_ref_ptr,
    reason = "each test binary uses a subset of the shared harness"
)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use r402_core::amount::Amount;
use r402_core::entropy::Entropy;
use r402_core::error::Fault;
use r402_core::flow::PaymentFlow;
use r402_core::mechanism::{FacilitatorMechanism, ServerMechanism};
use r402_core::network::{Network, NetworkPattern};
use r402_core::price::{AssetAmount, Price};
use r402_core::settle::Backoff;
use r402_core::time::Clock;
use r402_core::wire::{Object, ResourceInfo};
use r402_facilitator::{Config, FacilitatorBuilder, Runtime};
use r402_server::{FacilitatorPort, Offer, ResourceServerBuilder, Route, ServerConfig};
use r402_testkit::fake::{ChainScript, FakeMechanism, FakeServer, NETWORK};
use serde_json::Value;

pub(crate) use r402_http::runtime::{SystemClock, TokioRuntime};

pub(crate) fn runtime() -> Runtime {
    Runtime {
        clock: Arc::new(SystemClock),
        sleeper: Arc::new(TokioRuntime),
        spawn: Arc::new(TokioRuntime),
    }
}

pub(crate) use r402_http::InProcess;

#[derive(Default)]
struct TestEntropy {
    next: Mutex<u8>,
}

impl Entropy for TestEntropy {
    fn fill(&self, out: &mut [u8]) -> Result<(), Fault> {
        let byte = {
            let mut next = self
                .next
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *next = next.wrapping_add(1);
            *next
        };
        out.fill(byte);
        Ok(())
    }
}

pub(crate) fn entropy() -> Arc<dyn Entropy> {
    Arc::new(TestEntropy::default())
}

pub(crate) fn network() -> Network {
    NETWORK.parse().unwrap()
}

pub(crate) fn offer(flow: PaymentFlow) -> Offer {
    let extra = (flow == PaymentFlow::Upfront)
        .then(|| Object::from_iter([("paymentFlow".to_owned(), Value::from("upfront"))]));
    Offer {
        scheme: "fake".parse().unwrap(),
        network: network(),
        price: Price::Asset(AssetAmount {
            asset: "FAKE".to_owned(),
            amount: Amount::from(1_000_u128),
        }),
        pay_to: "merchant".to_owned(),
        max_timeout_seconds: 60,
        extra,
    }
}

pub(crate) fn route(tool: &str, flow: PaymentFlow) -> Route {
    Route {
        resource: ResourceInfo {
            url: format!("mcp://tool/{tool}"),
            description: Some("paid MCP tool".to_owned()),
            mime_type: Some("application/json".to_owned()),
            service_name: None,
            tags: None,
            icon_url: None,
        },
        offers: vec![offer(flow)],
        extensions: None,
        streaming: false,
    }
}

pub(crate) fn server_mechanism(upto: bool) -> Arc<dyn ServerMechanism> {
    if upto {
        Arc::new(FakeServer::upto().unwrap())
    } else {
        Arc::new(FakeServer::new().unwrap())
    }
}

pub(crate) fn server_builder(port: Arc<dyn FacilitatorPort>, upto: bool) -> ResourceServerBuilder {
    r402_server::ResourceServer::builder(
        port,
        Arc::new(SystemClock),
        Arc::new(TokioRuntime),
        entropy(),
    )
    .config(ServerConfig {
        reconcile_delay: Duration::from_millis(20),
        ..ServerConfig::default()
    })
    .mechanism(server_mechanism(upto))
}

pub(crate) struct FacilitatorFixture {
    pub(crate) port: Arc<dyn FacilitatorPort>,
    pub(crate) chain: Arc<FakeMechanism>,
    pub(crate) ledger: Arc<r402_core::ledger::MemoryLedger>,
}

pub(crate) fn facilitator(scripts: BTreeMap<String, ChainScript>) -> FacilitatorFixture {
    facilitator_with_config(scripts, facilitator_config())
}

pub(crate) fn facilitator_with_config(
    scripts: BTreeMap<String, ChainScript>,
    config: Config,
) -> FacilitatorFixture {
    let chain = Arc::new(FakeMechanism::new(scripts).unwrap());
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let ledger = Arc::new(r402_core::ledger::MemoryLedger::new(1024, clock));
    let mechanism: Arc<dyn FacilitatorMechanism> = chain.clone();
    let engine = FacilitatorBuilder::new(runtime(), ledger.clone())
        .config(config)
        .register([NetworkPattern::Exact(network())], mechanism)
        .build()
        .unwrap();
    FacilitatorFixture {
        port: Arc::new(InProcess(engine)),
        chain,
        ledger,
    }
}

pub(crate) const fn facilitator_config() -> Config {
    Config {
        settle_timeout: Duration::from_millis(250),
        verify_timeout: Duration::from_millis(250),
        backoff: Backoff {
            initial: Duration::from_millis(2),
            max: Duration::from_millis(8),
        },
        max_in_flight: 64,
    }
}

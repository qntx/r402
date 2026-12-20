//! Core specification §6: schemes define payload construction, validation
//! and settlement, independently of the transport.

#![allow(
    unused_crate_dependencies,
    reason = "each test binary uses a subset of the dependencies"
)]
#![allow(
    clippy::tests_outside_test_module,
    reason = "requirement-linked test file"
)]
#![allow(clippy::unwrap_used, reason = "test assertions")]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use r402_core::BoxFuture;
use r402_core::flow::PaymentFlow;
use r402_core::ledger::MemoryLedger;
use r402_core::mechanism::{
    ClientMechanism, CreatePayloadError, FacilitatorMechanism, PayloadContext, SchemePayload,
    VerifyContext,
};
use r402_core::scheme::Scheme;
use r402_core::settle::{Backoff, settle};
use r402_core::time::{Clock, UnixTime};
use r402_core::version::X402Version;
use r402_core::wire::{PaymentPayload, PaymentRequirements};
use r402_testkit::fake::{FakeMechanism, NETWORK, request};
use r402_testkit::runtime::ManualRuntime;
use r402_testkit::time::ManualClock;
use serde_json::{Value, json};

struct Nonce {
    scheme: Scheme,
}

impl ClientMechanism for Nonce {
    fn scheme(&self) -> &Scheme {
        &self.scheme
    }

    fn supports(&self, requirements: &PaymentRequirements) -> bool {
        let method_supported = match requirements
            .extra
            .as_ref()
            .and_then(|extra| extra.get("assetTransferMethod"))
        {
            None => true,
            Some(Value::String(method)) => method == "fake",
            Some(_) => false,
        };
        requirements.scheme.as_str() == self.scheme.as_str()
            && requirements.network.as_str() == NETWORK
            && method_supported
            && requirements
                .payment_flow()
                .is_ok_and(|flow| matches!(flow, PaymentFlow::Authorization | PaymentFlow::Upfront))
    }

    fn create_payload<'a>(
        &'a self,
        requirements: &'a PaymentRequirements,
        ctx: &'a PayloadContext<'a>,
    ) -> BoxFuture<'a, Result<SchemePayload, CreatePayloadError>> {
        let valid_before = ctx.now.as_secs() + requirements.max_timeout_seconds;
        let payload = json!({"nonce": "n1", "validBefore": valid_before.to_string()});
        Box::pin(std::future::ready(Ok(SchemePayload {
            payload: serde_json::from_value(payload).unwrap(),
            extensions: None,
        })))
    }
}

/// req: CORE-076
/// req: CORE-077
/// req: CORE-078
/// req: CORE-079
#[test]
fn a_scheme_builds_validates_and_settles_without_a_transport() {
    let clock = Arc::new(ManualClock::new(UnixTime::from_secs(1_000)));
    let runtime = ManualRuntime::new(Arc::clone(&clock));
    let facilitator = Arc::new(FakeMechanism::new(BTreeMap::new()).unwrap());
    let requirements = request("seed", UnixTime::from_secs(2_000))
        .unwrap()
        .payment_requirements;
    let client = Nonce {
        scheme: requirements.scheme.clone(),
    };
    assert_eq!(client.scheme(), facilitator.scheme());

    let ctx = PayloadContext {
        now: clock.now(),
        extensions: None,
    };
    let scheme_payload = runtime.block_on({
        let requirements = requirements.clone();
        async move { client.create_payload(&requirements, &ctx).await }
    });
    let payload = PaymentPayload {
        x402_version: X402Version,
        resource: None,
        accepted: requirements,
        payload: scheme_payload.unwrap().payload,
        extensions: None,
    };
    let mut paid = request("n1", UnixTime::from_secs(1_060)).unwrap();
    paid.payment_payload = payload;

    let verified = runtime.block_on({
        let (facilitator, paid) = (Arc::clone(&facilitator), paid.clone());
        async move {
            facilitator
                .verify(
                    &paid,
                    &VerifyContext {
                        now: UnixTime::from_secs(1_000),
                    },
                )
                .await
        }
    });
    assert!(verified.unwrap().is_ok());

    let ledger_clock: Arc<dyn Clock> = Arc::<ManualClock>::clone(&clock);
    let ledger = MemoryLedger::new(16, ledger_clock);
    let backoff = Backoff {
        initial: Duration::from_secs(1),
        max: Duration::from_secs(4),
    };
    let response = runtime.block_on({
        let (facilitator, clock) = (Arc::clone(&facilitator), Arc::clone(&clock));
        async move {
            let deadline = clock.now().saturating_add(Duration::from_secs(10));
            settle(
                &paid,
                None,
                facilitator.settlement(),
                &ledger,
                clock.as_ref(),
                clock.as_ref(),
                deadline,
                backoff,
            )
            .await
        }
    });
    let response = response.unwrap();
    assert!(response.success, "{response:?}");
    assert_eq!(response.transaction, "tx-n1-1");
}

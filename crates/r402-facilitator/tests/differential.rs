//! Differential run of facilitator settlements against the reference model.

#![allow(
    unused_crate_dependencies,
    reason = "each test binary uses a subset of the dependencies"
)]
#![allow(
    clippy::tests_outside_test_module,
    reason = "single property-test file"
)]
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::clone_on_ref_ptr,
    clippy::excessive_nesting,
    clippy::print_stdout,
    reason = "test assertions"
)]

use std::future::Future;
use std::pin::pin;
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use proptest::prelude::*;
use proptest::test_runner::FileFailurePersistence;
use r402_core::BoxFuture;
use r402_core::error::Fault;
use r402_core::ledger::MemoryLedger;
use r402_core::network::NetworkPattern;
use r402_core::settle::Spawn;
use r402_core::settlement::ClaimantKey;
use r402_core::wire::{PaymentRequest, SettleResponse};
use r402_facilitator::{Config, FacilitatorBuilder, Outcome, Reply, Runtime};
use r402_testkit::differential::{Driver, Inputs, Summary, run_with, scenarios, schedules};
use r402_testkit::fake::{FakeMechanism, NETWORK};

fn cases() -> u32 {
    std::env::var("R402_DIFF_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(10_000)
}

struct InlineSpawn {
    slot: Arc<Mutex<Option<BoxFuture<'static, ()>>>>,
}

impl Spawn for InlineSpawn {
    fn spawn(&self, task: BoxFuture<'static, ()>) {
        *self
            .slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(task);
    }
}

fn map_reply(reply: Reply<SettleResponse>) -> Result<SettleResponse, Fault> {
    if let Outcome::Fault(kind) = reply.outcome {
        Err(Fault::bare(kind))
    } else {
        Ok(reply.body)
    }
}

fn facilitator_driver(inputs: Inputs) -> Driver {
    let network: NetworkPattern = NETWORK.parse().unwrap();
    Box::new(
        move |request: PaymentRequest, claimant: Option<ClaimantKey>| {
            let slot = Arc::new(Mutex::new(None));
            let runtime = Runtime {
                clock: inputs.clock.clone(),
                sleeper: inputs.clock.clone(),
                spawn: Arc::new(InlineSpawn { slot: slot.clone() }),
            };
            let config = Config {
                settle_timeout: Duration::from_secs(inputs.deadline_secs),
                backoff: inputs.backoff,
                ..Config::default()
            };
            let facilitator = FacilitatorBuilder::new(runtime, inputs.ledger.clone())
                .config(config)
                .register([network.clone()], inputs.mechanism.clone())
                .build()
                .unwrap();
            Box::pin(async move {
                let body = serde_json::to_vec(&request).unwrap();
                let key = claimant.map(|claimant| claimant.as_str().as_bytes().to_vec());
                let keys: Vec<&[u8]> = key.as_deref().into_iter().collect();
                let mut handle = pin!(facilitator.handle_settle(Ok(&body), &keys, |_, _| Ok(())));
                let mut detached: Option<BoxFuture<'static, ()>> = None;
                std::future::poll_fn(|cx| {
                    if let Poll::Ready(reply) = handle.as_mut().poll(cx) {
                        return Poll::Ready(map_reply(reply));
                    }
                    if detached.is_none() {
                        detached = slot
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .take();
                    }
                    let finished = detached
                        .as_mut()
                        .is_some_and(|task| matches!(task.as_mut().poll(cx), Poll::Ready(())));
                    if finished {
                        detached = None;
                    }
                    Poll::Pending
                })
                .await
            })
        },
    )
}

static TOTAL: Mutex<Option<Summary>> = Mutex::new(None);

proptest! {
    #![proptest_config(ProptestConfig {
        cases: cases(),
        failure_persistence: Some(Box::new(FileFailurePersistence::WithSource("proptest-regressions"))),
        ..ProptestConfig::default()
    })]

    #[test]
    fn facilitator_driver_and_ledger_match_the_model(scenario in scenarios(), schedule in schedules()) {
        let summary = run_with(
            &scenario,
            &schedule,
            |clock| MemoryLedger::new(1024, clock),
            FakeMechanism::scripted,
            facilitator_driver,
        );
        let summary = match summary {
            Ok(summary) => summary,
            Err(error) => panic!("{error}\nscenario: {scenario:?}\nschedule: {schedule:?}"),
        };
        let mut total = TOTAL.lock().unwrap();
        total.get_or_insert_with(Summary::default).add(&summary);
    }
}

#[test]
fn zz_report_coverage() {
    facilitator_driver_and_ledger_match_the_model();
    let total = TOTAL.lock().unwrap().clone().unwrap_or_default();
    println!(
        "facilitator differential coverage over {} schedules: {total}",
        cases()
    );
    assert!(
        total.missing().is_empty(),
        "no schedule produced these classes: {:?}",
        total.missing().iter().map(|c| c.name()).collect::<Vec<_>>()
    );
}

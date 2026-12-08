//! Fuzz target: arbitrary endpoint bodies through the facilitator engine never
//! panic.

#![no_main]

use std::sync::Arc;

use libfuzzer_sys::fuzz_target;
use r402_core::ledger::MemoryLedger;
use r402_core::network::{Network, NetworkPattern};
use r402_core::settle::Spawn;
use r402_core::time::UnixTime;
use r402_core::time::{Clock, Sleeper};
use r402_facilitator::{FacilitatorBuilder, Runtime};
use r402_testkit::fake::FakeMechanism;
use r402_testkit::runtime::ManualRuntime;
use r402_testkit::time::ManualClock;

fuzz_target!(|data: &[u8]| {
    let clock = Arc::new(ManualClock::new(UnixTime::from_secs(1_800_000_000)));
    let executor = ManualRuntime::new(Arc::clone(&clock));
    let clock_trait: Arc<dyn Clock> = clock.clone();
    let sleeper_trait: Arc<dyn Sleeper> = clock.clone();
    let spawn_trait: Arc<dyn Spawn> = executor.clone();
    let ledger = Arc::new(MemoryLedger::new(1024, clock_trait.clone()));
    let mechanism = Arc::new(FakeMechanism::new(Default::default()).expect("fake mechanism"));
    let network: Network = "fake:1".parse().expect("valid network");
    let facilitator = FacilitatorBuilder::new(
        Runtime {
            clock: clock_trait,
            sleeper: sleeper_trait,
            spawn: spawn_trait,
        },
        ledger,
    )
    .register([NetworkPattern::Exact(network)], mechanism)
    .build()
    .expect("facilitator");

    let operation = data.first().copied().unwrap_or(0) % 3;
    let key_count = usize::from(data.first().copied().unwrap_or(0) / 3) % 3;
    let key_len = usize::from(data.get(1).copied().unwrap_or(0));
    let key_end = 2usize.saturating_add(key_len).min(data.len());
    let key = data.get(2..key_end).unwrap_or(&[]).to_vec();
    let keys: Vec<Vec<u8>> = (0..key_count).map(|_| key.clone()).collect();
    let body = data.get(key_end..).unwrap_or(&[]).to_vec();
    executor.block_on(async move {
        match operation {
            0 => {
                let _ = facilitator
                    .handle_verify(Ok(body.as_slice()), |_, _| {
                        Ok::<(), r402_facilitator::Denial>(())
                    })
                    .await;
            }
            1 => {
                let key_refs: Vec<&[u8]> = keys.iter().map(Vec::as_slice).collect();
                let _ = facilitator
                    .handle_settle(Ok(body.as_slice()), &key_refs, |_, _| {
                        Ok::<(), r402_facilitator::Denial>(())
                    })
                    .await;
            }
            _ => {
                let _ = facilitator.handle_supported();
            }
        }
    });
});

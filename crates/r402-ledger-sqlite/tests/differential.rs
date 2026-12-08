//! The testkit differential driver against the SQLite ledger: random
//! scenarios and schedules of concurrent settlements with ledger faults
//! and crashes, checked against the reference model. One fresh database
//! file per schedule. 2 000 schedules by default (CI); `R402_DIFF_CASES`
//! raises it for the long run.
//!
//! The driver's executor is single-threaded and deterministic, while the
//! SQLite ledger answers from its writer thread. [`Blocking`] waits for
//! each answer inside the call, so every ledger call completes within the
//! poll that issued it, as it does for `MemoryLedger`, and the trace order
//! is the order the calls took effect; the writer thread, the queue and
//! the one-shot answers are exercised exactly as in production.

#![allow(
    unused_crate_dependencies,
    reason = "each test binary uses a subset of the dependencies"
)]
#![allow(
    clippy::tests_outside_test_module,
    reason = "single property-test file"
)]
#![allow(clippy::unwrap_used, clippy::panic, reason = "test assertions")]

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use futures_executor::block_on;
use proptest::prelude::*;
use proptest::test_runner::FileFailurePersistence;
use r402_core::BoxFuture;
use r402_core::settlement::{
    Broadcast, ClaimantKey, Completion, Lease, LedgerError, LedgerStats, Reservation,
    SettledOutcome, SettlementKey, SettlementLedger,
};
use r402_ledger_sqlite::{Options, SqliteLedger};
use r402_testkit::differential::{Summary, run, scenarios, schedules};
use r402_testkit::fake::FakeMechanism;

fn cases() -> u32 {
    std::env::var("R402_DIFF_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(2_000)
}

struct Blocking(SqliteLedger);

impl SettlementLedger for Blocking {
    fn reserve<'a>(
        &'a self,
        key: &'a SettlementKey,
        claimant: Option<&'a ClaimantKey>,
        ttl: Duration,
    ) -> BoxFuture<'a, Result<Reservation, LedgerError>> {
        Box::pin(std::future::ready(block_on(
            self.0.reserve(key, claimant, ttl),
        )))
    }

    fn record_broadcast<'a>(
        &'a self,
        lease: &'a Lease,
        broadcast: &'a Broadcast,
    ) -> BoxFuture<'a, Result<(), LedgerError>> {
        Box::pin(std::future::ready(block_on(
            self.0.record_broadcast(lease, broadcast),
        )))
    }

    fn complete<'a>(
        &'a self,
        lease: &'a Lease,
        outcome: &'a SettledOutcome,
    ) -> BoxFuture<'a, Result<Completion, LedgerError>> {
        Box::pin(std::future::ready(block_on(
            self.0.complete(lease, outcome),
        )))
    }

    fn release<'a>(&'a self, lease: &'a Lease) -> BoxFuture<'a, Result<(), LedgerError>> {
        Box::pin(std::future::ready(block_on(self.0.release(lease))))
    }

    fn stats(&self) -> BoxFuture<'_, Result<LedgerStats, LedgerError>> {
        Box::pin(std::future::ready(block_on(self.0.stats())))
    }
}

static TOTAL: Mutex<Option<Summary>> = Mutex::new(None);
static FILES: AtomicUsize = AtomicUsize::new(0);

proptest! {
    #![proptest_config(ProptestConfig {
        cases: cases(),
        failure_persistence: Some(Box::new(FileFailurePersistence::WithSource("proptest-regressions"))),
        ..ProptestConfig::default()
    })]

    #[test]
    fn driver_and_sqlite_ledger_match_the_model(scenario in scenarios(), schedule in schedules()) {
        let dir = tempfile::tempdir().unwrap();
        let summary = run(
            &scenario,
            &schedule,
            |clock| {
                FILES.fetch_add(1, Ordering::Relaxed);
                Blocking(SqliteLedger::open(dir.path().join("ledger.db"), Options::new(1024), clock).unwrap())
            },
            FakeMechanism::scripted,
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
    let started = std::time::Instant::now();
    driver_and_sqlite_ledger_match_the_model();
    let total = TOTAL.lock().unwrap().clone().unwrap_or_default();
    println!(
        "differential coverage over {} schedules ({} database files, {:.1} s): {total}",
        cases(),
        FILES.load(Ordering::Relaxed),
        started.elapsed().as_secs_f64()
    );
    assert!(
        total.missing().is_empty(),
        "no schedule produced these classes: {:?}",
        total.missing().iter().map(|c| c.name()).collect::<Vec<_>>()
    );
}

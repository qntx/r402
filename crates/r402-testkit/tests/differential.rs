//! Differential run of the settlement driver and the in-memory ledger
//! against the reference model: random scenarios and schedules, at least
//! 10 000 cases (`R402_DIFF_CASES` raises it for long runs).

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

use proptest::prelude::*;
use proptest::test_runner::FileFailurePersistence;
use r402_core::ledger::MemoryLedger;
use r402_testkit::differential::{Summary, run, scenarios, schedules};
use r402_testkit::fake::FakeMechanism;

fn cases() -> u32 {
    std::env::var("R402_DIFF_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(10_000)
}

static TOTAL: Mutex<Option<Summary>> = Mutex::new(None);

proptest! {
    #![proptest_config(ProptestConfig {
        cases: cases(),
        failure_persistence: Some(Box::new(FileFailurePersistence::WithSource("proptest-regressions"))),
        ..ProptestConfig::default()
    })]

    #[test]
    fn driver_and_ledger_match_the_model(scenario in scenarios(), schedule in schedules()) {
        let summary = run(
            &scenario,
            &schedule,
            |clock| MemoryLedger::new(1024, clock),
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
    driver_and_ledger_match_the_model();
    let total = TOTAL.lock().unwrap().clone().unwrap_or_default();
    println!("differential coverage over {} schedules: {total}", cases());
    assert!(
        total.missing().is_empty(),
        "no schedule produced these classes: {:?}",
        total.missing().iter().map(|c| c.name()).collect::<Vec<_>>()
    );
}

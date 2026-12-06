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

use std::collections::BTreeSet;
use std::sync::Mutex;

use proptest::prelude::*;
use proptest::test_runner::FileFailurePersistence;
use r402_core::ledger::MemoryLedger;
use r402_testkit::differential::{Payment, Scenario, Summary, run};
use r402_testkit::fake::{ChainScript, ObserveStep};

fn step() -> impl Strategy<Value = ObserveStep> {
    prop_oneof![
        4 => Just(ObserveStep::NotYet),
        2 => Just(ObserveStep::Fault),
        3 => Just(ObserveStep::Confirmed),
        2 => Just(ObserveStep::Failed),
        1 => Just(ObserveStep::Hang),
    ]
}

fn script() -> impl Strategy<Value = ChainScript> {
    prop_oneof![
        1 => Just(ChainScript::Reject),
        1 => Just(ChainScript::Fault),
        5 => proptest::collection::vec(step(), 0..5).prop_map(ChainScript::Send),
    ]
}

fn scenario() -> impl Strategy<Value = Scenario> {
    proptest::collection::vec((2_u64..25, script()), 1..4)
        .prop_flat_map(|payments| {
            let n = payments.len();
            (
                Just(payments),
                proptest::collection::vec(0..n, 1..7),
                3_u64..12,
                proptest::collection::btree_set(0_usize..30, 0..4),
                0_usize..3,
            )
        })
        .prop_map(
            |(payments, settles, deadline, ledger_faults, crashes)| Scenario {
                payments: payments
                    .into_iter()
                    .map(|(valid_for, script)| Payment { valid_for, script })
                    .collect(),
                settles,
                deadline,
                ledger_faults: ledger_faults.into_iter().collect::<BTreeSet<_>>(),
                crashes,
            },
        )
}

fn cases() -> u32 {
    std::env::var("R402_DIFF_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(10_000)
}

static TOTAL: Mutex<Summary> = Mutex::new(Summary {
    confirmed: 0,
    failed: 0,
    pending: 0,
    duplicate: 0,
    faults: 0,
    crashed: 0,
    reused: 0,
});

proptest! {
    #![proptest_config(ProptestConfig {
        cases: cases(),
        failure_persistence: Some(Box::new(FileFailurePersistence::WithSource("proptest-regressions"))),
        ..ProptestConfig::default()
    })]

    #[test]
    fn driver_and_ledger_match_the_model(
        scenario in scenario(),
        schedule in proptest::collection::vec(any::<u8>(), 0..120),
    ) {
        let summary = run(&scenario, &schedule, |clock| MemoryLedger::new(1024, clock));
        let summary = match summary {
            Ok(summary) => summary,
            Err(error) => panic!("{error}\nscenario: {scenario:?}\nschedule: {schedule:?}"),
        };
        let mut total = TOTAL.lock().unwrap();
        total.confirmed += summary.confirmed;
        total.failed += summary.failed;
        total.pending += summary.pending;
        total.duplicate += summary.duplicate;
        total.faults += summary.faults;
        total.crashed += summary.crashed;
        total.reused += summary.reused;
    }
}

#[test]
fn zz_report_coverage() {
    driver_and_ledger_match_the_model();
    let total = *TOTAL.lock().unwrap();
    println!(
        "differential coverage over {} schedules: {total:?}",
        cases()
    );
    for (name, count) in [
        ("confirmed", total.confirmed),
        ("failed", total.failed),
        ("pending", total.pending),
        ("duplicate", total.duplicate),
        ("faults", total.faults),
        ("crashed", total.crashed),
        ("reused", total.reused),
    ] {
        assert!(count > 0, "no schedule produced a {name} settlement");
    }
}

//! The ledger conformance suite against the in-memory ledger.

#![allow(
    unused_crate_dependencies,
    reason = "each test binary uses a subset of the dependencies"
)]
#![allow(clippy::tests_outside_test_module, reason = "single suite runner")]
#![allow(clippy::unwrap_used, reason = "test assertions")]

use std::sync::Arc;

use r402_core::ledger::MemoryLedger;
use r402_core::time::UnixTime;
use r402_testkit::ledger_suite::ledger_suite;
use r402_testkit::runtime::ManualRuntime;
use r402_testkit::time::ManualClock;

#[test]
fn memory_ledger_passes_the_suite() {
    let runtime = ManualRuntime::new(Arc::new(ManualClock::new(UnixTime::from_secs(0))));
    runtime
        .block_on(ledger_suite(|clock| MemoryLedger::new(8, clock), 8))
        .unwrap();
}

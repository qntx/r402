//! The testkit ledger suite, unchanged, against the SQLite ledger: a fresh
//! database file per case.

#![allow(
    unused_crate_dependencies,
    reason = "each test binary uses a subset of the dependencies"
)]
#![allow(clippy::tests_outside_test_module, reason = "single suite runner")]
#![allow(clippy::unwrap_used, reason = "test assertions")]

use std::sync::atomic::{AtomicUsize, Ordering};

use r402_ledger_sqlite::{Options, SqliteLedger};
use r402_testkit::ledger_suite::ledger_suite;

/// req: SCHEME-EXACT-025
#[test]
fn sqlite_ledger_passes_the_suite() {
    let dir = tempfile::tempdir().unwrap();
    let files = AtomicUsize::new(0);
    let make = |clock| {
        let n = files.fetch_add(1, Ordering::SeqCst);
        SqliteLedger::open(
            dir.path().join(format!("case-{n}.db")),
            Options::new(8),
            clock,
        )
        .unwrap()
    };
    futures_executor::block_on(ledger_suite(make, 8)).unwrap();
    assert_eq!(files.load(Ordering::SeqCst), 12, "one file per suite case");
}

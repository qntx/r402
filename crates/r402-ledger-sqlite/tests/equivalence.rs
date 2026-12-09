//! The SQLite ledger and `MemoryLedger` are observationally equal: random
//! operation sequences on one manual clock get the same answers from both,
//! lease tokens included, and sweeping never changes an answer.

#![allow(
    unused_crate_dependencies,
    reason = "each test binary uses a subset of the dependencies"
)]
#![allow(
    clippy::tests_outside_test_module,
    reason = "single property-test file"
)]
#![allow(clippy::unwrap_used, reason = "test assertions")]

use futures_executor::block_on;
use proptest::prelude::*;
use proptest::test_runner::FileFailurePersistence;
use r402_ledger_sqlite::{Options, SqliteLedger};
use r402_testkit::ledger_equivalence::{check, op};

fn cases() -> u32 {
    std::env::var("R402_SQL_EQ_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(512)
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: cases(),
        failure_persistence: Some(Box::new(FileFailurePersistence::WithSource("proptest-regressions"))),
        ..ProptestConfig::default()
    })]

    #[test]
    fn sqlite_and_memory_ledgers_answer_alike(ops in proptest::collection::vec(op(), 1..60)) {
        let dir = tempfile::tempdir().unwrap();
        let make = |clock| {
            SqliteLedger::open(dir.path().join("ledger.db"), Options::new(3), clock).unwrap()
        };
        let sweep = |ledger: &SqliteLedger, max| {
            let _ = block_on(ledger.sweep(max)).unwrap();
        };
        check(make, Some(&sweep), &ops);
        let conn = rusqlite::Connection::open(dir.path().join("ledger.db")).unwrap();
        let (counted, actual): (i64, i64) = conn
            .query_row(
                "SELECT (SELECT rows FROM ledger), (SELECT count(*) FROM settlements)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(counted, actual, "the row counter matches the stored rows");
    }
}

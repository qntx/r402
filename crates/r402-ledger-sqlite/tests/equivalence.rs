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
#![allow(clippy::unwrap_used, clippy::panic, reason = "test assertions")]

use std::sync::Arc;
use std::time::Duration;

use futures_executor::block_on;
use proptest::prelude::*;
use proptest::test_runner::FileFailurePersistence;
use r402_core::error::{ErrorCode, Rejection};
use r402_core::ledger::MemoryLedger;
use r402_core::settlement::{
    Broadcast, ClaimantKey, Lease, Reservation, SettledOutcome, SettlementKey, SettlementLedger,
    TxRef,
};
use r402_core::time::{Clock, UnixTime};
use r402_ledger_sqlite::{Options, SqliteLedger};
use r402_testkit::time::ManualClock;

const CAPACITY: usize = 3;

fn cases() -> u32 {
    std::env::var("R402_SQL_EQ_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(512)
}

#[derive(Clone, Debug)]
enum LeaseRef {
    Issued(usize),
    Forged(u8, u64),
}

#[derive(Clone, Debug)]
enum Op {
    Reserve {
        key: u8,
        claimant: u8,
        ttl: u64,
    },
    Record {
        lease: LeaseRef,
        tx: u8,
        payer: bool,
    },
    Complete {
        lease: LeaseRef,
        outcome: u8,
    },
    Release {
        lease: LeaseRef,
    },
    Advance {
        secs: u64,
    },
    Sweep {
        max: usize,
    },
}

fn lease_ref() -> impl Strategy<Value = LeaseRef> {
    prop_oneof![
        6 => any::<usize>().prop_map(LeaseRef::Issued),
        1 => (0_u8..4, 0_u64..24).prop_map(|(key, token)| LeaseRef::Forged(key, token)),
    ]
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        5 => (0_u8..5, 0_u8..3, 1_u64..20).prop_map(|(key, claimant, ttl)| Op::Reserve { key, claimant, ttl }),
        3 => (lease_ref(), 0_u8..3, any::<bool>()).prop_map(|(lease, tx, payer)| Op::Record { lease, tx, payer }),
        3 => (lease_ref(), 0_u8..6).prop_map(|(lease, outcome)| Op::Complete { lease, outcome }),
        2 => lease_ref().prop_map(|lease| Op::Release { lease }),
        2 => (1_u64..8).prop_map(|secs| Op::Advance { secs }),
        1 => (0_usize..4).prop_map(|max| Op::Sweep { max }),
    ]
}

fn key(n: u8) -> SettlementKey {
    SettlementKey::new(format!("eip155:8453/key/{n}"))
}

fn claimant(n: u8) -> Option<ClaimantKey> {
    match n {
        0 => None,
        1 => Some(ClaimantKey::new("A").unwrap()),
        _ => Some(ClaimantKey::new("request-b").unwrap()),
    }
}

fn broadcast(tx: u8, payer: bool) -> Broadcast {
    Broadcast {
        tx: TxRef::new(format!("0xtx{tx}")).unwrap(),
        payer: payer.then(|| "0xpayer".to_owned()),
    }
}

fn outcome(n: u8) -> SettledOutcome {
    let broadcast = broadcast(n % 2, n.is_multiple_of(3));
    match n {
        0 => SettledOutcome::Confirmed {
            broadcast,
            amount: None,
        },
        1 => SettledOutcome::Confirmed {
            broadcast,
            amount: Some("1000".parse().unwrap()),
        },
        2 => SettledOutcome::Confirmed {
            broadcast,
            amount: Some("01000".parse().unwrap()),
        },
        3 => SettledOutcome::Failed {
            broadcast,
            rejection: Rejection::new(&ErrorCode::InvalidTransactionState),
        },
        4 => SettledOutcome::Failed {
            broadcast,
            rejection: Rejection::new(&ErrorCode::InvalidTransactionState)
                .with_message("reverted: \"quoted\" \u{e9}")
                .with_payer("0xother"),
        },
        _ => SettledOutcome::Failed {
            broadcast,
            rejection: Rejection::new(&ErrorCode::InsufficientFunds).with_payer("0xpayer"),
        },
    }
}

fn run(ops: &[Op]) {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(UnixTime::from_secs(1_700_000_000)));
    let shared: Arc<dyn Clock> = Arc::<ManualClock>::clone(&clock);
    let memory = MemoryLedger::new(CAPACITY, Arc::clone(&shared));
    let sqlite =
        SqliteLedger::open(dir.path().join("ledger.db"), Options::new(CAPACITY), shared).unwrap();
    let mut issued: Vec<Lease> = Vec::new();
    let resolve = |leases: &Vec<Lease>, lease: &LeaseRef| match lease {
        LeaseRef::Issued(i) if !leases.is_empty() => leases.get(i % leases.len()).cloned(),
        LeaseRef::Issued(_) => None,
        LeaseRef::Forged(k, token) => Some(Lease::new(key(*k), *token)),
    };
    for (step, op) in ops.iter().enumerate() {
        match op {
            Op::Reserve {
                key: k,
                claimant: c,
                ttl,
            } => {
                let (k, c, ttl) = (key(*k), claimant(*c), Duration::from_secs(*ttl));
                let expected = block_on(memory.reserve(&k, c.as_ref(), ttl));
                let actual = block_on(sqlite.reserve(&k, c.as_ref(), ttl));
                assert_eq!(actual, expected, "step {step}: {op:?}");
                if let Ok(Reservation::Acquired(lease) | Reservation::Pending { lease, .. }) =
                    expected
                {
                    issued.push(lease);
                }
            }
            Op::Record { lease, tx, payer } => {
                let Some(lease) = resolve(&issued, lease) else {
                    continue;
                };
                let b = broadcast(*tx, *payer);
                let expected = block_on(memory.record_broadcast(&lease, &b));
                let actual = block_on(sqlite.record_broadcast(&lease, &b));
                assert_eq!(actual, expected, "step {step}: {op:?}");
            }
            Op::Complete { lease, outcome: o } => {
                let Some(lease) = resolve(&issued, lease) else {
                    continue;
                };
                let o = outcome(*o);
                let expected = block_on(memory.complete(&lease, &o));
                let actual = block_on(sqlite.complete(&lease, &o));
                assert_eq!(actual, expected, "step {step}: {op:?}");
            }
            Op::Release { lease } => {
                let Some(lease) = resolve(&issued, lease) else {
                    continue;
                };
                let expected = block_on(memory.release(&lease));
                let actual = block_on(sqlite.release(&lease));
                assert_eq!(actual, expected, "step {step}: {op:?}");
            }
            Op::Advance { secs } => clock.advance(Duration::from_secs(*secs)),
            Op::Sweep { max } => {
                block_on(sqlite.sweep(*max)).unwrap();
            }
        }
    }
    for k in 0..5 {
        let expected = block_on(memory.reserve(&key(k), None, Duration::from_secs(1)));
        let actual = block_on(sqlite.reserve(&key(k), None, Duration::from_secs(1)));
        assert_eq!(actual, expected, "final state of key {k}");
    }
    drop(sqlite);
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

proptest! {
    #![proptest_config(ProptestConfig {
        cases: cases(),
        failure_persistence: Some(Box::new(FileFailurePersistence::WithSource("proptest-regressions"))),
        ..ProptestConfig::default()
    })]

    #[test]
    fn sqlite_and_memory_ledgers_answer_alike(ops in proptest::collection::vec(op(), 1..60)) {
        run(&ops);
    }
}

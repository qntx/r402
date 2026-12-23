//! A torn or damaged write-ahead log is recovered by SQLite to a state the
//! ledger committed: never a partial call, never a state it did not
//! commit.
//!
//! The test runs ledger calls with the ledger open (so nothing is
//! checkpointed), records the committed state after every call, and
//! copies the database and its log. It then cuts the log at every frame
//! boundary, around them and at random offsets (a crash in the middle of
//! a write), and flips random bytes (a damaged sector), opens each copy
//! without its shared-memory index (as after a crash), and checks that
//! SQLite's integrity check passes, that the recovered state is one of the
//! recorded committed states, and that the ledger opens and serves calls
//! on it.

#![allow(
    unused_crate_dependencies,
    reason = "each test binary uses a subset of the dependencies"
)]
#![allow(clippy::tests_outside_test_module, reason = "integration tests")]
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::print_stdout,
    reason = "test assertions and the coverage line"
)]

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use futures_executor::block_on;
use r402_core::settlement::{
    Broadcast, Lease, Reservation, SettledOutcome, SettlementKey, SettlementLedger, TxRef,
};
use r402_core::time::{Clock, UnixTime};
use r402_ledger_sqlite::{Options, SqliteLedger};
use r402_testkit::time::ManualClock;
use rusqlite::{Connection, OpenFlags};

type State = Option<(Vec<Vec<Option<String>>>, (i64, i64))>;

fn state(path: &Path) -> State {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE).unwrap();
    let integrity: String = conn
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(integrity, "ok", "integrity check of {}", path.display());
    let tables: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_schema WHERE name = 'ledger'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    if tables == 0 {
        return None;
    }
    let mut statement = conn
        .prepare("SELECT key, holder, reconcile, claimant, state, tx, payer, outcome, expires, since FROM settlements ORDER BY key")
        .unwrap();
    let rows = statement
        .query_map([], |r| {
            (0..10)
                .map(|i| {
                    r.get_ref(i).map(|v| match v {
                        rusqlite::types::ValueRef::Null => None,
                        rusqlite::types::ValueRef::Integer(n) => Some(n.to_string()),
                        rusqlite::types::ValueRef::Text(t) => {
                            Some(String::from_utf8_lossy(t).into_owned())
                        }
                        other => Some(format!("{other:?}")),
                    })
                })
                .collect::<Result<Vec<_>, _>>()
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let counters = conn
        .query_row("SELECT next_token, rows FROM ledger", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    Some((rows, counters))
}

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n.max(1)
    }
}

fn run_calls(
    ledger: &SqliteLedger,
    clock: &ManualClock,
    rng: &mut Rng,
    mut snapshot: impl FnMut(),
) {
    let mut leases: Vec<Lease> = Vec::new();
    for step in 0..150 {
        let key = SettlementKey::new(format!("key-{}", rng.below(6)));
        let tx = TxRef::new(format!("0xtx{step}")).unwrap();
        let broadcast = Broadcast {
            context: None,
            tx,
            payer: Some("0xpayer".to_owned()),
        };
        let lease = leases
            .get(usize::try_from(rng.below(leases.len().try_into().unwrap())).unwrap())
            .cloned();
        match (rng.below(5), lease) {
            (0 | 1, _) | (_, None) => {
                if let Ok(
                    Reservation::Acquired(issued) | Reservation::Pending { lease: issued, .. },
                ) = block_on(ledger.reserve(&key, None, Duration::from_secs(5 + rng.below(30))))
                {
                    leases.push(issued);
                }
            }
            (2, Some(lease)) => drop(block_on(ledger.record_broadcast(&lease, &broadcast))),
            (3, Some(lease)) => {
                let outcome = SettledOutcome::Confirmed {
                    broadcast,
                    amount: Some("7".parse().unwrap()),
                };
                drop(block_on(ledger.complete(&lease, &outcome)));
            }
            (_, Some(lease)) => drop(block_on(ledger.release(&lease))),
        }
        if rng.below(4) == 0 {
            clock.advance(Duration::from_secs(rng.below(10)));
        }
        snapshot();
    }
}

#[test]
fn a_torn_log_recovers_to_a_committed_state() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger.db");
    let clock = Arc::new(ManualClock::new(UnixTime::from_secs(1_700_000_000)));
    let shared: Arc<dyn Clock> = Arc::<ManualClock>::clone(&clock);
    let mut committed: Vec<State> = vec![None];
    let ledger = SqliteLedger::open(&path, Options::new(4), shared).unwrap();
    committed.push(state(&path));
    let mut rng = Rng(0x2545_F491_4F6C_DD1D);
    run_calls(&ledger, &clock, &mut rng, || {
        let now = state(&path);
        if committed.last() != Some(&now) {
            committed.push(now);
        }
    });
    let db = std::fs::read(&path).unwrap();
    let wal = std::fs::read(dir.path().join("ledger.db-wal")).unwrap();
    drop(ledger);
    assert!(
        committed.len() > 30,
        "too few distinct committed states: {}",
        committed.len()
    );

    let page = usize::try_from(u32::from_be_bytes(
        wal.get(8..12).unwrap().try_into().unwrap(),
    ))
    .unwrap();
    let frame = 24 + page;
    let frames = (wal.len() - 32) / frame;
    let mut cuts: Vec<usize> = vec![0, 16, 32];
    for f in 0..=frames {
        let boundary = 32 + f * frame;
        cuts.extend([
            boundary.saturating_sub(1),
            boundary,
            boundary + 1,
            boundary + 24,
            boundary + 100,
        ]);
    }
    for _ in 0..200 {
        cuts.push(usize::try_from(rng.below(u64::try_from(wal.len()).unwrap())).unwrap());
    }
    let mut cases: Vec<Vec<u8>> = cuts
        .into_iter()
        .filter(|cut| *cut <= wal.len())
        .map(|cut| wal.get(..cut).unwrap().to_vec())
        .collect();
    for _ in 0..200 {
        let mut damaged = wal.clone();
        let at = usize::try_from(rng.below(u64::try_from(wal.len()).unwrap())).unwrap();
        if let Some(byte) = damaged.get_mut(at) {
            *byte ^= 1 << rng.below(8);
        }
        cases.push(damaged);
    }

    let mut reached = std::collections::BTreeSet::new();
    for (case, log) in cases.iter().enumerate() {
        let copy = tempfile::tempdir().unwrap();
        let copy_path = copy.path().join("ledger.db");
        std::fs::write(&copy_path, &db).unwrap();
        std::fs::write(copy.path().join("ledger.db-wal"), log).unwrap();
        let recovered = state(&copy_path);
        let Some(index) = committed.iter().position(|s| *s == recovered) else {
            panic!(
                "case {case} (log of {} bytes) recovered a state the ledger never committed: {recovered:?}",
                log.len()
            );
        };
        reached.insert(index);
        if case % 7 == 0 {
            let later: Arc<dyn Clock> =
                Arc::new(ManualClock::new(UnixTime::from_secs(1_800_000_000)));
            let reopened = SqliteLedger::open(&copy_path, Options::new(4), later).unwrap();
            let fresh = block_on(reopened.reserve(
                &SettlementKey::new("after-recovery"),
                None,
                Duration::from_secs(1),
            ));
            assert!(
                matches!(fresh, Ok(Reservation::Acquired(_))),
                "case {case}: {fresh:?}"
            );
        }
    }
    println!(
        "{} damaged logs ({frames} frames of {page} bytes): recovered to {} of {} committed states",
        cases.len(),
        reached.len(),
        committed.len()
    );
    assert!(
        reached.len() * 2 > committed.len(),
        "cuts reached too few committed states"
    );
}

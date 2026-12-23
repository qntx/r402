//! Timed measurements, not a gate (ignored by default): ledger latency and
//! throughput with `synchronous = FULL`, and the raw cost of a SQLite
//! commit at each durability level on this machine.
//!
//! `cargo test -p r402-ledger-sqlite --test bench -- --ignored --nocapture --test-threads=1`
//! (the test profile is optimised).

#![allow(
    unused_crate_dependencies,
    reason = "each test binary uses a subset of the dependencies"
)]
#![allow(clippy::tests_outside_test_module, reason = "measurements")]
#![allow(
    clippy::unwrap_used,
    clippy::print_stdout,
    reason = "measurement plumbing and output"
)]

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use futures_executor::block_on;
use r402_core::settlement::{
    Broadcast, Reservation, SettledOutcome, SettlementKey, SettlementLedger, TxRef,
};
use r402_core::time::{Clock, UnixTime};
use r402_ledger_sqlite::{Options, SqliteLedger};

struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> UnixTime {
        UnixTime::from_duration(
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap(),
        )
    }
}

fn percentile(sorted: &[Duration], p: usize) -> Duration {
    sorted
        .get((sorted.len() * p / 100).min(sorted.len().saturating_sub(1)))
        .copied()
        .unwrap_or_default()
}

fn report(name: &str, mut samples: Vec<Duration>) {
    samples.sort();
    let total: Duration = samples.iter().sum();
    let mean = total / u32::try_from(samples.len()).unwrap();
    println!(
        "{name}: n={} mean={mean:?} p50={:?} p99={:?} max={:?}",
        samples.len(),
        percentile(&samples, 50),
        percentile(&samples, 99),
        samples.last().copied().unwrap_or_default()
    );
}

fn settle_once(ledger: &SqliteLedger, n: usize, phases: &mut [Vec<Duration>; 3]) {
    let key = SettlementKey::new(format!("eip155:8453/bench/{n}"));
    let tx = Broadcast {
        context: None,
        tx: TxRef::new(format!("0x{n:064x}")).unwrap(),
        payer: Some("0xpayer".to_owned()),
    };
    let started = Instant::now();
    let Ok(Reservation::Acquired(lease)) =
        block_on(ledger.reserve(&key, None, Duration::from_secs(600)))
    else {
        return;
    };
    let reserved = Instant::now();
    block_on(ledger.record_broadcast(&lease, &tx)).unwrap();
    let recorded = Instant::now();
    let outcome = SettledOutcome::Confirmed {
        broadcast: tx,
        amount: Some("1000".parse().unwrap()),
    };
    block_on(ledger.complete(&lease, &outcome)).unwrap();
    let completed = Instant::now();
    let [reserve, record, complete] = phases;
    reserve.push(reserved - started);
    record.push(recorded - reserved);
    complete.push(completed - recorded);
}

#[test]
#[ignore = "measurement, run by hand"]
fn ledger_latency_and_throughput() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = Arc::new(
        SqliteLedger::open(
            dir.path().join("ledger.db"),
            Options::new(1_000_000),
            Arc::new(SystemClock),
        )
        .unwrap(),
    );
    let mut phases = [Vec::new(), Vec::new(), Vec::new()];
    let n = 5_000;
    let started = Instant::now();
    for i in 0..n {
        settle_once(&ledger, i, &mut phases);
    }
    let elapsed = started.elapsed();
    let [reserve, record, complete] = phases;
    report("reserve", reserve);
    report("record_broadcast", record);
    report("complete", complete);
    println!(
        "sequential: {n} settlements (3 commits each) in {elapsed:?} = {:.0} settlements/s",
        f64::from(u32::try_from(n).unwrap()) / elapsed.as_secs_f64()
    );

    concurrent(&ledger, 16, 1_000, n);
}

fn caller(ledger: &SqliteLedger, first: usize, count: usize) {
    let mut phases = [Vec::new(), Vec::new(), Vec::new()];
    for i in first..first + count {
        settle_once(ledger, i, &mut phases);
    }
}

fn concurrent(ledger: &Arc<SqliteLedger>, threads: usize, per_thread: usize, offset: usize) {
    let began = Instant::now();
    std::thread::scope(|scope| {
        for t in 0..threads {
            let ledger = Arc::clone(ledger);
            scope.spawn(move || caller(&ledger, offset + t * per_thread, per_thread));
        }
    });
    let elapsed = began.elapsed();
    println!(
        "{threads} concurrent callers: {} settlements in {elapsed:?} = {:.0} settlements/s",
        threads * per_thread,
        f64::from(u32::try_from(threads * per_thread).unwrap()) / elapsed.as_secs_f64()
    );
}

#[test]
#[ignore = "measurement, run by hand"]
fn raw_commit_cost_by_durability() {
    for (name, pragmas) in [
        ("synchronous=OFF", "PRAGMA synchronous=OFF;"),
        ("synchronous=NORMAL", "PRAGMA synchronous=NORMAL;"),
        ("synchronous=FULL (the ledger)", "PRAGMA synchronous=FULL;"),
        (
            "synchronous=FULL + fullfsync (macOS F_FULLFSYNC)",
            "PRAGMA synchronous=FULL; PRAGMA fullfsync=ON;",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let conn = rusqlite::Connection::open(dir.path().join("raw.db")).unwrap();
        conn.execute_batch(&format!(
            "PRAGMA journal_mode=WAL; {pragmas} CREATE TABLE t (k TEXT PRIMARY KEY, v INTEGER) STRICT;"
        ))
        .unwrap();
        let mut samples = Vec::new();
        for i in 0..2_000 {
            let started = Instant::now();
            conn.execute_batch(&format!(
                "BEGIN IMMEDIATE; INSERT INTO t VALUES ('k{i}', {i}); COMMIT;"
            ))
            .unwrap();
            samples.push(started.elapsed());
        }
        report(name, samples);
    }
}

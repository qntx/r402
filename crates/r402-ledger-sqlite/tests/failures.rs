//! Storage failures fail closed with the documented error: damaged files,
//! foreign schemas, another process's lock and a full writer queue.

#![allow(
    unused_crate_dependencies,
    reason = "each test binary uses a subset of the dependencies"
)]
#![allow(
    clippy::tests_outside_test_module,
    reason = "independent failure-injection cases"
)]
#![allow(clippy::unwrap_used, clippy::panic, reason = "test assertions")]

use std::fs;
use std::io::{BufRead, BufReader, Read, Seek, Write};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use futures_executor::block_on;
use r402_core::settlement::{
    Broadcast, LedgerError, Reservation, SettledOutcome, SettlementKey, SettlementLedger, TxRef,
};
use r402_core::time::{Clock, UnixTime};
use r402_ledger_sqlite::{OpenError, Options, SqliteLedger, StorageFault};
use r402_testkit::time::ManualClock;
use rusqlite::Connection;

const TTL: Duration = Duration::from_secs(300);

fn clock() -> Arc<dyn Clock> {
    Arc::new(ManualClock::new(UnixTime::from_secs(1_700_000_000)))
}

fn key(name: &str) -> SettlementKey {
    SettlementKey::new(format!("eip155:8453/key/{name}"))
}

fn unavailable(fault: StorageFault) -> LedgerError {
    LedgerError::Unavailable(fault.to_string())
}

fn open_error(path: &Path, options: Options) -> OpenError {
    SqliteLedger::open(path, options, clock()).unwrap_err()
}

fn assert_open_storage(path: &Path, options: Options, expected: StorageFault) {
    match open_error(path, options) {
        OpenError::Storage(actual) => {
            assert_eq!(
                actual, expected,
                "the open failure is the expected storage fault"
            );
        }
        other => panic!("expected storage fault {expected:?}, got {other:?}"),
    }
}

fn create_closed_ledger(path: &Path) {
    drop(SqliteLedger::open(path, Options::new(8), clock()).unwrap());
}

#[cfg(unix)]
#[test]
fn a_read_only_file_fails_to_open() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger.db");
    create_closed_ledger(&path);
    let mut permissions = fs::metadata(&path).unwrap().permissions();
    permissions.set_mode(0o444);
    fs::set_permissions(&path, permissions).unwrap();
    let observed = open_error(&path, Options::new(8));
    let mut restore = fs::metadata(&path).unwrap().permissions();
    restore.set_mode(0o644);
    fs::set_permissions(&path, restore).unwrap();
    assert!(
        matches!(observed, OpenError::Storage(StorageFault::ReadOnly)),
        "a read-only file opens as Storage(ReadOnly), got {observed:?}"
    );
}

#[cfg(unix)]
#[test]
fn a_read_only_directory_fails_to_open() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger.db");
    create_closed_ledger(&path);
    let mut permissions = fs::metadata(dir.path()).unwrap().permissions();
    permissions.set_mode(0o555);
    fs::set_permissions(dir.path(), permissions).unwrap();
    let observed = open_error(&path, Options::new(8));
    let mut restore = fs::metadata(dir.path()).unwrap().permissions();
    restore.set_mode(0o755);
    fs::set_permissions(dir.path(), restore).unwrap();
    assert!(
        matches!(observed, OpenError::Storage(StorageFault::ReadOnly)),
        "a read-only directory opens as the observed storage fault, got {observed:?}"
    );
}

#[test]
fn a_directory_at_the_database_path_fails_to_open() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger.db");
    fs::create_dir(&path).unwrap();
    assert_open_storage(&path, Options::new(8), StorageFault::CannotOpen);
}

#[test]
fn a_file_with_a_corrupted_header_fails_to_open() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger.db");
    fs::write(&path, b"not a database".repeat(8)).unwrap();
    assert_open_storage(&path, Options::new(8), StorageFault::Corrupt);
}

fn corrupt_pages_after_the_first(path: &Path) {
    let conn = Connection::open(path).unwrap();
    let page_size: i64 = conn
        .pragma_query_value(None, "page_size", |row| row.get(0))
        .unwrap();
    let page_count: i64 = conn
        .pragma_query_value(None, "page_count", |row| row.get(0))
        .unwrap();
    drop(conn);
    let page_size = usize::try_from(page_size).unwrap();
    let page_count = usize::try_from(page_count).unwrap();
    let garbage_len = page_size * page_count.saturating_sub(1);
    let offset = u64::try_from(page_size).unwrap();
    let mut file = fs::OpenOptions::new().write(true).open(path).unwrap();
    file.seek(std::io::SeekFrom::Start(offset)).unwrap();
    file.write_all(&vec![0xa5; garbage_len]).unwrap();
}

#[test]
fn corrupted_pages_fail_closed_at_open_or_first_use() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger.db");
    let setup = SqliteLedger::open(&path, Options::new(8), clock()).unwrap();
    for n in 0..3 {
        let answer = block_on(setup.reserve(&key(&format!("reserved-{n}")), None, TTL)).unwrap();
        assert!(
            matches!(answer, Reservation::Acquired(_)),
            "setup reservation {n} is acquired, got {answer:?}"
        );
    }
    drop(setup);
    corrupt_pages_after_the_first(&path);

    let reopened = match SqliteLedger::open(&path, Options::new(8), clock()) {
        Ok(ledger) => ledger,
        other => panic!("SQLite detects the damaged pages only on first use, got {other:?}"),
    };
    let answer = block_on(reopened.reserve(&key("reserved-0"), None, TTL));
    assert_eq!(
        answer,
        Err(unavailable(StorageFault::Corrupt)),
        "the first use of a corrupt database fails closed"
    );
}

fn broadcast() -> Broadcast {
    Broadcast {
        context: None,
        tx: TxRef::new("0xtx-malformed").unwrap(),
        payer: Some("0xpayer".to_owned()),
    }
}

fn malformed_row_fails_closed(case: &str, update: &str) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger.db");
    let damaged = key(case);
    let setup = SqliteLedger::open(&path, Options::new(8), clock()).unwrap();
    let reserved = block_on(setup.reserve(&damaged, None, TTL)).unwrap();
    let Reservation::Acquired(lease) = reserved else {
        panic!("setup reservation is acquired, got {reserved:?}");
    };
    let outcome = SettledOutcome::Confirmed {
        broadcast: broadcast(),
        amount: None,
    };
    block_on(setup.complete(&lease, &outcome)).unwrap();
    drop(setup);

    let conn = Connection::open(&path).unwrap();
    conn.execute(update, [damaged.as_str()]).unwrap();
    drop(conn);

    let reopened = SqliteLedger::open(&path, Options::new(8), clock()).unwrap();
    let malformed = block_on(reopened.reserve(&damaged, None, TTL));
    assert_eq!(
        malformed,
        Err(unavailable(StorageFault::Malformed)),
        "case {case}: the malformed row fails closed"
    );
    let other = block_on(reopened.reserve(&key(&format!("{case}-other")), None, TTL));
    assert!(
        matches!(other, Ok(Reservation::Acquired(_))),
        "case {case}: another key still reserves normally, got {other:?}"
    );
}

#[test]
fn malformed_rows_fail_closed_per_row() {
    for (case, update) in [
        ("state", "UPDATE settlements SET state = 7 WHERE key = ?1"),
        (
            "claimant",
            "UPDATE settlements SET claimant = '' WHERE key = ?1",
        ),
        (
            "outcome",
            "UPDATE settlements SET outcome = '{\"v\":2,\"result\":\"confirmed\"}' WHERE key = ?1",
        ),
    ] {
        malformed_row_fails_closed(case, update);
    }
}

#[test]
fn a_schema_from_the_future_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger.db");
    create_closed_ledger(&path);
    let conn = Connection::open(&path).unwrap();
    conn.pragma_update(None, "user_version", 4).unwrap();
    drop(conn);
    let observed = open_error(&path, Options::new(8));
    assert!(
        matches!(observed, OpenError::UnsupportedVersion(4)),
        "version 3 is refused as unsupported, got {observed:?}"
    );
}

fn foreign_objects(path: &Path) -> Vec<Vec<String>> {
    let conn = Connection::open(path).unwrap();
    conn.prepare(concat!(
        "SELECT type, name, tbl_name, sql FROM sqlite_schema ",
        "WHERE tbl_name = 'other' OR name = 'other' ORDER BY name",
    ))
    .unwrap()
    .query_map([], |row| {
        Ok(vec![
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
        ])
    })
    .unwrap()
    .collect::<Result<Vec<_>, _>>()
    .unwrap()
}

fn create_other_objects(conn: &Connection) {
    conn.execute_batch("CREATE TABLE other(x); CREATE INDEX other_x ON other(x)")
        .unwrap();
}

fn exercise_one_round(ledger: &SqliteLedger, name: &str) {
    let answer = block_on(ledger.reserve(&key(name), None, TTL)).unwrap();
    let Reservation::Acquired(lease) = answer else {
        panic!("reservation is acquired, got {answer:?}");
    };
    let outcome = SettledOutcome::Confirmed {
        broadcast: broadcast(),
        amount: None,
    };
    block_on(ledger.complete(&lease, &outcome)).unwrap();
}

fn assert_unrelated_objects_are_left_alone(path: &Path, foreign_first: bool, name: &str) {
    if foreign_first {
        let conn = Connection::open(path).unwrap();
        create_other_objects(&conn);
        drop(conn);
    } else {
        create_closed_ledger(path);
        let conn = Connection::open(path).unwrap();
        create_other_objects(&conn);
        drop(conn);
    }
    let before = foreign_objects(path);
    let ledger = SqliteLedger::open(path, Options::new(8), clock()).unwrap();
    exercise_one_round(&ledger, name);
    drop(ledger);
    let after = foreign_objects(path);
    assert_eq!(
        before, after,
        "unrelated objects are byte-identical after the ledger round"
    );
    drop(SqliteLedger::open(path, Options::new(8), clock()).unwrap());
}

#[test]
fn unrelated_tables_beside_the_ledger_are_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    assert_unrelated_objects_are_left_alone(
        &dir.path().join("foreign-first.db"),
        true,
        "foreign-first",
    );
    assert_unrelated_objects_are_left_alone(
        &dir.path().join("ledger-first.db"),
        false,
        "ledger-first",
    );
}

#[test]
fn altered_ledger_objects_are_not_ledgers() {
    let dir = tempfile::tempdir().unwrap();
    for (case, statement) in [
        ("extra-index", "CREATE INDEX extra ON settlements(payer)"),
        (
            "ledger-trigger",
            "CREATE TRIGGER ledger_trigger AFTER INSERT ON ledger BEGIN SELECT 1; END",
        ),
        (
            "borrowed-name",
            "CREATE TABLE other(x); CREATE TRIGGER settlements_by_expiry AFTER INSERT ON other BEGIN SELECT 1; END",
        ),
    ] {
        let path = dir.path().join(format!("{case}.db"));
        create_closed_ledger(&path);
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(statement).unwrap();
        drop(conn);
        let observed = open_error(&path, Options::new(8));
        assert!(
            matches!(observed, OpenError::NotALedger),
            "case {case}: an altered schema is not a ledger, got {observed:?}"
        );
    }
}

struct LockHolder {
    child: Child,
    stdin: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
}

impl LockHolder {
    fn close(&mut self) -> Option<ExitStatus> {
        self.stdin.take()?;
        let mut rest = String::new();
        self.output.read_to_string(&mut rest).ok()?;
        self.child.wait().ok()
    }

    fn release(mut self) -> ExitStatus {
        self.close().unwrap()
    }
}

impl Drop for LockHolder {
    fn drop(&mut self) {
        let _status: Option<ExitStatus> = self.close();
    }
}

fn spawn_lock_holder(path: &Path) -> LockHolder {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "helper_process_lock_holder",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("R402_SQL_LOCK_HOLDER", path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut output = BufReader::new(stdout);
    let mut line = String::new();
    let mut locked = false;
    while output.read_line(&mut line).unwrap() != 0 {
        if line.trim_end() == "locked" {
            locked = true;
            break;
        }
        line.clear();
    }
    if !locked {
        drop(child.kill());
        drop(child.wait());
        panic!("the lock-holder helper exited before reporting its lock");
    }
    LockHolder {
        child,
        stdin: Some(stdin),
        output,
    }
}

#[test]
fn helper_process_lock_holder() {
    let Ok(path) = std::env::var("R402_SQL_LOCK_HOLDER") else {
        return;
    };
    let conn = Connection::open(PathBuf::from(path)).unwrap();
    conn.execute_batch("BEGIN EXCLUSIVE").unwrap();
    let stdout = std::io::stdout();
    let mut stdout = stdout.lock();
    writeln!(stdout, "\nlocked").unwrap();
    stdout.flush().unwrap();
    let mut input = Vec::new();
    std::io::stdin().read_to_end(&mut input).unwrap();
    conn.execute_batch("ROLLBACK").unwrap();
}

const fn timed_options(busy_timeout: Duration) -> Options {
    Options {
        busy_timeout,
        ..Options::new(8)
    }
}

#[test]
fn a_lock_held_by_another_process_fails_closed_until_released() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger.db");
    let options = timed_options(Duration::from_millis(200));
    let ledger = SqliteLedger::open(&path, options, clock()).unwrap();
    let holder = spawn_lock_holder(&path);

    let started = Instant::now();
    let busy = block_on(ledger.reserve(&key("locked"), None, TTL));
    let elapsed = started.elapsed();
    let opening = SqliteLedger::open(&path, options, clock());
    let status = holder.release();
    let after = block_on(ledger.reserve(&key("locked"), None, TTL));

    assert!(
        status.success(),
        "the lock-holder helper exits successfully"
    );
    assert_eq!(
        busy,
        Err(unavailable(StorageFault::Busy)),
        "a reserve past the busy timeout fails with Busy"
    );
    assert!(
        elapsed >= Duration::from_millis(200),
        "the reserve waited for the busy timeout, elapsed {elapsed:?}"
    );
    match opening {
        Err(OpenError::Storage(StorageFault::Busy)) => {}
        other => panic!("opening the locked database fails with Busy, got {other:?}"),
    }
    assert!(
        matches!(after, Ok(Reservation::Acquired(_))),
        "the same ledger reserves after the lock is released, got {after:?}"
    );
}

#[test]
fn stats_answers_while_another_process_holds_the_write_lock() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger.db");
    let ledger = SqliteLedger::open(&path, Options::new(8), clock()).unwrap();
    block_on(ledger.reserve(&key("counted"), None, TTL)).unwrap();
    let holder = spawn_lock_holder(&path);

    let stats = block_on(ledger.stats());
    let status = holder.release();

    assert!(
        status.success(),
        "the lock-holder helper exits successfully"
    );
    assert_eq!(
        stats.map(|stats| stats.reserved),
        Ok(1),
        "stats reads while the other process holds BEGIN EXCLUSIVE"
    );
}

#[test]
fn a_full_queue_refuses_more_calls_without_waiting() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger.db");
    let options = Options {
        queue: NonZeroUsize::new(1).unwrap(),
        busy_timeout: Duration::from_secs(2),
        ..Options::new(8)
    };
    let ledger = SqliteLedger::open(&path, options, clock()).unwrap();
    let holder = spawn_lock_holder(&path);
    let keys = (0..6)
        .map(|n| key(&format!("queued-{n}")))
        .collect::<Vec<_>>();
    let mut futures = keys
        .iter()
        .map(|key| ledger.reserve(key, None, TTL))
        .collect::<Vec<_>>();
    let mut context = Context::from_waker(Waker::noop());
    let mut refused = 0_usize;
    let mut pending = Vec::new();
    for (index, future) in futures.iter_mut().enumerate() {
        match future.as_mut().poll(&mut context) {
            Poll::Pending => pending.push(index),
            Poll::Ready(Err(error)) if error == unavailable(StorageFault::QueueFull) => {
                refused += 1;
            }
            Poll::Ready(other) => panic!("the first poll is pending or QueueFull, got {other:?}"),
        }
    }
    let status = holder.release();
    let mut completed = Vec::new();
    for index in pending {
        let future = futures.get_mut(index).unwrap();
        completed.push(block_on(future.as_mut()));
    }

    assert!(
        status.success(),
        "the lock-holder helper exits successfully"
    );
    assert!(
        refused >= 1,
        "at least one call is refused by the full queue, refused {refused}"
    );
    for answer in completed {
        assert!(
            matches!(answer, Ok(Reservation::Acquired(_))),
            "a queued call completes after the lock is released, got {answer:?}"
        );
    }
}

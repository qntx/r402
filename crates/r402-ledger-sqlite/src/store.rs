//! The ledger over one SQLite connection, run by the writer thread: every
//! call is one `BEGIN IMMEDIATE` transaction that reads the clock once,
//! after it holds the write lock.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use r402_core::settlement::{
    Broadcast, ClaimantKey, Completion, Lease, LedgerError, LedgerStats, Reservation,
    SettledOutcome, SettlementKey,
};
use r402_core::time::{Clock, UnixTime};
use rusqlite::{
    Connection, MAIN_DB, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};

use crate::error::{OpenError, StorageFault};
use crate::format::{Columns, PENDING, RESERVED, Row, RowState, SCHEMA_VERSION, SETTLED, nanos};

const SCHEMA: &str = "
CREATE TABLE settlements (
    key       TEXT    NOT NULL PRIMARY KEY,
    holder    INTEGER NOT NULL,
    reconcile INTEGER NOT NULL,
    claimant  TEXT,
    state     INTEGER NOT NULL,
    tx        TEXT,
    payer     TEXT,
    outcome   TEXT,
    expires   INTEGER NOT NULL,
    since     INTEGER NOT NULL
) STRICT, WITHOUT ROWID;
CREATE INDEX settlements_by_expiry ON settlements (expires);
CREATE TABLE ledger (
    id         INTEGER NOT NULL PRIMARY KEY CHECK (id = 0),
    next_token INTEGER NOT NULL,
    rows       INTEGER NOT NULL
) STRICT;
INSERT INTO ledger (id, next_token, rows) VALUES (0, 0, 0);
";

const OBJECTS: &str = "SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY name";

const SELECT_ROW: &str = "SELECT holder, reconcile, claimant, state, tx, payer, outcome, expires, since \
     FROM settlements WHERE key = ?1";

const INSERT_ROW: &str = "INSERT INTO settlements \
     (key, holder, reconcile, claimant, state, tx, payer, outcome, expires, since) \
     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)";

const UPDATE_ROW: &str = "UPDATE settlements SET holder = ?2, reconcile = ?3, claimant = ?4, \
     state = ?5, tx = ?6, payer = ?7, outcome = ?8, expires = ?9, since = ?10 WHERE key = ?1";

fn tally(rows: Vec<(i64, i64, i64)>, now: UnixTime) -> Result<LedgerStats, StorageFault> {
    let mut stats = LedgerStats::default();
    let mut oldest: Option<UnixTime> = None;
    for (state, count, min_since) in rows {
        let count = usize::try_from(count).map_err(|_| StorageFault::Malformed)?;
        let since = u64::try_from(min_since).map_err(|_| StorageFault::Malformed)?;
        match state {
            RESERVED => stats.reserved = count,
            PENDING => {
                stats.pending = count;
                oldest = Some(UnixTime::from_duration(Duration::from_nanos(since)));
            }
            SETTLED => stats.settled = count,
            _ => return Err(StorageFault::Malformed),
        }
    }
    stats.oldest_pending = oldest.map(|since| now.saturating_since(since));
    Ok(stats)
}

const STATS: &str = "SELECT state, count(*), min(since) FROM settlements \
     WHERE expires > ?1 GROUP BY state";

type Step<T> = Result<Result<T, LedgerError>, StorageFault>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    Holder,
    Reconciler,
}

/// The connection, the clock and the capacity; owned by the writer thread.
pub(crate) struct Store {
    conn: Connection,
    clock: Arc<dyn Clock>,
    capacity: i64,
}

fn count(n: usize) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

fn objects(conn: &Connection) -> Result<Vec<[Option<String>; 4]>, StorageFault> {
    let mut statement = conn.prepare(OBJECTS)?;
    let rows = statement
        .query_map([], |r| Ok([r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?]))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

impl Store {
    /// Opens `path`, configures the connection and creates or checks the
    /// schema.
    pub(crate) fn open(
        path: &Path,
        capacity: usize,
        busy_timeout: Duration,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, OpenError> {
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_EXRESCODE;
        let conn = Connection::open_with_flags(path, flags).map_err(StorageFault::from)?;
        conn.busy_timeout(busy_timeout)
            .map_err(StorageFault::from)?;
        if conn.is_readonly(MAIN_DB).map_err(StorageFault::from)? {
            return Err(StorageFault::ReadOnly.into());
        }
        let mode: String = conn
            .pragma_update_and_check(None, "journal_mode", "WAL", |r| r.get(0))
            .map_err(StorageFault::from)?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(OpenError::JournalMode);
        }
        for (pragma, value) in [
            ("synchronous", "FULL"),
            ("trusted_schema", "OFF"),
            ("cell_size_check", "ON"),
        ] {
            conn.pragma_update(None, pragma, value)
                .map_err(StorageFault::from)?;
        }
        let mut store = Self {
            conn,
            clock,
            capacity: count(capacity),
        };
        store.initialise()?;
        Ok(store)
    }

    fn initialise(&mut self) -> Result<(), OpenError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(StorageFault::from)?;
        let version: i32 = tx
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .map_err(StorageFault::from)?;
        let found = objects(&tx)?;
        match version {
            0 if found.is_empty() => {
                tx.execute_batch(SCHEMA).map_err(StorageFault::from)?;
                tx.pragma_update(None, "user_version", SCHEMA_VERSION)
                    .map_err(StorageFault::from)?;
            }
            0 => return Err(OpenError::NotALedger),
            SCHEMA_VERSION => {
                let reference = Connection::open_in_memory().map_err(StorageFault::from)?;
                reference
                    .execute_batch(SCHEMA)
                    .map_err(StorageFault::from)?;
                if found != objects(&reference)? {
                    return Err(OpenError::NotALedger);
                }
            }
            other => return Err(OpenError::UnsupportedVersion(other)),
        }
        tx.commit().map_err(StorageFault::from)?;
        Ok(())
    }

    /// Runs `body` in one immediate transaction with the clock read after
    /// the write lock is held, and commits unless storage failed (a
    /// refused call changed nothing, so committing it is harmless).
    fn run<T>(
        &mut self,
        body: impl FnOnce(&Transaction<'_>, UnixTime) -> Step<T>,
    ) -> Result<T, LedgerError> {
        let clock = &self.clock;
        let conn = &mut self.conn;
        let step = || -> Step<T> {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let answer = body(&tx, clock.now())?;
            tx.commit()?;
            Ok(answer)
        };
        step()?
    }

    /// Runs `body` in a deferred transaction: a pure read never takes the
    /// write lock, so it answers while another process writes.
    fn read<T>(
        &mut self,
        body: impl FnOnce(&Transaction<'_>, UnixTime) -> Step<T>,
    ) -> Result<T, LedgerError> {
        let clock = &self.clock;
        let conn = &mut self.conn;
        let step = || -> Step<T> {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
            let answer = body(&tx, clock.now())?;
            tx.commit()?;
            Ok(answer)
        };
        step()?
    }

    /// Runs `body` on the live row `lease` names, with the lease's role;
    /// [`LedgerError::LeaseLost`] when there is none.
    fn with_lease<T>(
        &mut self,
        lease: &Lease,
        body: impl FnOnce(&Transaction<'_>, Row, Role, UnixTime) -> Step<T>,
    ) -> Result<T, LedgerError> {
        self.run(|tx, now| {
            let found = load(tx, lease.key())?.filter(|row| live(row, now));
            let Some((row, role)) =
                found.and_then(|row| role_of(&row, lease.token()).map(|role| (row, role)))
            else {
                return Ok(Err(LedgerError::LeaseLost));
            };
            body(tx, row, role, now)
        })
    }

    pub(crate) fn reserve(
        &mut self,
        key: &SettlementKey,
        claimant: Option<&ClaimantKey>,
        ttl: Duration,
    ) -> Result<Reservation, LedgerError> {
        let capacity = self.capacity;
        self.run(|tx, now| {
            let existing = load(tx, key)?;
            if let Some(row) = existing.as_ref().filter(|row| live(row, now)) {
                return Ok(Ok(reservation(row)));
            }
            let (next, mut rows) = counters(tx)?;
            if existing.is_some() {
                rows -=
                    count(tx.execute("DELETE FROM settlements WHERE key = ?1", [key.as_str()])?);
            }
            if rows >= capacity {
                rows -=
                    count(tx.execute("DELETE FROM settlements WHERE expires <= ?1", [nanos(now)])?);
            }
            if rows >= capacity {
                set_counters(tx, next, rows)?;
                return Ok(Err(LedgerError::Full));
            }
            let tokens = (
                u64::try_from(next).ok(),
                next.checked_add(1).and_then(|t| u64::try_from(t).ok()),
                next.checked_add(2),
            );
            let (Some(holder), Some(reconcile), Some(after)) = tokens else {
                return Err(StorageFault::TokensExhausted);
            };
            let row = Row {
                key: key.clone(),
                holder,
                reconcile,
                claimant: claimant.cloned(),
                state: RowState::Reserved,
                expires: now.saturating_add(ttl),
                since: now,
            };
            write(tx, INSERT_ROW, &row)?;
            set_counters(tx, after, rows.saturating_add(1))?;
            Ok(Ok(Reservation::Acquired(Lease::new(key.clone(), holder))))
        })
    }

    pub(crate) fn record_broadcast(
        &mut self,
        lease: &Lease,
        broadcast: &Broadcast,
    ) -> Result<(), LedgerError> {
        self.with_lease(lease, |tx, mut row, role, now| match (&row.state, role) {
            (RowState::Reserved, Role::Holder) => {
                row.state = RowState::Pending(broadcast.clone());
                row.since = now;
                write(tx, UPDATE_ROW, &row)?;
                Ok(Ok(()))
            }
            (RowState::Pending(recorded), Role::Holder) if recorded == broadcast => Ok(Ok(())),
            _ => Ok(Err(LedgerError::Conflict)),
        })
    }

    pub(crate) fn complete(
        &mut self,
        lease: &Lease,
        outcome: &SettledOutcome,
    ) -> Result<Completion, LedgerError> {
        self.with_lease(lease, |tx, mut row, _, now| match &row.state {
            RowState::Reserved | RowState::Pending(_) => {
                row.state = RowState::Settled(outcome.clone());
                row.since = now;
                write(tx, UPDATE_ROW, &row)?;
                Ok(Ok(Completion::Stored))
            }
            RowState::Settled(recorded) if recorded == outcome => Ok(Ok(Completion::AlreadyStored)),
            RowState::Settled(_) => Ok(Err(LedgerError::Conflict)),
        })
    }

    pub(crate) fn release(&mut self, lease: &Lease) -> Result<(), LedgerError> {
        self.with_lease(lease, |tx, row, role, _| match (&row.state, role) {
            (RowState::Reserved | RowState::Pending(_), Role::Holder) => {
                let (next, rows) = counters(tx)?;
                let deleted =
                    tx.execute("DELETE FROM settlements WHERE key = ?1", [row.key.as_str()])?;
                set_counters(tx, next, rows - count(deleted))?;
                Ok(Ok(()))
            }
            _ => Ok(Err(LedgerError::Conflict)),
        })
    }

    pub(crate) fn stats(&mut self) -> Result<LedgerStats, LedgerError> {
        self.read(|tx, now| {
            let mut statement = tx.prepare(STATS)?;
            let rows = statement
                .query_map([nanos(now)], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            tally(rows, now).map(Ok)
        })
    }

    pub(crate) fn sweep(&mut self, max_rows: usize) -> Result<usize, LedgerError> {
        self.run(|tx, now| {
            let (next, rows) = counters(tx)?;
            let deleted = tx.execute(
                "DELETE FROM settlements WHERE key IN \
                 (SELECT key FROM settlements WHERE expires <= ?1 ORDER BY expires LIMIT ?2)",
                [nanos(now), count(max_rows)],
            )?;
            set_counters(tx, next, rows - count(deleted))?;
            Ok(Ok(deleted))
        })
    }
}

fn live(row: &Row, now: UnixTime) -> bool {
    nanos(row.expires) > nanos(now)
}

const fn role_of(row: &Row, token: u64) -> Option<Role> {
    if row.holder == token {
        Some(Role::Holder)
    } else if row.reconcile == token {
        Some(Role::Reconciler)
    } else {
        None
    }
}

fn reservation(row: &Row) -> Reservation {
    match &row.state {
        RowState::Reserved => Reservation::InFlight,
        RowState::Pending(broadcast) => Reservation::Pending {
            lease: Lease::new(row.key.clone(), row.reconcile),
            broadcast: broadcast.clone(),
            claimant: row.claimant.clone(),
        },
        RowState::Settled(outcome) => Reservation::Settled {
            outcome: outcome.clone(),
            claimant: row.claimant.clone(),
        },
    }
}

fn load(tx: &Transaction<'_>, key: &SettlementKey) -> Result<Option<Row>, StorageFault> {
    let columns = tx
        .query_row(SELECT_ROW, [key.as_str()], |r| {
            Ok(Columns {
                key: key.as_str().to_owned(),
                holder: r.get(0)?,
                reconcile: r.get(1)?,
                claimant: r.get(2)?,
                state: r.get(3)?,
                tx: r.get(4)?,
                payer: r.get(5)?,
                outcome: r.get(6)?,
                expires: r.get(7)?,
                since: r.get(8)?,
            })
        })
        .optional()?;
    columns
        .map(|columns| Row::decode(&columns))
        .transpose()
        .map_err(|_| StorageFault::Malformed)
}

fn write(tx: &Transaction<'_>, sql: &str, row: &Row) -> Result<(), StorageFault> {
    let c = row.encode().map_err(|_| StorageFault::Unstorable)?;
    tx.execute(
        sql,
        params![
            c.key,
            c.holder,
            c.reconcile,
            c.claimant,
            c.state,
            c.tx,
            c.payer,
            c.outcome,
            c.expires,
            c.since
        ],
    )?;
    Ok(())
}

fn counters(tx: &Transaction<'_>) -> Result<(i64, i64), StorageFault> {
    let (next, rows): (i64, i64) = tx.query_row(
        "SELECT next_token, rows FROM ledger WHERE id = 0",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if next < 0 || rows < 0 {
        return Err(StorageFault::Malformed);
    }
    Ok((next, rows))
}

fn set_counters(tx: &Transaction<'_>, next: i64, rows: i64) -> Result<(), StorageFault> {
    if rows < 0 {
        return Err(StorageFault::Malformed);
    }
    tx.execute(
        "UPDATE ledger SET next_token = ?1, rows = ?2 WHERE id = 0",
        [next, rows],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic, reason = "test assertions")]

    use std::sync::Arc;

    use r402_core::settlement::{LedgerError, Reservation, SettlementKey};
    use r402_core::time::{Clock, UnixTime};
    use r402_testkit::time::ManualClock;

    use super::Store;
    use crate::StorageFault;

    fn clock() -> Arc<dyn Clock> {
        Arc::new(ManualClock::new(UnixTime::from_secs(1_700_000_000)))
    }

    fn disk_full() -> LedgerError {
        LedgerError::Unavailable(StorageFault::DiskFull.to_string())
    }

    #[test]
    fn disk_full_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger.db");
        let mut store =
            Store::open(&path, 10_000, std::time::Duration::from_secs(1), clock()).unwrap();
        let first = SettlementKey::new("eip155:8453/key/first");
        let initial = store
            .reserve(&first, None, std::time::Duration::from_secs(300))
            .unwrap();
        assert!(
            matches!(initial, Reservation::Acquired(_)),
            "the initial reservation is acquired, got {initial:?}"
        );
        let page_count: i64 = store
            .conn
            .pragma_query_value(None, "page_count", |row| row.get(0))
            .unwrap();
        store
            .conn
            .pragma_update(None, "max_page_count", page_count)
            .unwrap();

        let mut full_at = None;
        for index in 0..2_000 {
            let key = SettlementKey::new(format!("{}{index}", "x".repeat(2_000)));
            match store.reserve(&key, None, std::time::Duration::from_secs(300)) {
                Ok(Reservation::Acquired(_)) => {}
                Err(error) if error == disk_full() => {
                    full_at = Some(index);
                    break;
                }
                other => panic!("reservations either acquire or fail DiskFull, got {other:?}"),
            }
        }
        assert!(
            full_at.is_some(),
            "the database size limit makes a reservation fail DiskFull"
        );
        let first_again = store
            .reserve(&first, None, std::time::Duration::from_secs(300))
            .unwrap();
        assert_eq!(
            first_again,
            Reservation::InFlight,
            "the first row is still intact and in flight"
        );
        let recorded: i64 = store
            .conn
            .query_row("SELECT rows FROM ledger", [], |row| row.get(0))
            .unwrap();
        let actual: i64 = store
            .conn
            .query_row("SELECT count(*) FROM settlements", [], |row| row.get(0))
            .unwrap();
        assert_eq!(
            recorded, actual,
            "the row counter matches the committed rows after the failed reservation"
        );
    }
}

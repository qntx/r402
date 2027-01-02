//! The ledger state machine over one synchronous SQL connection.

use std::sync::Arc;
use std::time::Duration;

use r402_core::BoxFuture;
use r402_core::settlement::{
    Broadcast, ClaimantKey, Completion, Lease, LedgerError, LedgerStats, Reservation,
    SettledOutcome, SettlementKey, SettlementLedger,
};
use r402_core::time::{Clock, UnixTime};

use crate::connection::{Access, Connection, Value};
use crate::error::{OpenError, StorageFault};
use crate::format::{
    Columns, FINALIZED_FAILURE, PENDING, RESERVED, Row, RowState, SCHEMA_VERSION, SETTLED, nanos,
};

pub(crate) const CREATE_SETTLEMENTS: &str = "CREATE TABLE settlements (
    key       TEXT    NOT NULL PRIMARY KEY,
    holder    INTEGER NOT NULL,
    reconcile INTEGER NOT NULL,
    claimant  TEXT,
    state     INTEGER NOT NULL,
    tx        TEXT,
    payer     TEXT,
    context   TEXT,
    outcome   TEXT,
    expires   INTEGER NOT NULL,
    since     INTEGER NOT NULL
) STRICT, WITHOUT ROWID";

pub(crate) const CREATE_EXPIRY_INDEX: &str =
    "CREATE INDEX settlements_by_expiry ON settlements (expires)";

pub(crate) const CREATE_LEDGER: &str = "CREATE TABLE ledger (
    id         INTEGER NOT NULL PRIMARY KEY CHECK (id = 0),
    next_token INTEGER NOT NULL,
    rows       INTEGER NOT NULL
) STRICT";

pub(crate) const INSERT_COUNTER: &str =
    "INSERT INTO ledger (id, next_token, rows) VALUES (0, 0, 0)";

pub(crate) const SCHEMA_STATEMENTS: [&str; 4] = [
    CREATE_SETTLEMENTS,
    CREATE_EXPIRY_INDEX,
    CREATE_LEDGER,
    INSERT_COUNTER,
];

const OBJECTS: &str = "SELECT type, name, tbl_name, sql FROM sqlite_schema \
     WHERE name NOT LIKE '\\_cf\\_%' ESCAPE '\\' \
     AND name NOT LIKE '\\_\\_cf\\_%' ESCAPE '\\' ORDER BY name";

const SELECT_ROW: &str = "SELECT CAST(holder AS TEXT), CAST(reconcile AS TEXT), claimant, \
     CAST(state AS TEXT), tx, payer, context, outcome, CAST(expires AS TEXT), CAST(since AS TEXT) \
     FROM settlements WHERE key = ?";

const INSERT_ROW: &str = "INSERT INTO settlements \
     (key, holder, reconcile, claimant, state, tx, payer, context, outcome, expires, since) \
     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)";

const UPDATE_ROW: &str = "UPDATE settlements SET holder = ?, reconcile = ?, claimant = ?, \
     state = ?, tx = ?, payer = ?, context = ?, outcome = ?, expires = ?, since = ? WHERE key = ?";

const STATS: &str = "SELECT CAST(state AS TEXT), CAST(count(*) AS TEXT), \
     CAST(min(since) AS TEXT) FROM settlements WHERE expires > ? OR (context IS NOT NULL AND state != 3) GROUP BY state";

const COUNTERS: &str = "SELECT CAST(next_token AS TEXT), CAST(rows AS TEXT) \
     FROM ledger WHERE id = 0";

const SET_COUNTERS: &str = "UPDATE ledger SET next_token = ?, rows = ? WHERE id = 0";

type Step<T> = Result<Result<T, LedgerError>, StorageFault>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    Holder,
    Reconciler,
}

fn count(n: usize) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

fn integer(cell: Option<&String>) -> Result<i64, StorageFault> {
    cell.and_then(|text| text.parse().ok())
        .ok_or(StorageFault::Malformed)
}

fn cells<const N: usize>(row: Vec<Option<String>>) -> Result<[Option<String>; N], StorageFault> {
    row.try_into().map_err(|_| StorageFault::Malformed)
}

fn owned_object(row: &[Option<String>]) -> bool {
    let name = row.get(1).and_then(Option::as_deref);
    let table = row.get(2).and_then(Option::as_deref);
    matches!(
        name,
        Some("ledger" | "settlements" | "settlements_by_expiry")
    ) || matches!(table, Some("ledger" | "settlements"))
}

fn expected_objects() -> Vec<Vec<Option<String>>> {
    [
        ("table", "ledger", "ledger", CREATE_LEDGER),
        ("table", "settlements", "settlements", CREATE_SETTLEMENTS),
        (
            "index",
            "settlements_by_expiry",
            "settlements",
            CREATE_EXPIRY_INDEX,
        ),
    ]
    .into_iter()
    .map(|(kind, name, table, sql)| {
        vec![
            Some(kind.to_owned()),
            Some(name.to_owned()),
            Some(table.to_owned()),
            Some(sql.to_owned()),
        ]
    })
    .collect()
}

fn create_schema(conn: &mut impl Connection) -> Result<(), StorageFault> {
    for statement in SCHEMA_STATEMENTS {
        conn.execute(statement, &[])?;
    }
    conn.set_schema_version(SCHEMA_VERSION)
}

fn tally(rows: Vec<Vec<Option<String>>>, now: UnixTime) -> Result<LedgerStats, StorageFault> {
    let mut stats = LedgerStats::default();
    let mut oldest: Option<UnixTime> = None;
    for row in rows {
        let [state, count, min_since] = cells(row)?;
        let state = integer(state.as_ref())?;
        let count =
            usize::try_from(integer(count.as_ref())?).map_err(|_| StorageFault::Malformed)?;
        let since = integer(min_since.as_ref())?;
        let since = u64::try_from(since).map_err(|_| StorageFault::Malformed)?;
        match state {
            RESERVED => stats.reserved = count,
            PENDING => {
                stats.pending = count;
                oldest = Some(UnixTime::from_duration(Duration::from_nanos(since)));
            }
            SETTLED | FINALIZED_FAILURE => stats.settled += count,
            _ => return Err(StorageFault::Malformed),
        }
    }
    stats.oldest_pending = oldest.map(|since| now.saturating_since(since));
    Ok(stats)
}

/// The ledger state machine over one connection.
pub struct Ledger<C> {
    conn: C,
    clock: Arc<dyn Clock>,
    capacity: i64,
}

impl<C> std::fmt::Debug for Ledger<C> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ledger")
            .field("capacity", &self.capacity)
            .finish_non_exhaustive()
    }
}

impl<C: Connection> Ledger<C> {
    /// Creates the schema beside unrelated tables or checks the ledger-owned
    /// objects of an existing one, in one write transaction.
    ///
    /// # Errors
    ///
    /// An [`OpenError`] when storage fails, the version is unsupported, or
    /// the objects are not this schema.
    pub fn open(mut conn: C, capacity: usize, clock: Arc<dyn Clock>) -> Result<Self, OpenError> {
        let initialised = conn.transaction(Access::Write, |conn| {
            let version = conn.schema_version()?;
            let found = conn
                .query(OBJECTS, &[])?
                .into_iter()
                .filter(|row| owned_object(row))
                .collect::<Vec<_>>();
            let outcome = match version {
                0 if found.is_empty() => create_schema(conn).map_err(Into::into),
                0 => Err(OpenError::NotALedger),
                SCHEMA_VERSION if found == expected_objects() => Ok(()),
                SCHEMA_VERSION => Err(OpenError::NotALedger),
                other => Err(OpenError::UnsupportedVersion(other)),
            };
            Ok(outcome)
        })?;
        initialised?;
        Ok(Self {
            conn,
            clock,
            capacity: count(capacity),
        })
    }

    /// The driver's connection, for driver-level configuration and tests.
    pub const fn connection_mut(&mut self) -> &mut C {
        &mut self.conn
    }

    fn run<T>(&mut self, body: impl FnOnce(&mut C, UnixTime) -> Step<T>) -> Result<T, LedgerError> {
        let clock = &self.clock;
        self.conn.transaction(Access::Write, |conn| {
            let now = clock.now();
            body(conn, now)
        })?
    }

    fn read<T>(
        &mut self,
        body: impl FnOnce(&mut C, UnixTime) -> Step<T>,
    ) -> Result<T, LedgerError> {
        let clock = &self.clock;
        self.conn.transaction(Access::Read, |conn| {
            let now = clock.now();
            body(conn, now)
        })?
    }

    fn with_lease<T>(
        &mut self,
        lease: &Lease,
        body: impl FnOnce(&mut C, Row, Role, UnixTime) -> Step<T>,
    ) -> Result<T, LedgerError> {
        self.run(|conn, now| {
            let found = load(conn, lease.key())?.filter(|row| live(row, now));
            let Some((row, role)) =
                found.and_then(|row| role_of(&row, lease.token()).map(|role| (row, role)))
            else {
                return Ok(Err(LedgerError::LeaseLost));
            };
            body(conn, row, role, now)
        })
    }

    /// Reserves `key` or answers the stored state of its in-flight or
    /// settled payment.
    ///
    /// # Errors
    ///
    /// [`LedgerError::Full`] at capacity or [`LedgerError::Unavailable`]
    /// when storage fails.
    pub fn reserve(
        &mut self,
        key: &SettlementKey,
        claimant: Option<&ClaimantKey>,
        ttl: Duration,
    ) -> Result<Reservation, LedgerError> {
        let capacity = self.capacity;
        self.run(|conn, now| {
            let existing = load(conn, key)?;
            if let Some(row) = existing.as_ref().filter(|row| live(row, now)) {
                return Ok(Ok(reservation(row)));
            }
            let (next, mut rows) = counters(conn)?;
            if existing.is_some() {
                rows -= count(conn.execute(
                    "DELETE FROM settlements WHERE key = ?",
                    &[Value::Text(key.as_str())],
                )?);
            }
            if rows >= capacity {
                rows -= count(conn.execute(
                    "DELETE FROM settlements WHERE (context IS NULL OR state = 3) AND expires <= ?",
                    &[Value::Integer(nanos(now))],
                )?);
            }
            if rows >= capacity {
                set_counters(conn, next, rows)?;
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
            write(conn, Insert, &row)?;
            set_counters(conn, after, rows.saturating_add(1))?;
            Ok(Ok(Reservation::Acquired(Lease::new(key.clone(), holder))))
        })
    }

    /// Records a broadcast for a live reservation held by `lease`.
    ///
    /// # Errors
    ///
    /// [`LedgerError::LeaseLost`], [`LedgerError::Conflict`] or
    /// [`LedgerError::Unavailable`].
    pub fn record_broadcast(
        &mut self,
        lease: &Lease,
        broadcast: &Broadcast,
    ) -> Result<(), LedgerError> {
        self.with_lease(lease, |conn, mut row, role, now| match (&row.state, role) {
            (RowState::Reserved, Role::Holder) => {
                row.state = RowState::Pending(broadcast.clone());
                row.since = now;
                write(conn, Update, &row)?;
                Ok(Ok(()))
            }
            (RowState::Pending(recorded), Role::Holder) if recorded == broadcast => Ok(Ok(())),
            _ => Ok(Err(LedgerError::Conflict)),
        })
    }

    /// Stores the settled outcome of a live reservation.
    ///
    /// # Errors
    ///
    /// [`LedgerError::LeaseLost`], [`LedgerError::Conflict`] or
    /// [`LedgerError::Unavailable`].
    pub fn complete(
        &mut self,
        lease: &Lease,
        outcome: &SettledOutcome,
    ) -> Result<Completion, LedgerError> {
        self.with_lease(lease, |conn, mut row, _, now| match &row.state {
            RowState::Pending(broadcast)
                if broadcast.context.is_some() && broadcast != outcome.broadcast() =>
            {
                Ok(Err(LedgerError::Conflict))
            }
            RowState::Reserved | RowState::Pending(_) => {
                row.state = RowState::Settled(outcome.clone());
                row.since = now;
                write(conn, Update, &row)?;
                Ok(Ok(Completion::Stored))
            }
            RowState::Settled(recorded) if recorded == outcome => Ok(Ok(Completion::AlreadyStored)),
            RowState::Settled(_) => Ok(Err(LedgerError::Conflict)),
        })
    }

    /// Releases a live unsettled reservation held by `lease`.
    ///
    /// # Errors
    ///
    /// [`LedgerError::LeaseLost`], [`LedgerError::Conflict`] or
    /// [`LedgerError::Unavailable`].
    pub fn release(&mut self, lease: &Lease) -> Result<(), LedgerError> {
        self.with_lease(lease, |conn, row, role, _| match (&row.state, role) {
            (RowState::Reserved | RowState::Pending(_), Role::Holder) => {
                let (next, rows) = counters(conn)?;
                let deleted = conn.execute(
                    "DELETE FROM settlements WHERE key = ?",
                    &[Value::Text(row.key.as_str())],
                )?;
                set_counters(conn, next, rows - count(deleted))?;
                Ok(Ok(()))
            }
            _ => Ok(Err(LedgerError::Conflict)),
        })
    }

    /// Counts live rows by state.
    ///
    /// # Errors
    ///
    /// [`LedgerError::Unavailable`] when storage fails or a row is malformed.
    pub fn stats(&mut self) -> Result<LedgerStats, LedgerError> {
        self.read(|conn, now| {
            let rows = conn.query(STATS, &[Value::Integer(nanos(now))])?;
            tally(rows, now).map(Ok)
        })
    }

    /// Deletes at most `max_rows` expired rows and returns how many it
    /// deleted.
    ///
    /// # Errors
    ///
    /// [`LedgerError::Unavailable`] when storage fails.
    pub fn sweep(&mut self, max_rows: usize) -> Result<usize, LedgerError> {
        self.run(|conn, now| {
            let (next, rows) = counters(conn)?;
            let deleted = conn.execute(
                "DELETE FROM settlements WHERE key IN \
                 (SELECT key FROM settlements WHERE (context IS NULL OR state = 3) AND expires <= ? ORDER BY expires LIMIT ?)",
                &[Value::Integer(nanos(now)), Value::Integer(count(max_rows))],
            )?;
            set_counters(conn, next, rows - count(deleted))?;
            Ok(Ok(deleted))
        })
    }
}

fn live(row: &Row, now: UnixTime) -> bool {
    nanos(row.expires) > nanos(now)
        || match &row.state {
            RowState::Reserved => false,
            RowState::Pending(broadcast) => broadcast.context.is_some(),
            RowState::Settled(outcome) => outcome.pinned(),
        }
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

fn load(conn: &mut impl Connection, key: &SettlementKey) -> Result<Option<Row>, StorageFault> {
    let mut rows = conn.query(SELECT_ROW, &[Value::Text(key.as_str())])?;
    if rows.len() > 1 {
        return Err(StorageFault::Malformed);
    }
    let Some(row) = rows.pop() else {
        return Ok(None);
    };
    let [
        holder,
        reconcile,
        claimant,
        state,
        tx,
        payer,
        context,
        outcome,
        expires,
        since,
    ] = cells(row)?;
    let state = integer(state.as_ref())?;
    let columns = Columns {
        key: key.as_str().to_owned(),
        holder: integer(holder.as_ref())?,
        reconcile: integer(reconcile.as_ref())?,
        claimant,
        state,
        tx,
        payer,
        context,
        outcome,
        expires: integer(expires.as_ref())?,
        since: integer(since.as_ref())?,
    };
    Row::decode(&columns)
        .map(Some)
        .map_err(|_| StorageFault::Malformed)
}

#[derive(Clone, Copy)]
enum InsertOrUpdate {
    Insert,
    Update,
}
use InsertOrUpdate::{Insert, Update};

fn write(
    conn: &mut impl Connection,
    operation: InsertOrUpdate,
    row: &Row,
) -> Result<(), StorageFault> {
    let c = row.encode().map_err(|_| StorageFault::Unstorable)?;
    let claimant = c.claimant.as_deref().map_or(Value::Null, Value::Text);
    let tx = c.tx.as_deref().map_or(Value::Null, Value::Text);
    let payer = c.payer.as_deref().map_or(Value::Null, Value::Text);
    let context = c.context.as_deref().map_or(Value::Null, Value::Text);
    let outcome = c.outcome.as_deref().map_or(Value::Null, Value::Text);
    let params = [
        Value::Integer(c.holder),
        Value::Integer(c.reconcile),
        claimant,
        Value::Integer(c.state),
        tx,
        payer,
        context,
        outcome,
        Value::Integer(c.expires),
        Value::Integer(c.since),
    ];
    match operation {
        Insert => {
            let mut all = Vec::with_capacity(11);
            all.push(Value::Text(c.key.as_str()));
            all.extend_from_slice(&params);
            conn.execute(INSERT_ROW, &all)?;
        }
        Update => {
            let mut all = Vec::with_capacity(11);
            all.extend_from_slice(&params);
            all.push(Value::Text(c.key.as_str()));
            conn.execute(UPDATE_ROW, &all)?;
        }
    }
    Ok(())
}

fn counters(conn: &mut impl Connection) -> Result<(i64, i64), StorageFault> {
    let mut found = conn.query(COUNTERS, &[])?;
    if found.len() != 1 {
        return Err(StorageFault::Malformed);
    }
    let Some(row) = found.pop() else {
        return Err(StorageFault::Malformed);
    };
    let [next_cell, rows_cell] = cells(row)?;
    let next = integer(next_cell.as_ref())?;
    let rows = integer(rows_cell.as_ref())?;
    if next < 0 || rows < 0 {
        return Err(StorageFault::Malformed);
    }
    Ok((next, rows))
}

fn set_counters(conn: &mut impl Connection, next: i64, rows: i64) -> Result<(), StorageFault> {
    if rows < 0 {
        return Err(StorageFault::Malformed);
    }
    conn.execute(SET_COUNTERS, &[Value::Integer(next), Value::Integer(rows)])?;
    Ok(())
}

/// A `SettlementLedger` that answers every call synchronously inside the
/// returned future. This is the shape a single-threaded host such as a
/// Durable Object needs; it is also useful in tests.
pub struct InlineLedger<C> {
    ledger: std::sync::Mutex<Ledger<C>>,
}

impl<C> std::fmt::Debug for InlineLedger<C> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InlineLedger").finish_non_exhaustive()
    }
}

impl<C: Connection + Send> InlineLedger<C> {
    /// Wraps `ledger`.
    #[must_use]
    pub const fn new(ledger: Ledger<C>) -> Self {
        Self {
            ledger: std::sync::Mutex::new(ledger),
        }
    }

    fn with<T>(
        &self,
        call: impl FnOnce(&mut Ledger<C>) -> Result<T, LedgerError>,
    ) -> Result<T, LedgerError> {
        let mut ledger = self
            .ledger
            .lock()
            .map_err(|_| LedgerError::from(StorageFault::WriterStopped))?;
        call(&mut ledger)
    }

    /// Deletes at most `max_rows` expired rows and returns how many it
    /// deleted.
    ///
    /// # Errors
    ///
    /// [`LedgerError::Unavailable`] when storage fails or the lock is poisoned.
    pub fn sweep(&self, max_rows: usize) -> BoxFuture<'_, Result<usize, LedgerError>> {
        Box::pin(std::future::ready(
            self.with(|ledger| ledger.sweep(max_rows)),
        ))
    }
}

impl<C: Connection + Send> SettlementLedger for InlineLedger<C> {
    fn reserve<'a>(
        &'a self,
        key: &'a SettlementKey,
        claimant: Option<&'a ClaimantKey>,
        ttl: Duration,
    ) -> BoxFuture<'a, Result<Reservation, LedgerError>> {
        Box::pin(std::future::ready(
            self.with(|ledger| ledger.reserve(key, claimant, ttl)),
        ))
    }

    fn record_broadcast<'a>(
        &'a self,
        lease: &'a Lease,
        broadcast: &'a Broadcast,
    ) -> BoxFuture<'a, Result<(), LedgerError>> {
        Box::pin(std::future::ready(
            self.with(|ledger| ledger.record_broadcast(lease, broadcast)),
        ))
    }

    fn complete<'a>(
        &'a self,
        lease: &'a Lease,
        outcome: &'a SettledOutcome,
    ) -> BoxFuture<'a, Result<Completion, LedgerError>> {
        Box::pin(std::future::ready(
            self.with(|ledger| ledger.complete(lease, outcome)),
        ))
    }

    fn release<'a>(&'a self, lease: &'a Lease) -> BoxFuture<'a, Result<(), LedgerError>> {
        Box::pin(std::future::ready(
            self.with(|ledger| ledger.release(lease)),
        ))
    }

    fn stats(&self) -> BoxFuture<'_, Result<LedgerStats, LedgerError>> {
        Box::pin(std::future::ready(self.with(Ledger::stats)))
    }
}

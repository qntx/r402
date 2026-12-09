//! The native rusqlite connection and its configuration. The ledger
//! transitions live in `r402-ledger-sql`; this file only adapts SQLite.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use r402_core::settlement::{
    Broadcast, ClaimantKey, Completion, Lease, LedgerError, LedgerStats, Reservation,
    SettledOutcome, SettlementKey,
};
use r402_core::time::Clock;
use r402_ledger_sql::{Access, Connection as SqlConnection, Ledger, StorageFault, Value};
use rusqlite::{ErrorCode, MAIN_DB, OpenFlags, params_from_iter};

use crate::error::OpenError;

const fn fault(error: &rusqlite::Error) -> StorageFault {
    match error {
        rusqlite::Error::SqliteFailure(error, _) | rusqlite::Error::SqlInputError { error, .. } => {
            match error.code {
                ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked => StorageFault::Busy,
                ErrorCode::ReadOnly => StorageFault::ReadOnly,
                ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase => StorageFault::Corrupt,
                ErrorCode::DiskFull => StorageFault::DiskFull,
                ErrorCode::CannotOpen | ErrorCode::PermissionDenied => StorageFault::CannotOpen,
                ErrorCode::SystemIoFailure => StorageFault::Io,
                _ => StorageFault::Other,
            }
        }
        rusqlite::Error::FromSqlConversionFailure(..)
        | rusqlite::Error::IntegralValueOutOfRange(..)
        | rusqlite::Error::Utf8Error(..)
        | rusqlite::Error::InvalidColumnType(..)
        | rusqlite::Error::QueryReturnedNoRows => StorageFault::Malformed,
        _ => StorageFault::Other,
    }
}

fn parameters(params: &[Value<'_>]) -> Vec<rusqlite::types::Value> {
    params
        .iter()
        .map(|value| match value {
            Value::Null => rusqlite::types::Value::Null,
            Value::Integer(value) => rusqlite::types::Value::Integer(*value),
            Value::Text(value) => rusqlite::types::Value::Text((*value).to_owned()),
        })
        .collect()
}

/// A synchronous rusqlite connection behind the shared seam.
pub(crate) struct NativeConnection {
    conn: rusqlite::Connection,
}

impl SqlConnection for NativeConnection {
    fn execute(&mut self, sql: &str, params: &[Value<'_>]) -> Result<usize, StorageFault> {
        let params = parameters(params);
        self.conn
            .execute(sql, params_from_iter(params.iter()))
            .map_err(|error| fault(&error))
    }

    fn query(
        &mut self,
        sql: &str,
        params: &[Value<'_>],
    ) -> Result<Vec<Vec<Option<String>>>, StorageFault> {
        let params = parameters(params);
        let mut statement = self.conn.prepare(sql).map_err(|error| fault(&error))?;
        let columns = statement.column_count();
        let rows = statement
            .query_map(params_from_iter(params.iter()), |row| {
                let mut values = Vec::with_capacity(columns);
                for index in 0..columns {
                    values.push(row.get(index)?);
                }
                Ok(values)
            })
            .map_err(|error| fault(&error))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| fault(&error))?;
        Ok(rows)
    }

    fn transaction<T>(
        &mut self,
        access: Access,
        body: impl FnOnce(&mut Self) -> Result<T, StorageFault>,
    ) -> Result<T, StorageFault> {
        self.conn
            .execute_batch(match access {
                Access::Write => "BEGIN IMMEDIATE",
                Access::Read => "BEGIN DEFERRED",
            })
            .map_err(|error| fault(&error))?;
        match body(self) {
            Ok(answer) => {
                if let Err(error) = self.conn.execute_batch("COMMIT") {
                    drop(self.conn.execute_batch("ROLLBACK"));
                    return Err(fault(&error));
                }
                Ok(answer)
            }
            Err(error) => {
                drop(self.conn.execute_batch("ROLLBACK"));
                Err(error)
            }
        }
    }

    fn schema_version(&mut self) -> Result<i32, StorageFault> {
        self.conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .map_err(|error| fault(&error))
    }

    fn set_schema_version(&mut self, version: i32) -> Result<(), StorageFault> {
        self.conn
            .pragma_update(None, "user_version", version)
            .map_err(|error| fault(&error))
    }
}

const fn open_error(error: r402_ledger_sql::OpenError) -> OpenError {
    match error {
        r402_ledger_sql::OpenError::Storage(fault) => OpenError::Storage(fault),
        r402_ledger_sql::OpenError::UnsupportedVersion(version) => {
            OpenError::UnsupportedVersion(version)
        }
        r402_ledger_sql::OpenError::NotALedger => OpenError::NotALedger,
    }
}

/// The ledger behind the writer thread.
pub(crate) struct Store {
    ledger: Ledger<NativeConnection>,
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
        let conn =
            rusqlite::Connection::open_with_flags(path, flags).map_err(|error| fault(&error))?;
        conn.busy_timeout(busy_timeout)
            .map_err(|error| fault(&error))?;
        if conn.is_readonly(MAIN_DB).map_err(|error| fault(&error))? {
            return Err(StorageFault::ReadOnly.into());
        }
        let mode: String = conn
            .pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))
            .map_err(|error| fault(&error))?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(OpenError::JournalMode);
        }
        for (pragma, value) in [
            ("synchronous", "FULL"),
            ("trusted_schema", "OFF"),
            ("cell_size_check", "ON"),
        ] {
            conn.pragma_update(None, pragma, value)
                .map_err(|error| fault(&error))?;
        }
        let ledger =
            Ledger::open(NativeConnection { conn }, capacity, clock).map_err(open_error)?;
        Ok(Self { ledger })
    }

    pub(crate) fn reserve(
        &mut self,
        key: &SettlementKey,
        claimant: Option<&ClaimantKey>,
        ttl: Duration,
    ) -> Result<Reservation, LedgerError> {
        self.ledger.reserve(key, claimant, ttl)
    }

    pub(crate) fn record_broadcast(
        &mut self,
        lease: &Lease,
        broadcast: &Broadcast,
    ) -> Result<(), LedgerError> {
        self.ledger.record_broadcast(lease, broadcast)
    }

    pub(crate) fn complete(
        &mut self,
        lease: &Lease,
        outcome: &SettledOutcome,
    ) -> Result<Completion, LedgerError> {
        self.ledger.complete(lease, outcome)
    }

    pub(crate) fn release(&mut self, lease: &Lease) -> Result<(), LedgerError> {
        self.ledger.release(lease)
    }

    pub(crate) fn stats(&mut self) -> Result<LedgerStats, LedgerError> {
        self.ledger.stats()
    }

    pub(crate) fn sweep(&mut self, max_rows: usize) -> Result<usize, LedgerError> {
        self.ledger.sweep(max_rows)
    }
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
        let conn = &mut store.ledger.connection_mut().conn;
        let page_count: i64 = conn
            .pragma_query_value(None, "page_count", |row| row.get(0))
            .unwrap();
        conn.pragma_update(None, "max_page_count", page_count)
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
        let conn_read = &store.ledger.connection_mut().conn;
        let recorded: i64 = conn_read
            .query_row("SELECT rows FROM ledger", [], |row| row.get(0))
            .unwrap();
        let actual: i64 = conn_read
            .query_row("SELECT count(*) FROM settlements", [], |row| row.get(0))
            .unwrap();
        assert_eq!(
            recorded, actual,
            "the row counter matches the committed rows after the failed reservation"
        );
    }
}

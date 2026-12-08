//! The synchronous connection seam every ledger driver provides.

use crate::error::StorageFault;

/// A statement parameter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Value<'a> {
    /// SQL NULL.
    Null,
    /// A signed integer. Drivers whose numeric boundary is lossy bind it as
    /// decimal text; SQLite's INTEGER affinity stores it losslessly.
    Integer(i64),
    /// Text.
    Text(&'a str),
}

/// Whether a transaction writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    /// The transaction writes and holds the storage write lock before its
    /// body runs.
    Write,
    /// The transaction only reads and may share the storage with a writer.
    Read,
}

/// A synchronous SQLite connection: the only thing a ledger driver provides.
///
/// User statements never control transactions, use anonymous `?`
/// placeholders only, and execute one statement per call.
pub trait Connection {
    /// Runs one statement that is not transaction control, binding `params`
    /// to its anonymous `?` placeholders in order; returns the number of
    /// rows it inserted, updated or deleted.
    ///
    /// # Errors
    ///
    /// A [`StorageFault`] when the statement or storage fails.
    fn execute(&mut self, sql: &str, params: &[Value<'_>]) -> Result<usize, StorageFault>;

    /// Runs one query. Every result column is TEXT or NULL: the ledger's
    /// SQL casts every integer it returns to TEXT.
    ///
    /// # Errors
    ///
    /// A [`StorageFault`] when the query or storage fails.
    fn query(
        &mut self,
        sql: &str,
        params: &[Value<'_>],
    ) -> Result<Vec<Vec<Option<String>>>, StorageFault>;

    /// Runs `body` as one transaction: committed when it returns `Ok`,
    /// rolled back when it returns `Err`. [`Access::Write`] holds the
    /// database's write lock before `body` runs; [`Access::Read`] may share
    /// it. A single-threaded host may treat both alike.
    ///
    /// # Errors
    ///
    /// A [`StorageFault`] when the transaction or storage fails.
    fn transaction<T>(
        &mut self,
        access: Access,
        body: impl FnOnce(&mut Self) -> Result<T, StorageFault>,
    ) -> Result<T, StorageFault>;

    /// The stored schema version, 0 when none was stored.
    ///
    /// # Errors
    ///
    /// A [`StorageFault`] when reading the version fails.
    fn schema_version(&mut self) -> Result<i32, StorageFault>;

    /// Stores the schema version inside the initialising transaction.
    ///
    /// # Errors
    ///
    /// A [`StorageFault`] when storing the version fails.
    fn set_schema_version(&mut self, version: i32) -> Result<(), StorageFault>;
}

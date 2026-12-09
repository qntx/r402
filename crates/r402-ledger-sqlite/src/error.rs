//! Why the native ledger could not be opened.

use r402_ledger_sql::StorageFault;
use r402_ledger_sql::format::SCHEMA_VERSION;

/// Why [`SqliteLedger::open`](crate::SqliteLedger::open) failed. Every
/// variant leaves the file as it was.
#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    /// SQLite could not open, configure or initialise the file.
    #[error("cannot open the settlement ledger: {0}")]
    Storage(#[from] StorageFault),
    /// The file carries a schema version this build does not read (a
    /// newer build wrote it). There are no migrations.
    #[error(
        "settlement ledger schema version {0} is not supported (this build reads {SCHEMA_VERSION})"
    )]
    UnsupportedVersion(i32),
    /// The file is a database, but not a settlement ledger of this schema.
    #[error("the file is not a settlement ledger")]
    NotALedger,
    /// Write-ahead logging cannot be enabled on this file (its file system
    /// does not support the shared memory it needs).
    #[error("write-ahead logging cannot be enabled for the settlement ledger")]
    JournalMode,
    /// The writer thread could not be started.
    #[error("cannot start the settlement ledger writer thread")]
    Thread(#[source] std::io::Error),
}

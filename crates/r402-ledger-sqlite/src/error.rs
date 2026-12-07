//! Why the ledger could not be opened or a call could not be served.

use r402_core::settlement::LedgerError;
use rusqlite::ErrorCode;

use crate::format::SCHEMA_VERSION;

/// A storage failure: why a ledger call answered
/// [`LedgerError::Unavailable`] (whose text is this value's `Display`) or
/// why [`SqliteLedger::open`](crate::SqliteLedger::open) failed.
///
/// The text names the kind of failure only, never a path or SQL, so it is
/// safe in the logs the settlement driver writes. A call that fails this
/// way changed nothing, except that a failed commit may or may not have
/// reached the disk; the settlement driver treats every ledger error as
/// unknown and fails closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum StorageFault {
    /// Another connection held the write lock past the busy timeout.
    #[error("ledger database is locked past the busy timeout")]
    Busy,
    /// The file, its directory or the file system is read-only.
    #[error("ledger database is read-only")]
    ReadOnly,
    /// The file is not a database or its pages are damaged.
    #[error("ledger database is corrupt")]
    Corrupt,
    /// The disk (or the database's size limit) is full.
    #[error("ledger database disk is full")]
    DiskFull,
    /// The file cannot be opened (missing directory, a directory at the
    /// path, permissions).
    #[error("ledger database cannot be opened")]
    CannotOpen,
    /// The operating system reported an I/O error.
    #[error("ledger database I/O error")]
    Io,
    /// A stored row or the counter row does not decode
    /// ([`format`](mod@crate::format)).
    #[error("ledger database holds a malformed row")]
    Malformed,
    /// The outcome cannot be written in the stored format (a failed
    /// outcome whose code is not a well-formed code, or an outcome longer
    /// than [`MAX_OUTCOME_BYTES`](crate::format::MAX_OUTCOME_BYTES)).
    #[error("outcome cannot be stored in the ledger format")]
    Unstorable,
    /// The lease token counter reached its maximum.
    #[error("ledger lease tokens are exhausted")]
    TokensExhausted,
    /// The writer thread's queue is full.
    #[error("ledger queue is full")]
    QueueFull,
    /// The writer thread has stopped.
    #[error("ledger writer has stopped")]
    WriterStopped,
    /// Any other SQLite failure.
    #[error("ledger database error")]
    Other,
}

impl From<rusqlite::Error> for StorageFault {
    fn from(error: rusqlite::Error) -> Self {
        match error {
            rusqlite::Error::SqliteFailure(error, _)
            | rusqlite::Error::SqlInputError { error, .. } => match error.code {
                ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked => Self::Busy,
                ErrorCode::ReadOnly => Self::ReadOnly,
                ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase => Self::Corrupt,
                ErrorCode::DiskFull => Self::DiskFull,
                ErrorCode::CannotOpen | ErrorCode::PermissionDenied => Self::CannotOpen,
                ErrorCode::SystemIoFailure => Self::Io,
                _ => Self::Other,
            },
            rusqlite::Error::FromSqlConversionFailure(..)
            | rusqlite::Error::IntegralValueOutOfRange(..)
            | rusqlite::Error::Utf8Error(..)
            | rusqlite::Error::InvalidColumnType(..)
            | rusqlite::Error::QueryReturnedNoRows => Self::Malformed,
            _ => Self::Other,
        }
    }
}

impl From<StorageFault> for LedgerError {
    fn from(fault: StorageFault) -> Self {
        Self::Unavailable(fault.to_string())
    }
}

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

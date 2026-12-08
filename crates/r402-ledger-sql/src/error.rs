//! Storage and opening failures of the ledger state machine.

use r402_core::settlement::LedgerError;

use crate::format::SCHEMA_VERSION;

/// A storage failure: why a ledger call answered
/// [`LedgerError::Unavailable`] (whose text is this value's `Display`) or
/// why opening a ledger failed.
///
/// The text names the kind of failure only, never a path or SQL, so it is
/// safe in the logs the settlement driver writes. A call that fails this
/// way changed nothing, except that a failed commit may or may not have
/// reached storage; the settlement driver treats every ledger error as
/// unknown and fails closed.
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum StorageFault {
    /// Another connection held the write lock past the driver's wait.
    #[error("ledger database is locked past the busy timeout")]
    Busy,
    /// The file, its directory or the storage is read-only.
    #[error("ledger database is read-only")]
    ReadOnly,
    /// The storage is not a database or its pages are damaged.
    #[error("ledger database is corrupt")]
    Corrupt,
    /// The disk (or the database's size limit) is full.
    #[error("ledger database disk is full")]
    DiskFull,
    /// The storage cannot be opened (missing directory, a directory at the
    /// path, permissions).
    #[error("ledger database cannot be opened")]
    CannotOpen,
    /// The host reported an I/O error.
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
    /// A driver's call queue is full.
    #[error("ledger queue is full")]
    QueueFull,
    /// A driver's writer thread or task has stopped.
    #[error("ledger writer has stopped")]
    WriterStopped,
    /// Any other driver or SQLite failure.
    #[error("ledger database error")]
    Other,
}

impl From<StorageFault> for LedgerError {
    fn from(fault: StorageFault) -> Self {
        Self::Unavailable(fault.to_string())
    }
}

/// Why opening a ledger failed. Every variant leaves the storage as it
/// was.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum OpenError {
    /// The driver could not open, configure or initialise the storage.
    #[error("cannot open the settlement ledger: {0}")]
    Storage(#[from] StorageFault),
    /// The storage carries a schema version this build does not read (a
    /// newer build wrote it). There are no migrations.
    #[error(
        "settlement ledger schema version {0} is not supported (this build reads {SCHEMA_VERSION})"
    )]
    UnsupportedVersion(i32),
    /// The storage is a database, but not a settlement ledger of this schema.
    #[error("the file is not a settlement ledger")]
    NotALedger,
}

//! `r402-ledger-sqlite` — a durable [`SettlementLedger`] on SQLite.
//!
//! A facilitator that keeps its settlement ledger in memory forgets every
//! reservation, pending transaction and stored outcome when it restarts,
//! and two processes serving `/settle` cannot share it. [`SqliteLedger`]
//! keeps the ledger in one SQLite file: it is correct across restarts and
//! across several processes on one host sharing the file, with no
//! external service.
//!
//! - **Atomic across processes.** Every writing ledger call is exactly one
//!   `BEGIN IMMEDIATE` transaction, so calls on the same file are
//!   serialised by SQLite's write lock whichever process makes them; the
//!   pure stats read uses a deferred transaction. The clock is read once
//!   per call, after the transaction begins.
//! - **Durable.** Write-ahead logging with `synchronous = FULL`: a call
//!   that returned has reached the disk (on macOS, `fsync` does not flush
//!   the drive's cache; deploy on Linux for power-loss durability). A
//!   process killed in the middle of a call leaves either the whole call
//!   or none of it.
//! - **Fail closed.** A locked file (past the busy timeout), a read-only,
//!   full, corrupt or malformed file, a full call queue and a stopped
//!   writer thread all answer [`LedgerError::Unavailable`] with a
//!   [`StorageFault`] text, and the settlement driver of `r402-core`
//!   refuses to proceed; no call ever answers a state that was not
//!   committed. At [`Options::capacity`] rows the ledger first deletes
//!   expired rows and then refuses new keys with [`LedgerError::Full`],
//!   exactly as `MemoryLedger` does.
//! - **Leases.** Each reservation takes a holder token and a reconcile
//!   token from a counter row updated in the reserving transaction, so
//!   tokens are unique per reservation across every process and restart.
//! - **Time from the caller.** The injected [`Clock`] decides expiry, never
//!   SQLite. Expired rows count as absent; the reserving transaction
//!   deletes the expired row of its key, and [`SqliteLedger::sweep`]
//!   deletes a bounded number of other expired rows when the caller
//!   drives it (there is no hidden timer).
//! - **Small stored surface.** Keys, lease tokens, claimant keys,
//!   transaction references, payers and outcomes; never payloads or
//!   signatures. The file carries a schema version and a version is
//!   refused unless it is this build's (the shared `r402-ledger-sql`
//!   format module documents it).
//!
//! SQLite is synchronous: each ledger owns one writer thread that takes
//! calls from a bounded queue and answers them through one-shot channels,
//! so the ledger works under any async runtime (or none). Opening blocks
//! the calling thread; dropping the ledger finishes the queued calls and
//! joins the thread.
//!
//! The stored format, statements and settlement transitions are shared
//! with constrained SQL hosts by `r402-ledger-sql`; this crate is the
//! native rusqlite driver around that state machine.
//!
//! Non-goals: several hosts (the write-ahead log needs memory shared on
//! one host; a networked ledger is a separate backend behind the same
//! trait), schema migrations, batching several calls into one commit.
//!
//! ```
//! use std::sync::Arc;
//! use std::time::{Duration, SystemTime};
//!
//! use r402_core::settlement::{Reservation, SettlementKey, SettlementLedger};
//! use r402_core::time::{Clock, UnixTime};
//! use r402_ledger_sqlite::{Options, SqliteLedger};
//!
//! struct SystemClock;
//!
//! impl Clock for SystemClock {
//!     fn now(&self) -> UnixTime {
//!         let since = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
//!         UnixTime::from_duration(since.unwrap_or_default())
//!     }
//! }
//!
//! let dir = tempfile::tempdir()?;
//! let ledger = SqliteLedger::open(dir.path().join("ledger.db"), Options::new(100_000), Arc::new(SystemClock))?;
//! let key = SettlementKey::new("eip155:8453/usdc/0xpayer/0x01");
//! let first = futures_executor::block_on(ledger.reserve(&key, None, Duration::from_secs(300)))?;
//! assert!(matches!(first, Reservation::Acquired(_)));
//! let second = futures_executor::block_on(ledger.reserve(&key, None, Duration::from_secs(300)))?;
//! assert_eq!(second, Reservation::InFlight);
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
#![forbid(unsafe_code)]
#![cfg_attr(
    test,
    allow(
        unused_crate_dependencies,
        reason = "dev-dependencies are exercised by the integration tests"
    )
)]

mod error;
mod store;
mod writer;

use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

pub use error::OpenError;
use r402_core::BoxFuture;
use r402_core::settlement::{
    Broadcast, ClaimantKey, Completion, Lease, LedgerError, LedgerStats, Reservation,
    SettledOutcome, SettlementKey, SettlementLedger,
};
use r402_core::time::Clock;
/// A storage failure: why a ledger call answered [`LedgerError::Unavailable`]
/// (whose text is this value's `Display`) or why opening failed.
pub use r402_ledger_sql::StorageFault;

use crate::store::Store;
use crate::writer::Writer;

/// How a [`SqliteLedger`] is sized and how long it waits for the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Options {
    /// The most rows the file holds, settled ones included. Size it as
    /// `MemoryLedger`'s capacity: the most payments accepted within the
    /// longest validity window verification lets through.
    pub capacity: usize,
    /// The most calls waiting for the writer thread; one more is refused
    /// with [`StorageFault::QueueFull`]. The settlement driver has at most
    /// one call outstanding per settlement, so the engine's settlement
    /// concurrency bound is a natural value.
    pub queue: NonZeroUsize,
    /// How long a call waits for another process's write lock before it
    /// fails with [`StorageFault::Busy`]. Keep it well below the settle
    /// timeout: a ledger call is never cancelled by the settle deadline.
    pub busy_timeout: Duration,
}

impl Options {
    /// The default queue length.
    pub const DEFAULT_QUEUE: NonZeroUsize = match NonZeroUsize::new(1024) {
        Some(queue) => queue,
        None => NonZeroUsize::MIN,
    };

    /// The default busy timeout.
    pub const DEFAULT_BUSY_TIMEOUT: Duration = Duration::from_secs(5);

    /// Options for at most `capacity` rows, with the default queue length
    /// and busy timeout.
    #[must_use]
    pub const fn new(capacity: usize) -> Self {
        Self {
            capacity,
            queue: Self::DEFAULT_QUEUE,
            busy_timeout: Self::DEFAULT_BUSY_TIMEOUT,
        }
    }
}

/// A settlement ledger in one SQLite file, shared by every process that
/// opens the same file on one host.
pub struct SqliteLedger {
    options: Options,
    writer: Writer,
}

impl std::fmt::Debug for SqliteLedger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteLedger")
            .field("options", &self.options)
            .finish_non_exhaustive()
    }
}

impl SqliteLedger {
    /// Opens the ledger at `path`, creating the file and its schema when
    /// it does not exist, and starts the writer thread. Blocks the calling
    /// thread (for at most the busy timeout when another process holds the
    /// file's write lock).
    ///
    /// # Errors
    ///
    /// An [`OpenError`] when the file cannot be opened or written, is not a
    /// ledger, carries another schema version, or cannot use write-ahead
    /// logging, or when the thread cannot start.
    pub fn open(
        path: impl AsRef<Path>,
        options: Options,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, OpenError> {
        let store = Store::open(path.as_ref(), options.capacity, options.busy_timeout, clock)?;
        let writer = Writer::spawn(store, options.queue).map_err(OpenError::Thread)?;
        Ok(Self { options, writer })
    }

    /// Deletes at most `max_rows` expired rows and returns how many it
    /// deleted. Expired rows already count as absent; sweeping only frees
    /// their space and keeps the at-capacity purge short. Call it
    /// periodically from the embedding service, e.g. every minute.
    pub fn sweep(&self, max_rows: usize) -> BoxFuture<'static, Result<usize, LedgerError>> {
        self.writer.call(move |store| store.sweep(max_rows))
    }
}

impl SettlementLedger for SqliteLedger {
    fn reserve<'a>(
        &'a self,
        key: &'a SettlementKey,
        claimant: Option<&'a ClaimantKey>,
        ttl: Duration,
    ) -> BoxFuture<'a, Result<Reservation, LedgerError>> {
        let (key, claimant) = (key.clone(), claimant.cloned());
        self.writer
            .call(move |store| store.reserve(&key, claimant.as_ref(), ttl))
    }

    fn record_broadcast<'a>(
        &'a self,
        lease: &'a Lease,
        broadcast: &'a Broadcast,
    ) -> BoxFuture<'a, Result<(), LedgerError>> {
        let (lease, broadcast) = (lease.clone(), broadcast.clone());
        self.writer
            .call(move |store| store.record_broadcast(&lease, &broadcast))
    }

    fn complete<'a>(
        &'a self,
        lease: &'a Lease,
        outcome: &'a SettledOutcome,
    ) -> BoxFuture<'a, Result<Completion, LedgerError>> {
        let (lease, outcome) = (lease.clone(), outcome.clone());
        self.writer
            .call(move |store| store.complete(&lease, &outcome))
    }

    fn release<'a>(&'a self, lease: &'a Lease) -> BoxFuture<'a, Result<(), LedgerError>> {
        let lease = lease.clone();
        self.writer.call(move |store| store.release(&lease))
    }

    fn stats(&self) -> BoxFuture<'_, Result<LedgerStats, LedgerError>> {
        self.writer.call(Store::stats)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "test assertions")]

    use std::path::PathBuf;
    use std::sync::Arc;
    use std::task::{Context, Waker};
    use std::time::Duration;

    use futures_executor::block_on;
    use r402_core::settlement::{LedgerError, Reservation, SettlementKey, SettlementLedger};
    use r402_core::time::{Clock, UnixTime};
    use r402_testkit::time::ManualClock;

    use super::{Options, SqliteLedger, StorageFault};

    fn clock() -> Arc<dyn Clock> {
        Arc::new(ManualClock::new(UnixTime::from_secs(1_700_000_000)))
    }

    fn writer_stopped() -> LedgerError {
        LedgerError::Unavailable(StorageFault::WriterStopped.to_string())
    }

    #[allow(
        clippy::panic,
        reason = "the test deliberately panics on the writer thread"
    )]
    #[test]
    fn a_stopped_writer_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let ledger =
            SqliteLedger::open(dir.path().join("ledger.db"), Options::new(8), clock()).unwrap();
        let stopped = block_on(ledger.writer.call(|_| -> Result<(), LedgerError> {
            panic!("writer dies");
        }));
        assert_eq!(
            stopped,
            Err(writer_stopped()),
            "the panicking call answers WriterStopped"
        );
        let key = SettlementKey::new("eip155:8453/key/after-panic");
        let answer = block_on(ledger.reserve(&key, None, Duration::from_secs(300)));
        assert_eq!(
            answer,
            Err(writer_stopped()),
            "a later reserve answers WriterStopped"
        );
    }

    #[test]
    fn dropping_the_ledger_finishes_queued_calls_and_closes_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger.db");
        let mut wal_name = path.clone().into_os_string();
        wal_name.push("-wal");
        let wal_path = PathBuf::from(wal_name);
        let first = SqliteLedger::open(&path, Options::new(8), clock()).unwrap();
        let key = SettlementKey::new("eip155:8453/key/queued");
        let mut future = first.reserve(&key, None, Duration::from_secs(300));
        let mut context = Context::from_waker(Waker::noop());
        drop(future.as_mut().poll(&mut context));
        drop(future);
        drop(first);
        assert!(
            !wal_path.exists(),
            "closing the writer connection removes the write-ahead log"
        );

        let reopened = SqliteLedger::open(&path, Options::new(8), clock()).unwrap();
        let answer = block_on(reopened.reserve(&key, None, Duration::from_secs(300)));
        assert_eq!(
            answer,
            Ok(Reservation::InFlight),
            "the queued reservation committed before the ledger closed"
        );
    }
}

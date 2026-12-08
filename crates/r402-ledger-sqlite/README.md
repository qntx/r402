# r402-ledger-sqlite

`r402-ledger-sqlite` — a durable `SettlementLedger` on SQLite.

A facilitator that keeps its settlement ledger in memory forgets every
reservation, pending transaction and stored outcome when it restarts,
and two processes serving `/settle` cannot share it. `SqliteLedger`
keeps the ledger in one SQLite file: it is correct across restarts and
across several processes on one host sharing the file, with no
external service.

- **Atomic across processes.** Every writing ledger call is exactly one
  `BEGIN IMMEDIATE` transaction, so calls on the same file are
  serialised by SQLite's write lock whichever process makes them; the
  pure stats read uses a deferred transaction. The clock is read once
  per call, after the transaction begins.
- **Durable.** Write-ahead logging with `synchronous = FULL`: a call
  that returned has reached the disk (on macOS, `fsync` does not flush
  the drive's cache; deploy on Linux for power-loss durability). A
  process killed in the middle of a call leaves either the whole call
  or none of it.
- **Fail closed.** A locked file (past the busy timeout), a read-only,
  full, corrupt or malformed file, a full call queue and a stopped
  writer thread all answer `LedgerError::Unavailable` with a
  `StorageFault` text, and the settlement driver of `r402-core`
  refuses to proceed; no call ever answers a state that was not
  committed. At `Options::capacity` rows the ledger first deletes
  expired rows and then refuses new keys with `LedgerError::Full`,
  exactly as `MemoryLedger` does.
- **Leases.** Each reservation takes a holder token and a reconcile
  token from a counter row updated in the reserving transaction, so
  tokens are unique per reservation across every process and restart.
- **Time from the caller.** The injected `Clock` decides expiry, never
  SQLite. Expired rows count as absent; the reserving transaction
  deletes the expired row of its key, and `SqliteLedger::sweep`
  deletes a bounded number of other expired rows when the caller
  drives it (there is no hidden timer).
- **Small stored surface.** Keys, lease tokens, claimant keys,
  transaction references, payers and outcomes; never payloads or
  signatures. The file carries a schema version and a version is
  refused unless it is this build's (the shared `r402-ledger-sql`
  format module documents it).

SQLite is synchronous: each ledger owns one writer thread that takes
calls from a bounded queue and answers them through one-shot channels,
so the ledger works under any async runtime (or none). Opening blocks
the calling thread; dropping the ledger finishes the queued calls and
joins the thread.

The stored format, statements and settlement transitions are shared
with constrained SQL hosts by `r402-ledger-sql`; this crate is the
native rusqlite driver around that state machine.

Non-goals: several hosts (the write-ahead log needs memory shared on
one host; a networked ledger is a separate backend behind the same
trait), schema migrations, batching several calls into one commit.

```rust
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use r402_core::settlement::{Reservation, SettlementKey, SettlementLedger};
use r402_core::time::{Clock, UnixTime};
use r402_ledger_sqlite::{Options, SqliteLedger};

struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> UnixTime {
        let since = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
        UnixTime::from_duration(since.unwrap_or_default())
    }
}

let dir = tempfile::tempdir()?;
let ledger = SqliteLedger::open(dir.path().join("ledger.db"), Options::new(100_000), Arc::new(SystemClock))?;
let key = SettlementKey::new("eip155:8453/usdc/0xpayer/0x01");
let first = futures_executor::block_on(ledger.reserve(&key, None, Duration::from_secs(300)))?;
assert!(matches!(first, Reservation::Acquired(_)));
let second = futures_executor::block_on(ledger.reserve(&key, None, Duration::from_secs(300)))?;
assert_eq!(second, Reservation::InFlight);
```

## License

Licensed under either of MIT or Apache-2.0 at your option.

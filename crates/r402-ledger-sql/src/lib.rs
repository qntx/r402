//! `r402-ledger-sql` — the settlement ledger state machine of
//! `r402-ledger-sqlite` over a synchronous SQL connection seam.
//!
//! This crate contains the stored row format, the schema, the SQL
//! statements and the ledger transitions. It is not a database driver: an
//! embedding supplies a synchronous [`Connection`]. `r402-ledger-sqlite`
//! supplies the native rusqlite driver; a constrained host such as a
//! Cloudflare Durable Object can supply its own synchronous storage while
//! running the identical transitions.
//!
//! Only the objects owned by the ledger schema are verified or changed:
//! the `ledger` and `settlements` tables and the `settlements_by_expiry`
//! index. Unrelated tables and indexes in the same database belong to the
//! host or embedder and are left alone, so one Durable Object database can
//! hold both the settlement ledger and another product schema.
//!
//! The SQL deliberately fits the Durable Object SQL host: one statement
//! per call, anonymous `?` placeholders only, no transaction statements,
//! and every integer result cast to TEXT so nanosecond timestamps never
//! cross a JavaScript number boundary. Integer parameters can be bound as
//! decimal text by such a host; SQLite's INTEGER affinity stores and
//! compares them losslessly.
//!
//! Facilitator-facing behaviour is the same as the native SQLite ledger:
//! reservations are atomic, write-ahead records precede broadcasts,
//! claimant-only success is preserved, lease tokens are unique, expiry
//! comes only from the injected clock, and every storage failure fails
//! closed as [`r402_core::settlement::LedgerError::Unavailable`].
#![forbid(unsafe_code)]
#![cfg_attr(
    test,
    allow(
        unused_crate_dependencies,
        reason = "dev-dependencies are exercised by the integration tests"
    )
)]

mod connection;
mod error;
pub mod format;
mod ledger;

pub use connection::{Access, Connection, Value};
pub use error::{OpenError, StorageFault};
pub use ledger::{InlineLedger, Ledger};

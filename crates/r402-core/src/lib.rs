//! `r402-core` — sans-IO core of the x402 v2 payment protocol.
//!
//! The closed set of v2 wire types with strict serialisation and bounded
//! decoding, CAIP-2 network identifiers, atomic amounts and seller price
//! parsing, the base64 header codec, the error-code table, payment flows,
//! the extension merge rule, the three mechanism traits and the settlement
//! state machine with its ledger trait and an in-memory ledger. The state
//! machine records the transaction reference in the ledger before anything
//! is sent (write-ahead), so a crash after the send never loses a payment
//! and no payment is ever sent twice. Optional claimant keys make a
//! confirmed outcome available only to the request that owns the settlement,
//! while every other caller receives `duplicate_settlement` with its
//! transaction reference.
//!
//! No async runtime, no HTTP, no system clock and no randomness: time
//! arrives through [`time::Clock`] and [`time::Sleeper`], randomness through
//! [`entropy::Entropy`], tasks are spawned through [`settle::Spawn`], and the
//! crate builds for `wasm32-unknown-unknown`. The optional `getrandom`
//! feature provides `entropy::OsEntropy`; on `wasm32-unknown-unknown` the
//! final binary selects `getrandom`'s backend (for example its `wasm_js`
//! feature), and core never selects one. Protocol version 1 is not
//! implemented.
//!
//! Decoding a `PAYMENT-RESPONSE` header value:
//!
//! ```
//! use r402_core::header;
//! use r402_core::wire::SettleResponse;
//!
//! let value = "eyJzdWNjZXNzIjp0cnVlLCJ0cmFuc2FjdGlvbiI6IjB4YWJjIiwibmV0d29yayI6ImVpcDE1NTo4NDUzMiJ9";
//! let response: SettleResponse = header::decode(value)?;
//! assert!(response.success);
//! assert_eq!(response.network.as_str(), "eip155:84532");
//! # Ok::<(), r402_core::wire::DecodeError>(())
//! ```
#![forbid(unsafe_code)]
#![cfg_attr(
    test,
    allow(
        unused_crate_dependencies,
        reason = "dev-dependencies are exercised by the unit tests of some modules only"
    )
)]

pub mod amount;
pub mod entropy;
pub mod error;
pub mod extension;
pub mod flow;
pub mod header;
pub mod ledger;
pub mod limits;
pub mod mechanism;
pub mod network;
pub mod price;
pub mod scheme;
pub mod settle;
pub mod settlement;
pub mod time;
pub mod version;
pub mod wire;

use std::future::Future;
use std::pin::Pin;

/// A boxed, sendable future: the return type of every async trait method
/// in this crate, which keeps the traits object-safe without
/// `async-trait`.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

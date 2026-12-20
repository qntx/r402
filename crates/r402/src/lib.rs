//! `r402` — facade crate for the x402 protocol SDK.
//!
//! The core protocol is always available as [`core`]. Buyer, server,
//! facilitator, HTTP transport and mechanism crates are re-exported only
//! behind their features; the facade adds no behavior of its own.
//!
//! The `runtime` feature exposes `r402::http::runtime::{SystemClock,
//! TokioRuntime}`, the tokio and system-time adapters, without the seller
//! or buyer stacks. Mechanism RPC and HTTP-server features re-export the
//! redacting [`transport`] seam; `transport-reqwest` additionally enables its
//! hardened native reqwest implementation.
#![forbid(unsafe_code)]

#[cfg(feature = "client")]
pub use r402_client as client;
pub use r402_core as core;
#[cfg(feature = "evm")]
pub use r402_evm as evm;
#[cfg(feature = "eip2612-gas")]
pub use r402_extensions as extensions;
#[cfg(feature = "facilitator")]
pub use r402_facilitator as facilitator;
#[cfg(any(feature = "http-client", feature = "http-server", feature = "runtime"))]
pub use r402_http as http;
#[cfg(feature = "ledger-sqlite")]
pub use r402_ledger_sqlite as ledger_sqlite;
#[cfg(feature = "server")]
pub use r402_server as server;
#[cfg(feature = "svm")]
pub use r402_svm as svm;
#[cfg(any(
    feature = "evm-rpc",
    feature = "http-server",
    feature = "svm-rpc",
    feature = "transport-reqwest"
))]
pub use r402_transport as transport;

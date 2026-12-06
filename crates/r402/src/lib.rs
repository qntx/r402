//! `r402` — facade crate for the x402 protocol SDK.
//!
//! The core protocol is always available as [`core`]. Buyer, server,
//! facilitator and HTTP transport crates are re-exported only behind their
//! features; the facade adds no behavior of its own.
#![forbid(unsafe_code)]

#[cfg(feature = "client")]
pub use r402_client as client;
pub use r402_core as core;
#[cfg(feature = "facilitator")]
pub use r402_facilitator as facilitator;
#[cfg(any(feature = "http-client", feature = "http-server"))]
pub use r402_http as http;
#[cfg(feature = "server")]
pub use r402_server as server;

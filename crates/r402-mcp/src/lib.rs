//! `r402-mcp` — x402 payment transport adapters for the Model Context Protocol.
//!
//! MCP payment signaling is part of tool results and metadata, not JSON-RPC
//! protocol errors: a payment-required answer is a tool result with
//! `isError: true`, payment payloads travel in request metadata, and settlement
//! receipts travel in result metadata. There is deliberately no 402 or
//! `-32042` protocol-error path on either side.
//!
//! ## Features
//!
//! - `client`: [`PayingClient`], a peer wrapper that probes unpaid, pays one
//!   strict-decoded offer through `r402-client` and retries once.
//! - `server`: [`PaymentHandler`], a [`rmcp::ServerHandler`] wrapper that
//!   prices exact tool names through `r402-server`.
//!
//! The feature-free [`meta`] module implements the wire shapes over `rmcp`'s
//! protocol types. Payment selection, verification, settlement ordering and
//! error codes stay in `r402-client`, `r402-server` and `r402-core`; no payment
//! logic is duplicated here.
//!
//! A buyer-facing receipt is attached in result `_meta` under
//! `x402/payment-response` whenever settlement ran — success, refusal or
//! pending. That differs from the TypeScript implementation's conditional
//! `afterSettleAborted` attachment and matches both the unconditional MCP
//! requirement and the HTTP transport. The receipt is never embedded inside
//! the payment-required object.
//!
//! Draft MRTR responses are a limitation of paid tools: a non-`Complete`
//! response is passed through and an authorization is abandoned rather than
//! settled.
#![forbid(unsafe_code)]
#![cfg_attr(
    test,
    allow(
        unused_crate_dependencies,
        reason = "dev-dependencies are exercised by the integration tests"
    )
)]

#[cfg(feature = "client")]
mod client;
pub mod meta;
#[cfg(feature = "server")]
mod server;

#[cfg(feature = "client")]
pub use client::{PayError, PayingClient, receipt};
#[cfg(feature = "server")]
pub use server::{Meter, PaymentHandler, Routes};

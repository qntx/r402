//! `r402-mcp` — x402 payment transport helpers for the Model Context Protocol.
//!
//! MCP payment signaling is part of tool results and metadata, not JSON-RPC
//! protocol errors: a payment-required answer is a tool result with
//! `isError: true`, payment payloads travel in request metadata, and settlement
//! receipts travel in result metadata. The feature-free [`meta`] module
//! implements those wire shapes over `rmcp`'s protocol types.
//!
//! The crate is transport-neutral in the same sense as the rest of the
//! workspace: payment selection, verification, settlement ordering and error
//! codes stay in `r402-client`, `r402-server` and `r402-core`. No payment logic
//! is duplicated here.
#![forbid(unsafe_code)]
#![cfg_attr(
    test,
    allow(
        unused_crate_dependencies,
        reason = "dev-dependencies are exercised by the integration tests"
    )
)]

#[cfg(feature = "client")]
use r402_client as _;

pub mod meta;

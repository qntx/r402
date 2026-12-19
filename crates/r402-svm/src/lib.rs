//! `r402-svm` — the Solana `exact` payment mechanism for x402.
//!
//! This stage contains the pure layer of the mechanism: wire shapes,
//! fixed Solana program layouts, canonical transaction decoding, static
//! Path 1 inspection, and the provider/submitter/signer traits. Path 2
//! smart-wallet verification and version-1 transaction construction are
//! not in this stage. Legacy and version-0 messages are accepted by
//! inspection; address lookup tables are rejected because this layer does
//! not resolve them.
//!
//! The `rpc` feature reads with bounded endpoint failover. Sends are never
//! retried on one endpoint, but identical signed transaction bytes are
//! rebroadcast to later endpoints after uncertain outcomes; the transaction
//! signature and recent-blockhash deduplication rules make that rebroadcast
//! safe, while a definitive refusal remains terminal before any uncertainty.
#![forbid(unsafe_code)]
#![cfg_attr(
    test,
    allow(
        unused_crate_dependencies,
        reason = "dev-dependencies are exercised by integration tests"
    )
)]

#[cfg(feature = "keypair")]
use solana_keypair as _;

/// Maximum micro-lamports per compute unit a sponsored transaction may carry.
#[cfg(any(feature = "client", feature = "facilitator"))]
pub(crate) const MAX_SPONSORED_COMPUTE_UNIT_PRICE: u64 = 5_000_000;

#[cfg(feature = "client")]
pub mod client;
pub mod error;
#[cfg(feature = "facilitator")]
pub mod facilitator;
#[cfg(feature = "facilitator")]
pub mod inspect;
pub mod networks;
pub mod programs;
pub mod provider;
#[cfg(feature = "rpc")]
pub mod rpc;
#[cfg(feature = "server")]
pub mod server;
#[cfg(feature = "facilitator")]
pub mod settle;
pub mod signer;
pub mod sponsor;
pub mod transaction;
#[cfg(feature = "facilitator")]
pub mod verify;
pub mod wire;

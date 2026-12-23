//! `r402-svm` — the Solana `exact` payment mechanism for x402.
//!
//! This crate contains the pure layer of the mechanism: wire shapes,
//! fixed Solana program layouts, canonical transaction decoding, static
//! Path 1 inspection, simulation-based Path 2 smart-wallet verification,
//! ledger-bound post-settlement reconciliation, and the provider/submitter/signer
//! traits. Legacy and version-0 messages are accepted by inspection.
//! Version-0 address lookup tables are resolved before inspection so account
//! references use runtime key order. Version-1 transactions are rejected
//! before path selection.
//!
//! The `rpc` feature reads with bounded endpoint failover. Sends are never
//! retried on one endpoint, but identical signed transaction bytes are
//! rebroadcast to later endpoints after uncertain outcomes; the transaction
//! signature and recent-blockhash deduplication rules make that rebroadcast
//! safe, while a definitive refusal remains terminal before any uncertainty.
//! Smart-wallet and static ALT payments require same-chain transaction history.
//! Providers return verified message hashes, execution slots and ordered keys.
//! Retries reuse the initial admission path and terms across configuration changes.
//! Unknown signatures remain pending after blockhash expiry and restart.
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
#[cfg(feature = "facilitator")]
mod lookup;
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
#[cfg(feature = "facilitator")]
pub mod smart_wallet;
pub mod sponsor;
pub mod transaction;
#[cfg(feature = "facilitator")]
pub mod verify;
pub mod wire;

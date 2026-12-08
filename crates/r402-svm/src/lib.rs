//! `r402-svm` — the Solana `exact` payment mechanism for x402.
//!
//! This stage contains the pure layer of the mechanism: wire shapes,
//! fixed Solana program layouts, canonical transaction decoding, static
//! Path 1 inspection, and the provider/submitter/signer traits. Path 2
//! smart-wallet verification and version-1 transaction construction are
//! not in this stage. Legacy and version-0 messages are accepted by
//! inspection; address lookup tables are rejected because this layer does
//! not resolve them.
#![forbid(unsafe_code)]
#![cfg_attr(
    test,
    allow(
        unused_crate_dependencies,
        reason = "dev-dependencies are exercised by integration tests"
    )
)]

#[cfg(feature = "rpc")]
use reqwest as _;
#[cfg(feature = "keypair")]
use solana_keypair as _;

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

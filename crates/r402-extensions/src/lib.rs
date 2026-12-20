//! Wire types, merge participation and validation of x402 protocol
//! extensions.
//!
//! One cargo feature per extension. This crate depends on `r402-core` only
//! and carries no chain behaviour: it extracts, validates and declares
//! extension data. The mechanism crates (r402-evm) consume it.
//!
//! - `eip2612-gas` — [`eip2612_gas`]: the `eip2612GasSponsoring` extension.

#![forbid(unsafe_code)]

#[cfg(feature = "eip2612-gas")]
pub mod eip2612_gas;

//! EVM `upto` payment scheme with the Permit2 and EIP-3009 asset-transfer methods.
//!
//! The implementation covers the authorization flow only. A requirements
//! amount is the signed maximum; settlement chooses an actual amount up to
//! that maximum, and a valid zero actual amount is a no-charge settlement.

#[cfg(feature = "client")]
pub mod client;
#[cfg(feature = "facilitator")]
pub mod facilitator;
#[cfg(feature = "server")]
pub mod server;
#[cfg(feature = "facilitator")]
pub(crate) mod settle;
#[cfg(feature = "facilitator")]
pub mod verify;

#[cfg(all(test, feature = "facilitator"))]
pub(crate) mod testutil;

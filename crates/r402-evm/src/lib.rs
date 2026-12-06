//! `r402-evm` — the x402 `exact` scheme on EVM networks.
//!
//! This crate implements the strict scheme wire shapes, the network and
//! default-asset table, EIP-712 typed-data hashing, signature parsing and
//! classification, and read-only verification over a narrow chain-provider
//! trait. EIP-3009 and Permit2 are supported. ERC-7710, gas-sponsoring
//! extensions, the `upto` scheme and transaction fee bumping are explicit
//! non-goals. Verification of a counterfactual ERC-6492 wallet is fail-closed:
//! the factory allowlist is empty unless the facilitator configures it. A
//! counterfactual Permit2 payment is rejected as `permit2_allowance_required`:
//! without the later gas-sponsoring extensions, an undeployed wallet cannot
//! have approved Permit2.
//!
//! The crate is feature-split by role: `client` for payload creation,
//! `server` for pricing and requirement finishing, `facilitator` for
//! verification and settlement, and `local-signer` for a local secp256k1
//! signer. This first implementation layer contains the always-shared wire,
//! network, EIP-712, signature and provider types plus facilitator-side
//! verification; role modules that arrive with later settlement and payload
//! layers are already feature-gated so the module layout is stable.
#![forbid(unsafe_code)]
#![cfg_attr(
    test,
    allow(
        unused_crate_dependencies,
        clippy::panic,
        clippy::unwrap_used,
        clippy::unwrap_in_result,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::shadow_unrelated,
        clippy::clone_on_ref_ptr,
        clippy::redundant_clone,
        clippy::assert_is_empty,
        clippy::type_complexity,
        clippy::default_trait_access,
        clippy::needless_pass_by_value,
        clippy::missing_assert_message,
        clippy::too_many_lines,
        reason = "unit tests use concise panic-driven fixtures, exhaustive tables and explicitly shadowed independent cases"
    )
)]

pub mod eip712;
pub mod error;
pub mod networks;
pub mod provider;
pub mod signature;
pub mod wire;

#[cfg(feature = "client")]
pub mod client;
#[cfg(feature = "facilitator")]
mod facilitator;
#[cfg(feature = "facilitator")]
pub mod rpc;
#[cfg(feature = "server")]
pub mod server;
#[cfg(feature = "facilitator")]
pub(crate) mod settle;
#[cfg(feature = "facilitator")]
pub mod submitter;
#[cfg(feature = "facilitator")]
pub mod verify;

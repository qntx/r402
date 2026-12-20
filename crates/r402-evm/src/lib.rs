//! `r402-evm` — the x402 `exact` and `upto` schemes on EVM networks.
//!
//! This crate implements the strict scheme wire shapes, the network and
//! default-asset table, EIP-712 typed-data hashing, signature parsing and
//! classification, and read-only verification over a narrow chain-provider
//! trait. `exact` supports EIP-3009 and Permit2; `upto` supports the Permit2
//! and EIP-3009 asset-transfer methods in the authorization flow. ERC-7710,
//! the `erc20ApprovalGasSponsoring` extension and transaction fee bumping are
//! explicit non-goals; `eip2612GasSponsoring` is supported for Permit2 in
//! both schemes, settling atomically through the proxy's `settleWithPermit`
//! (ARCHITECTURE §6). Verification of a counterfactual ERC-6492 wallet is fail-closed:
//! the factory allowlist is empty unless the facilitator configures it. In
//! `exact`, a counterfactual Permit2 payment is rejected as
//! `permit2_allowance_required`: an EIP-2612 permit is ECDSA-only, so an
//! undeployed wallet can never use the gas-sponsoring extension.
//!
//! Upto requirements amounts are phase-dependent: the maximum at verification
//! and the actual charge at settlement. The facilitator re-verifies the
//! signature over the signed maximum, executes at most that maximum, treats a
//! valid zero charge as a no-charge settlement, and proves nonzero settled
//! amounts from the strict canonical proxy receipt shape. Because each proxy
//! binds one facilitator (the Permit2 witness, the ERC-3009 payment-info
//! settler committed through the authorization nonce), upto settlement uses
//! account-directed signing with that account's own nonce sequence; `exact`
//! settlement keeps round-robin pool selection.
//!
//! The crate is feature-split by role: `client` for payload creation,
//! `server` for pricing and requirement finishing, `facilitator` for
//! verification and settlement, and `local-signer` for a local secp256k1
//! signer. Randomness is injected through [`r402_core::entropy::Entropy`];
//! the `client` and `facilitator` features enable `r402-core/getrandom`, whose
//! `OsEntropy` is the production source. Settlement uses a write-ahead
//! transaction model: signing never sends, the ledger records the hash before
//! submission, and unknown send outcomes remain pending rather than being
//! retried blindly.
//!
//! The `rpc` feature carries [`rpc::RpcProvider`], which implements the
//! chain-provider trait over the injected HTTP transport seam. Endpoint display
//! redacts credentials, paths and query strings.
//! `r402_transport::ReqwestTransport::new` enforces a per-call timeout,
//! HTTP/1.1-only connections and disabled proxies. Reads have bounded jittered
//! retries with ordered endpoint failover. Raw sends are never retried on one
//! endpoint, but identical signed bytes are rebroadcast to later endpoints after uncertain
//! outcomes; the sender nonce and identical transaction hash deduplicate them.
//! When every endpoint connect fails, the outcome is certainly-unsent and
//! retryable by the driver.
//!
//! Stage 1 deliberately does not fee-bump or retry a send on one endpoint.
//! If the base fee rises above a signed transaction's fee cap, that transaction can remain
//! stuck: its settlement reports `settlement_pending` until the payment
//! validity window ends, and later transactions of the same facilitator
//! account queue behind it. Multiple accounts bound the blast radius. Nonce
//! gap recovery reuses only nonces whose transactions certainly were not
//! accepted or whose signed-never-sent reservation is older than
//! [`submitter::RECLAIM_AFTER`]; once reused, the old signed transaction can
//! never land, while its old ledger record observes `NotYet` until expiry.
//! This trades a temporary pending record for freedom from permanent nonce
//! gaps without making double settlement possible.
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
        clippy::excessive_nesting,
        clippy::significant_drop_tightening,
        reason = "unit tests use concise panic-driven fixtures, exhaustive tables and explicitly shadowed independent cases"
    )
)]

pub mod eip712;
#[cfg(any(feature = "client", feature = "facilitator"))]
pub(crate) mod encode;
pub mod error;
pub mod networks;
pub mod provider;
pub mod signature;
pub mod wire;

#[cfg(feature = "client")]
pub mod client;
#[cfg(feature = "client")]
pub(crate) mod client_sponsoring;
#[cfg(feature = "facilitator")]
mod facilitator;
#[cfg(feature = "facilitator")]
pub(crate) mod gas_sponsoring;
#[cfg(feature = "facilitator")]
pub(crate) mod permit2;
#[cfg(feature = "rpc")]
pub mod rpc;
#[cfg(feature = "server")]
pub mod server;
#[cfg(feature = "facilitator")]
pub(crate) mod settle;
#[cfg(feature = "facilitator")]
pub mod submitter;
#[cfg(feature = "facilitator")]
pub mod verify;

pub mod upto;

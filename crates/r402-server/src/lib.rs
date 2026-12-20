//! `r402-server` — the runtime-agnostic x402 resource-server engine.
//!
//! The engine turns route offers into `PaymentRequired` messages through
//! registered `ServerMechanism` implementations and the facilitator's
//! `/supported` snapshot, matches presented payments without a facilitator
//! call, and drives the authorization and upfront payment flows through a
//! small [`FacilitatorPort`]. Time comes from injected `Clock` and
//! `Sleeper` traits, and settlement claimant keys from injected
//! [`r402_core::entropy::Entropy`]; the only runtime dependency is tokio's
//! runtime-free `Notify` used for single-flight cache coordination.
//!
//! The engine is transport-free: it does not parse HTTP, execute the
//! protected resource, serialize headers, spawn background tasks, authenticate
//! callers or choose deployment configuration. The transport decides how a
//! [`Begin`] is represented. Persistent storage, signer management and
//! facilitator discovery are non-goals.
//!
//! Settlements are reconciled exactly once after [`ServerConfig::reconcile_delay`]
//! when the first answer is a fault or `settlement_pending`. Upfront payments
//! never call verify. Buyer-facing settlement receipts never carry the
//! facilitator's diagnostic `errorMessage`.
#![forbid(unsafe_code)]
#![cfg_attr(
    test,
    allow(
        unused_crate_dependencies,
        reason = "dev-dependencies are exercised by the integration tests"
    )
)]

mod cache;
mod engine;

pub use engine::{
    Authorized, Begin, BuildError, CacheConfig, FacilitatorPort, Offer, Presented, ResourceServer,
    ResourceServerBuilder, Route, ServerConfig, SettleAmountError, Settled, Settlement,
};

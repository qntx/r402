//! `r402-client` — the runtime-agnostic x402 buyer engine.
//!
//! The client evaluates a `PaymentRequired` in a fixed order for every
//! `accepts` entry: first whether the payment flow is known, then whether
//! the scheme is registered, scheme policy, network policy, asset policy,
//! whether the amount parses as `u128` and is within the per-payment
//! maximum, and finally whether a registered mechanism supports the network,
//! asset transfer method and payment flow. Several mechanisms may share one
//! scheme. Registration never rejects a mechanism, including a repeated
//! registration of one type; each entry uses the first supporting mechanism
//! in registration order, and an entry no mechanism supports is skipped
//! before any budget reservation. Acceptable entries are selected by flow
//! preference (`authorization`, then `upfront`, then `escrow`) and otherwise
//! by the server's `accepts` order. Only then is the fixed-window budget
//! reserved for the selected entry, before the mechanism creates the payload.
//!
//! The engine is transport-free and does not send HTTP requests, retry 402
//! answers, interpret receipts, manage signers or persist budget state.
//! Those belong to the transport and embedding application. The assembled
//! payload echoes `accepted` and extension data verbatim and carries the
//! resource of the `PaymentRequired`.
#![forbid(unsafe_code)]
#![cfg_attr(
    test,
    allow(
        unused_crate_dependencies,
        reason = "dev-dependencies are exercised by the integration tests"
    )
)]

mod engine;

pub use engine::{
    AssetKey, Budget, BuildError, Client, ClientBuilder, PayError, Payment, Policy, Refusal,
};

//! `r402-facilitator` — the runtime-agnostic x402 facilitator engine.
//!
//! The engine verifies payments, settles them through the write-ahead
//! state machine of `r402-core`, bounds the number of detached settlements,
//! reports shutdown progress and serves `/supported` from an immutable
//! mechanism registry. It is transport-free: time, sleepers and task
//! spawning are injected, and the optional `axum` feature only adapts the
//! engine to HTTP. Persistence, signer management, authentication, CORS and
//! deployment configuration are non-goals; mechanisms and ledger backends
//! are supplied by the embedding application.
//!
//! # HTTP contract
//!
//! | case | status | body |
//! |---|---|---|
//! | transport `TooLarge` or `body.len() > MAX_JSON_BYTES` | 413 | `invalid_payload` |
//! | malformed or repeated `Idempotency-Key` | 400 | `invalid_payload` |
//! | undecodable payload or requirements | 400 | the decode code |
//! | wrong `x402Version` | 200 | `invalid_x402_version` |
//! | shutdown started | 503 | `unexpected_verify_error` / `unexpected_settle_error`, "facilitator is shutting down" |
//! | unknown scheme | 200 | `unsupported_scheme` |
//! | unserved network | 200 | `invalid_network` |
//! | admission `Forbidden` | 403 | `unexpected_verify_error` / `unexpected_settle_error` with the denial reason |
//! | admission `TooManyRequests` | 429 | `unexpected_verify_error` / `unexpected_settle_error` with the denial reason |
//! | `accepted` mismatch | 200 | the mismatch code (`amount` is checked by verify only) |
//! | verify success | 200 | `isValid:true` with the payer |
//! | mechanism rejection | 200 | the mechanism's response |
//! | mechanism fault or verify timeout | 500 | `unexpected_verify_error` without diagnostics |
//! | settlement overload | 503 | `unexpected_settle_error`, "facilitator overloaded" |
//! | settlement success | 200 | the core settlement response |
//! | settlement pending or other failure | 200 | the core settlement response |
//! | settlement fault | 500 | `unexpected_settle_error` without diagnostics |
//!
//! Wildcard (`namespace:*`) registrations serve matching payments but are
//! not enumerated in `/supported.kinds`, because a wildcard cannot be
//! enumerated. `/supported.signers` is computed on every call. A settlement
//! body whose network cannot be decoded names the raw requirements network
//! when it parses, then the raw accepted network, then the registry's first
//! exact network: `SettleResponse.network` is required even when the request
//! named no usable network.
//!
//! `/settle` never calls `/verify` first. Validity is established by
//! settlement (core specification §6.1): the mechanism re-checks the payment
//! in `Settlement::prepare`, and a refusal is the §7.2 error response
//! `200 success:false` with the mechanism's code and an empty transaction.
//!
//! A caller may send one `Idempotency-Key` header as the settlement's
//! claimant. Only that claimant receives `success:true` for a confirmed
//! payment; other callers receive `duplicate_settlement` with the
//! transaction. A keyless payment succeeds only for the call that verifiably
//! stores its confirmed outcome. Failed outcomes are replayed to every
//! caller.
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
    BuildError, Config, Denial, Facilitator, FacilitatorBuilder, Finished, InFlight, Observer,
    Operation, Outcome, Reply, Runtime, ShutdownReport, Status, TooLarge,
};

#[cfg(feature = "axum")]
mod router;

#[cfg(feature = "axum")]
pub use router::{Authorize, RouterConfig, router};

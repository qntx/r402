//! `r402-testkit` — test support for r402 (`publish = false`).
//!
//! A manual clock and sleeper, a deterministic executor that also serves
//! as the [`Spawn`](r402_core::settle::Spawn) of tests, a scripted fake
//! facilitator mechanism and an instrumented ledger wrapper, the reference
//! model of the settlement state machine, the differential driver that
//! checks the real driver and ledger against it under random
//! interleavings, ledger faults and crashes, and the ledger conformance
//! suite every ledger backend runs.
//!
//! Nothing here is used outside tests.
#![forbid(unsafe_code)]
#![cfg_attr(
    test,
    allow(
        unused_crate_dependencies,
        reason = "dev-dependencies are exercised by the integration tests"
    )
)]

pub mod differential;
pub mod fake;
pub mod ledger_suite;
pub mod model;
pub mod runtime;
pub mod time;
pub mod trace;

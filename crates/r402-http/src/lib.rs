//! `r402-http` — x402 HTTP transport adapters.
//!
//! ## Features
//!
//! - `server`: seller tower layer and the remote facilitator port. The remote
//!   facilitator runs over the injected `r402-transport` implementation, so it
//!   does not require reqwest or tokio.
//! - `client`: buyer tower layer over reqwest requests.
//! - `in-process`: in-process facilitator port adapter.
//! - `tokio`: [`runtime::TokioRuntime`] and [`runtime::SystemClock`] adapters.
//!   This is a feature rather than a target cfg so one feature set has the
//!   same public API on every target; embedders choose the runtime. The
//!   facade's `runtime` feature enables it for native applications.
//!   [`runtime::SystemRandom`] remains part of `server` because getrandom is
//!   portable when the final binary enables the appropriate backend.
//!
//! The buyer seam is tower rather than reqwest-middleware: the middleware
//! trait is async-trait based, while this workspace forbids async-trait and
//! `reqwest::Client` already implements `tower::Service`. A tower layer
//! therefore composes without another abstraction or dependency.
//!
//! ## Duplicate settlements
//!
//! A payment is delivery authority exactly once. When a buyer repeats the
//! same payment signature after it confirmed, the seller answers `402`
//! without delivering the body again. Upfront settlement happens before the
//! handler, so the handler never runs; responses carry `PAYMENT-REQUIRED`
//! with `error` equal to `duplicate_settlement` and `PAYMENT-RESPONSE` with
//! `success:false`, the same reason, the transaction, network, and payer. In
//! the authorization flow the handler runs while settlement is decided, but
//! its body is withheld; the response carries that `PAYMENT-RESPONSE`
//! without `PAYMENT-REQUIRED`. If a real mechanism
//! already rejects the consumed authorization during verify, the buyer
//! instead receives that verify refusal. The `PAYMENT-RESPONSE` of that 402
//! carries the transaction reference — the receipt a seller can match to
//! honour a purchase whose delivery was lost; the protocol does not give
//! at-least-once delivery.
#![forbid(unsafe_code)]
#![cfg_attr(
    test,
    allow(
        unused_crate_dependencies,
        reason = "dev-dependencies are exercised by the integration tests"
    )
)]

pub mod runtime;

#[cfg(feature = "client")]
mod buyer;
#[cfg(feature = "in-process")]
mod in_process;
#[cfg(feature = "server")]
mod remote;
#[cfg(feature = "server")]
mod seller;

#[cfg(feature = "client")]
pub use buyer::{PayError, PayLayer, PayService, receipt};
#[cfg(feature = "in-process")]
pub use in_process::InProcess;
#[cfg(feature = "server")]
pub use remote::{RemoteConfig, RemoteFacilitator};
#[cfg(feature = "server")]
pub use seller::{
    ALLOW_HEADERS, BoxError, EXPOSE_HEADERS, LayerConfig, PaymentLayer, PaymentService,
    ResponseBody, Routes, SettleAmount,
};

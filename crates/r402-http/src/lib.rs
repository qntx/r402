//! `r402-http` — x402 HTTP transport adapters.
//!
//! The always-available [`runtime`] module adapts tokio and the system clock
//! to the runtime-free engines. The `server` feature provides the seller
//! tower layer and the remote facilitator port; `client` provides the buyer
//! tower layer; `in-process` adapts an in-process facilitator engine.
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
//! instead receives that verify refusal. This is how the transport
//! deduplicates settlement as the specification requires. The protocol does
//! not provide at-least-once delivery of the resource body; a seller that
//! needs a buyer-visible receipt or recovery path must expose that as its
//! own application functionality.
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
pub use buyer::{PayError, PayLayer, PayService, Receipt, receipt};
#[cfg(feature = "in-process")]
pub use in_process::InProcess;
#[cfg(feature = "server")]
pub use remote::{RemoteConfig, RemoteError, RemoteFacilitator};
#[cfg(feature = "server")]
pub use seller::{
    ALLOW_HEADERS, BoxError, EXPOSE_HEADERS, LayerConfig, PaymentLayer, PaymentService,
    ResponseBody, Routes,
};

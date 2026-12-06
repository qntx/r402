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

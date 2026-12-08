# r402

`r402` — facade crate for the x402 protocol SDK.

The core protocol is always available as `core`. Buyer, server,
facilitator, HTTP transport and mechanism crates are re-exported only
behind their features; the facade adds no behavior of its own.

The `runtime` feature exposes `r402::http::runtime::{SystemClock,
TokioRuntime}`, the tokio and system-time adapters, without the seller
or buyer stacks. Mechanism RPC and HTTP-server features re-export the
redacting `transport` seam; `transport-reqwest` additionally enables its
hardened native reqwest implementation.

## License

Licensed under either of MIT or Apache-2.0 at your option.

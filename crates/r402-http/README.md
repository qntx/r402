# r402-http

`r402-http` — x402 HTTP transport adapters.

The always-available `runtime` module adapts tokio and the system clock
to the runtime-free engines. The `server` feature provides the seller
tower layer and the remote facilitator port; `client` provides the buyer
tower layer; `in-process` adapts an in-process facilitator engine.

The buyer seam is tower rather than reqwest-middleware: the middleware
trait is async-trait based, while this workspace forbids async-trait and
`reqwest::Client` already implements `tower::Service`. A tower layer
therefore composes without another abstraction or dependency.

## License

Licensed under either of MIT or Apache-2.0 at your option.

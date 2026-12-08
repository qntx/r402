# r402-transport

`r402-transport` — the redacting HTTP transport seam used by r402 RPC clients.

The crate defines one outbound HTTP exchange and a minimal transport trait.
Errors classify only what the caller needs for correctness — connection
before any request byte was sent, timeout, an over-large response, or any
other failure — and never carry endpoint text, request bodies or response
bodies. The optional `reqwest` feature provides the hardened native
implementation used by the mechanism RPC clients: HTTP/1.1 only, all
proxies disabled and a deadline for the whole exchange.

## License

Licensed under either of MIT or Apache-2.0 at your option.

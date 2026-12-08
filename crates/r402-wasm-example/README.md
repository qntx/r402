# r402-wasm-example

`r402-wasm-example` — proof that the r402 RPC stacks run on `wasm32-unknown-unknown`.

The crate contains the JavaScript edge that library crates
deliberately do not own: a fetch-based `FetchTransport`, a `setTimeout`
sleeper and entropy through `getrandom`'s JavaScript backend. This
publish=false crate is the outermost JavaScript edge used by the
Node-hosted wasm test binary, so JavaScript backend features are
enabled here rather than in any publishable library crate.

## License

Licensed under either of MIT or Apache-2.0 at your option.

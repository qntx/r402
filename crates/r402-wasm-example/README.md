# r402-wasm-example

`r402-wasm-example` — proof that the r402 RPC stacks run on `wasm32-unknown-unknown`.

The crate contains the browser/Worker/JavaScript edge that library crates
deliberately do not own: a fetch-based `FetchTransport`, a `setTimeout`
sleeper and entropy through `getrandom`'s JavaScript backend. It exists as
the final wasm binary/test crate, so JavaScript backend features are
enabled here rather than in any publishable library crate.

## License

Licensed under either of MIT or Apache-2.0 at your option.

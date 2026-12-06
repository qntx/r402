# r402

Rust implementation of the [x402](https://www.x402.org/) v2 payment
protocol: the HTTP 402 payment-required flow between buyers, resource
servers and facilitators.

This branch, `next`, is the 1.0 rewrite. The 0.22 tree on `main` is
removed here; the rewrite is derived from the upstream x402
specification at protocol version 2 and is organised in stages. Stage 0
is the foundation: only the three crates below exist so far.

## Crates

| Crate | Purpose |
| --- | --- |
| [`r402-core`](crates/r402-core) | Sans-IO protocol core: wire types, CAIP-2, amounts, flows, mechanism traits and the settlement state machine. No async runtime, no HTTP, no clock, no RNG; builds for wasm32. |
| `r402-testkit` | Reference model, fakes, manual clock and the shared ledger suite (`publish = false`). |
| `r402-conformance` | Vendored requirements, waivers, `reqcheck` and wire-vector replay (`publish = false`). |

Later crates are planned per [ARCHITECTURE.md](ARCHITECTURE.md) §3/§10:
client, server and facilitator engines on the frozen core API in stage
1, HTTP/MCP/A2A transports, one mechanism crate per chain family, spec
extensions, and an `r402` facade crate with feature-gated re-exports.

## Quick links

- [ARCHITECTURE.md](ARCHITECTURE.md) — the binding design document
- [CONTRIBUTING.md](CONTRIBUTING.md) — development, testing and release
- [SECURITY.md](SECURITY.md) — supported versions and threat model

## Local gate

```bash
just ci
```

runs the same checks as CI: formatting, clippy, tests, feature matrix,
docs, `cargo deny`, the wasm32 build of `r402-core`, `reqcheck`, the
dependency-direction check, the census and the README check.

## License

Licensed under either of [MIT](LICENSE-MIT) or
[Apache-2.0](LICENSE-APACHE) at your option.

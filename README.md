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
| [`r402-ledger-sql`](crates/r402-ledger-sql) | Settlement ledger state machine over a synchronous SQL connection seam; no driver; builds for wasm32. |
| [`r402-ledger-sqlite`](crates/r402-ledger-sqlite) | Native durable SQLite ledger driver: WAL, one writer thread and multi-process atomicity on one host. |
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
docs, `cargo deny`, the wasm32 feature matrix, `reqcheck`, the
dependency-direction check, the census and the README check.

## WebAssembly

Every publishable library crate except `r402-ledger-sqlite` builds for
`wasm32-unknown-unknown`. The `r402-http` client layer is a reqwest-typed
tower layer and is checked in the wasm matrix, but it is not linked into the
proof cdylib; browser applications use the mechanism and server engines over
the transport seam instead.

Library crates never enable getrandom's JavaScript backends. The final wasm
binary enables every getrandom version actually present in its graph through
feature unification, in target-specific dependencies:

```toml
[target.'cfg(all(target_arch = "wasm32", target_os = "unknown"))'.dependencies]
getrandom   = { version = "0.4.3", default-features = false, features = ["std", "wasm_js"] }
getrandom03 = { package = "getrandom", version = "0.3.4", default-features = false, features = ["wasm_js"] }
getrandom02 = { package = "getrandom", version = "0.2.17", default-features = false, features = ["js"] }
```

Declare only the versions present in the application graph; the renamed
dependencies above let distinct major versions coexist. In this workspace's
proof graph the versions are pulled as follows:

| graph | getrandom versions | dependency path |
| --- | --- | --- |
| server or remote-facilitator use through `r402-http` | 0.4.x | `r402-http` -> `getrandom` |
| EVM facilitator/local signer | 0.4.x and 0.2.17 | `r402-evm` directly uses 0.4.x; `r402-evm` -> `alloy-signer(-local)` -> `elliptic-curve`/`k256` -> `rand_core` 0.6 -> `getrandom` 0.2.17 |
| SVM keypair support | 0.4.x and 0.3.4 | `r402-svm` directly uses 0.4.x; `r402-svm` -> `solana-keypair` -> `rand` 0.9 -> `rand_core` 0.9 -> `getrandom` 0.3.4 |

The direct backend dependencies exist only to unify features. An application
that denies `unused_crate_dependencies` must reference them once in its final
binary crate, for example `use getrandom02 as _;`, `use getrandom03 as _;`,
and (when direct) `use getrandom as _;`. No `RUSTFLAGS` or
custom `--cfg` is needed with getrandom 0.3.4/0.4.3: in
`getrandom-0.3.4/src/backends.rs`, the backend selection branch is
`cfg(all(target_arch = "wasm32", any(target_os = "unknown", target_os = "none")))`
and the nested `cfg(feature = "wasm_js")` selects the JavaScript backend, so
the crate feature alone is sufficient on `wasm32-unknown-unknown`.
`python3 tools/wasm.py` checks the matrix, `just wasm-test` runs the Node
proof, and `just wasm-size` measures the final binary.

## License

Licensed under either of [MIT](LICENSE-MIT) or
[Apache-2.0](LICENSE-APACHE) at your option.

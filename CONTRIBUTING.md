# Contributing to r402

This document covers how to develop, test, and release r402. Please read
it before opening a pull request.

## Principles

[AGENTS.md](AGENTS.md) is binding for every change: remove obsolete
paths instead of adding compatibility layers, choose the simplest
implementation that fully meets the requirement, grow the system in
layers on top of a product that already works, and keep components
modular. [ARCHITECTURE.md](ARCHITECTURE.md) wins over any other input
where they differ; if you find it wrong against the specification, stop
and report instead of improvising.

By contributing, you agree that your contributions are dual-licensed
under the project's [MIT](LICENSE-MIT) OR [Apache-2.0](LICENSE-APACHE)
terms.

## Prerequisites

| Tool | Notes |
| --- | --- |
| Rust | The pinned toolchain (`rust-toolchain.toml`, 1.100) plus `.github/nightly-toolchain` for rustfmt, clippy and fuzz |
| `cargo-deny` | License, ban, and advisory checks |
| `cargo-hack` | Feature-matrix check (`just features`) |
| `cargo-fuzz` | Fuzz targets under `fuzz/` |
| `just` | Task runner (`Justfile`) |
| Node | `npx` runs taplo |
| `wasm32-unknown-unknown` | Target for `r402-core` (`rustup target add wasm32-unknown-unknown`) |

## Local gate

`just ci` runs the full gate in CI order. Each step:

| Recipe | What it is |
| --- | --- |
| `fmt-check` | `cargo +nightly fmt --check` with the pinned nightly (rustfmt.toml options are nightly-only) |
| `taplo` | TOML formatting check |
| `lint` | `clippy --workspace --all-targets --all-features -- -D warnings` |
| `test` | `cargo test --workspace --all-features` |
| `features` | `cargo hack check --each-feature --no-dev-deps` |
| `doc` | `RUSTDOCFLAGS="-D warnings" cargo doc` |
| `deny` | `cargo deny check` |
| `wasm` | wasm32 build and clippy of `r402-core` |
| `reqcheck` | requirement-to-test linkage check |
| `deps` | dependency-direction check (`tools/check-deps.py`) |
| `census` | panicking constructs, unsafe and async-trait census |
| `readme` | crate READMEs match their crate docs |

The nightly in `.github/nightly-toolchain` is bumped deliberately by a
maintainer pull request that also fixes any new lints.

## Layout

```text
crates/
  r402-core/         sans-IO protocol core: wire types, CAIP-2, amounts, flows,
                     mechanism traits, settlement ledger. No async runtime, no
                     HTTP, no clock, no RNG; builds for wasm32-unknown-unknown
  r402-testkit/      settlement reference model, fakes, manual clock, ledger
                     suite (publish = false)
  r402-conformance/  vendored requirements, waivers, reqcheck, vector replay
                     (publish = false)
fuzz/                cargo-fuzz targets; own workspace, excluded from the main one
tools/               python checks wired into the local gate and CI
```

## Testing rules

- Unit tests live inline in `#[cfg(test)]` modules next to the code.
- Behaviour tests live in `tests/` per topic.
- proptest regression files are committed.
- `r402-core` non-test code contains no `unwrap`/`expect`/`panic!`,
  indexing or slicing that can fail, no lossy `as` casts, no `unsafe`
  (`#![forbid(unsafe_code)]` in every crate), no `async-trait`.
  `tools/census.py` enforces this in CI.
- A mechanism crate plugs into the differential driver by implementing
  `r402_testkit::differential::ScriptedChain` for its scripted chain and
  calling `differential::run` with the `scenarios()`/`schedules()`
  strategies; a ledger backend runs `ledger_suite::ledger_suite`.

## How to add a requirement-linked test

Requirements are vendored in
`crates/r402-conformance/requirements/in-scope.json`, regenerated with
`python3 crates/r402-conformance/vendor.py <dossier-dir>`
(which records the upstream commit it was taken from).

Write the test in whichever crate owns the behaviour and put one doc
line per requirement id directly above the `#[test]`:

```rust
/// req: CORE-123
#[test]
fn rejects_a_wrongly_typed_amount() {}
```

`just reqcheck` fails when an in-scope MUST/SHOULD/REQUIRED/implied
entry has neither a test nor a waiver, and when a `req:` id does not
exist in the vendored requirements. Waivers live in
`crates/r402-conformance/waivers.toml`:

```toml
[[waiver]]
id      = "CORE-123"
reason  = "why the requirement is not testable here"
decided = "2026-12-06"
```

A waiver must name a real spec ambiguity or an item of a later stage;
never a convenience.

## Commits and pull requests

Conventional Commits in English: `<type>(<scope>): <subject>`, subject
in the imperative, 50 characters or less, details in the body at 72
characters per line. Never `--no-verify`. Pull requests target `next`.

## Releases

Releases are cut by a maintainer: bump the workspace version, write the
dated `## [<version>] - YYYY-MM-DD` section in CHANGELOG.md, merge, tag
`v<version>` and push the tag. `release.yml` re-runs the full CI gate on
the tagged commit, verifies the tag against the `r402-core` version and
the CHANGELOG, publishes the crates, and drafts the GitHub release. A
manual `workflow_dispatch` run is a dry run and publishes nothing.

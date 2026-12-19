# AGENTS.md

- Do not preserve backward compatibility. Remove obsolete paths instead of adding compatibility layers, fallbacks, or migrations.
- Choose the simplest implementation that fully meets the current requirements. Avoid speculative abstractions, configuration, and indirection.
- Grow the system in layers. Start from the smallest version that works end to end, and add each new capability on top of a product that already works. Never trade a working product for unfinished complexity.
- Keep components modular and concerns clearly separated.
- Prefer established, well-maintained libraries when they reduce overall complexity or improve reliability. Do not reimplement common functionality without a clear reason.
- Lean on the dependencies already in the project before writing your own implementation or adding packages. Do not assume a library lacks a capability without checking its documentation and types.
- Make architectural decisions for the long term. Do not accept a stopgap that only works for now and is meant to be replaced later.

## Invariants no check enforces

- Ledger TTLs come from the payment's validity window (`Settlement::valid_until`), never from a constant.
- `Settlement::prepare` sends nothing; `submit` returns a `Rejection` only when the transaction certainly was not accepted by any node and cannot land; an unknown outcome is a `Fault`.
- The ledger records the transaction reference before anything is sent (write-ahead); `observe` answers `NotYet` for a transaction the chain does not know.
- Only `Prepare::NoCharge` yields a success with an empty transaction; it releases the reservation and stores nothing.
- Success for a confirmed payment goes to its claimant only (or, for a keyless reservation, to the one call whose ledger `complete` stored it); every other caller gets `duplicate_settlement` with the transaction.
- Code that holds a settlement reservation runs through `spawn_settle` (or is otherwise driven to completion); never race or drop it.
- `Rejection` messages and `Fault` sources never carry RPC URLs, keys or upstream bodies onto the wire.
- Serialisation never emits `null`; new wire fields are `Option` with `skip_serializing_if` and a decode limit in `limits.rs`.
- Wire error codes come from `ErrorCode` or a mechanism enum implementing `AsErrorCode`, never from string literals at use sites.
- `EXTENSION-RESPONSES` data never gets a field on a buyer-facing type.
- Run the gate with `just ci`; refresh vendored requirements and vectors only through `crates/r402-conformance/vendor.py`.

## Commands

- `just wasm` — build and clippy the wasm32 workspace feature matrix.
- `just wasm-test` — run the Node-hosted wasm transport proof.
- `just wasm-size` — measure release wasm binaries raw, after `wasm-opt -Oz`, and gzipped.

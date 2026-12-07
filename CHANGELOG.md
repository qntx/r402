# Changelog

All notable changes to `r402` are documented in this file.

The format is based on [Keep a Changelog]; this project follows
[Semantic Versioning].

[Keep a Changelog]: https://keepachangelog.com/en/1.1.0/
[Semantic Versioning]: https://semver.org/spec/v2.0.0.html

## [Unreleased]

### Changed

- Rewrite from scratch for x402 protocol version 2, starting the 1.0
  line on the `next` branch. The 0.22 tree is removed entirely; there is
  no backward compatibility with any 0.x API. The old code stays
  reachable at tag `v0.22.0`. Stage 0 of the rewrite adds `r402-core`
  (the sans-IO protocol core), `r402-testkit` (reference model, fakes,
  manual clock, ledger suite) and `r402-conformance` (vendored
  requirements, waivers, `reqcheck`, wire-vector replay). Stage 1a adds the
  runtime-agnostic facilitator, resource-server and buyer engines, the
  tower/reqwest HTTP transport adapters, the thin `r402` facade, upstream-e2e
  process registration with a local fake-mechanism smoke test, differential
  settlement testing and fuzzing of the HTTP/facilitator boundaries. Real EVM
  and SVM mechanisms remain later-stage lanes per `ARCHITECTURE.md`.
- Add settlement claimant keys so a confirmed payment delivers only to the
  claimant (or, keyless, to the call that stores its outcome); other callers
  receive `duplicate_settlement` with the transaction reference.
- Add `r402-ledger-sqlite`, a durable `SettlementLedger` on one SQLite file
  (WAL, `synchronous = FULL`, one `BEGIN IMMEDIATE` transaction per call,
  a writer thread behind a bounded queue), correct across restarts and
  across processes on one host; `Rejection::from_code` restores stored
  rejections; the testkit checks multi-process ledger histories for
  linearizability.

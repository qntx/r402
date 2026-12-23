# Changelog

All notable changes to `r402` are documented in this file.

The format is based on [Keep a Changelog]; this project follows
[Semantic Versioning].

[Keep a Changelog]: https://keepachangelog.com/en/1.1.0/
[Semantic Versioning]: https://semver.org/spec/v2.0.0.html

## [Unreleased]

### Added

- SVM `exact` Path 2 smart-wallet verification and settlement reconciliation:
  normalized CPI and confirmed-transaction evidence, address lookup-table
  resolution, smart-wallet policy and the `/supported` capability
  advertisement, simulation-based admission verification, and stateless
  post-settlement verification with the confirmed transaction's token-balance
  fallback.
- `eip2612GasSponsoring` for exact and upto EVM Permit2: buyers holding
  zero native gas can pay in one atomic facilitator transaction. The new
  `r402-extensions` crate (feature `eip2612-gas`) carries the extension's
  wire types, extraction, validation and canonical server declaration;
  client mechanisms gain `with_eip2612_gas_sponsoring(provider)` to sign
  an EIP-2612 permit to canonical Permit2 when the server declares the
  extension and the existing allowance is insufficient, overlaying it onto
  the echoed extensions. Facilitators probe the asset's `IERC20Permit`
  surface and piecewise-verify the permit signature before simulating the
  proxy's `settleWithPermit`, then settle through the same encoding in a
  single write-ahead transaction. `erc20ApprovalGasSponsoring` is not
  implemented or advertised; its payload key is ignored (ARCHITECTURE §6).

### Changed

- **Breaking:** prepare SVM chain access and policy for smart-wallet
  verification: `Provider::simulate` takes an inner-instruction flag,
  `Provider` requires `confirmed_transaction`, resolution-aware inspection
  takes the resolved account keys, and `Policy::max_compute_units` is
  `Option<u32>` with `None` meaning the implicit 400,000-compute-unit
  ceiling. Facilitator policy can carry `SmartWalletPolicy` and advertise
  the smart-wallet feature.
- **Breaking:** centralise randomness injection in
  `r402_core::entropy::{Entropy, OsEntropy}`, with `OsEntropy` behind the
  new `r402-core` `getrandom` feature. This replaces and removes
  `r402_evm::entropy::{Entropy, OsEntropy}`, `r402_server::Randomness`,
  `r402_http::runtime::SystemRandom` and `r402_wasm_example::WasmEntropy`;
  SVM clients and RPC configuration now take injected entropy, as does the
  server engine for claimant keys.
- **Breaking:** EVM `TxRequest` carries an optional `from` account for
  account-directed signing. `None` keeps the previous round-robin pool
  selection; `Some` binds the transaction to exactly that pooled account and
  its own nonce sequence.
- **Breaking:** `Settlement::prepare` returns `Prepare`, so mechanism
  implementations distinguish a signed transaction from a validated
  zero-charge settlement (`Prepare::NoCharge`).
- **Breaking:** `Settlement::observe` takes the recorded `Broadcast` and bound
  request. `Broadcast.context` carries first-admission facts. SQL ledger
  schema 3 rejects older files. SVM broadcasts stay reserved through
  expiry unless a finalized chain failure proves they cannot succeed.
- **Breaking:** SVM `Checked.inspection` becomes `evidence` with resolved
  `account_keys`. Inspection results expose compute units. `Simulation`
  loses `Copy` and requires `units_consumed` and `inner_instructions`.
  Update `KindExtra` literals with the wallet capability. Providers must
  report status slots, support rent quotes and supply verified history
  at the original commitment for static ALT and smart-wallet payments.
  SVM-083 returns `smart_wallet_alt_resolution_not_available`. Unknown
  wrappers containing the sponsor return UnknownInstruction when disabled.
- **Breaking:** `Authorized::settle` takes an optional settle amount for
  upto mechanisms instead of settling with no argument.
- **Breaking:** add the required synchronous `ClientMechanism::supports`
  predicate and let clients register several mechanisms per scheme. Each
  candidate uses the first supporting mechanism in registration order;
  unsupported entries are skipped before any budget reservation;
  `BuildError::Duplicate` is removed: registration order alone decides.
- Return a 402 response unpaid when the original request already carried
  `PAYMENT-SIGNATURE`, instead of paying the same request again.
- upto settlement refuses to send within six seconds of the authorization's
  expiry; `/verify` keeps the specification window.
- `main` is now the 1.0 development line (the former `next` branch); the
  0.22 line is archived at `archive/legacy-main` and unmaintained.
- `r402-evm` facilitators report `invalid_exact_evm_facilitator_insufficient_balance`
  (with the payer and no message) when a node certainly refuses the
  settlement transaction for insufficient native funds, for EIP-3009 and
  Permit2 alike, instead of `unexpected_settle_error`; the reservation and
  nonce are released, so a retry after re-funding settles.
- **Breaking:** verify only ledger-owned objects when opening `r402-ledger-sql` databases.
  Objects on other tables belong to the host or embedder and are left alone;
  consequently, a database holding unrelated tables at schema version 0 now
  gains the ledger tables instead of being refused as foreign. Extra indexes,
  triggers or same-named objects on the ledger tables are still refused.
- Rebroadcast identical signed EVM and Solana transactions to the next
  configured endpoint after uncertain send outcomes, while keeping
  definitive rejections terminal before uncertainty and never retrying a
  send on the same endpoint.
- Make `wasm32-unknown-unknown` a supported target for every workspace
  crate except `r402-ledger-sqlite`; workspace tokio/axum dependencies are
  featureless and each crate declares the runtime pieces it uses.
- Move `r402-http`'s remote facilitator onto injected `r402-transport`
  transport and sleeper implementations. `RemoteFacilitator::new` is now
  infallible; `with_client` and `RemoteError` are removed, and the facade
  `runtime` feature enables the new `r402-http/tokio` feature.
- Decode buyer receipts directly from the portable `PAYMENT-RESPONSE` wire
  header rather than reqwest response extensions, which reqwest does not
  expose on wasm32; `r402_http::receipt` now returns an owned
  `SettleResponse` and the `Receipt` extension type is removed. The buyer
  drops the first 402 response before payment construction and reports the
  practically unreachable payload-encoding failure as `PayError::Encode`.
- Split the mechanism RPC stacks onto `r402-transport`, a redacting
  one-exchange HTTP seam with an injected transport implementation. The
  EVM `rpc` feature is now independent of `facilitator`; neither mechanism
  has tokio or reqwest in its normal dependency graph.
- Extend `r402-wasm-example` into a publish-excluded wasm32 cdylib proof
  that links the client, server, facilitator and both mechanism engines,
  exercises the remote facilitator and seller layer over the transport
  seam, and keeps those engines reachable through exported entry points;
  its fetch transport and timeout sleeper pass the EVM and SVM RPC
  behaviour tests under Node.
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

- Split the SQLite ledger into `r402-ledger-sql` (the schema, stored row
  format, SQL statements and settlement transitions behind a synchronous
  connection seam, portable to wasm32) and `r402-ledger-sqlite` (the native
  rusqlite driver with unchanged `SqliteLedger` behaviour). The seam uses
  one statement per call, anonymous placeholders, closure transactions and
  text-encoded integer results so a Durable Object SQL host can run the
  identical state machine; `r402-testkit` now carries the shared
  ledger/memory equivalence property.
- **Breaking:** `r402-svm` `ExactSvmClient::new` refuses a
  `compute_unit_price` above 5,000,000 micro-lamports with the new
  `ConfigError::ComputeUnitPriceTooHigh`, the same ceiling facilitators
  enforce.

### Added

- EVM `upto` with the Permit2 and EIP-3009 asset-transfer methods in the
  authorization flow, across the client, resource-server and facilitator
  roles. The facilitator enforces the signed maximum while settling the
  server-chosen actual amount, supports validated zero charges without a
  transaction, honours inclusive Permit2 time bounds (exclusive
  `validBefore` for EIP-3009) with ledger retention through the final valid
  second, sends from the witness- or settler-bound facilitator account, and
  proves the settled amount from the canonical proxy's strict receipt shape:
  the parameterless `Settled()` plus exactly one payer-to-recipient
  `Transfer` for Permit2, the rich `Settled(token, from, payTo, nonce,
  amount, refund)` plus the exact three-leg `Transfer` multiset for
  EIP-3009. The EIP-3009 authorization nonce is the commitment over chain,
  asset, recipient, facilitator and salt that the canonical proxy requires.
  Gas-sponsoring extensions remain an explicit later-lane non-goal and are
  rejected rather than silently executed through a fallback.
- `AmountRule` and `ServerMechanism::amount_rule` for fixed versus upto
  settlement amounts, `SettleAmountError` for invalid server-provided settle
  amounts, the HTTP seller `SettleAmount` response extension, and
  `SettleResponse::no_charge` for validated zero charges.
- `Amount::is_zero` and `Amount::cmp_value` for the numeric meaning of the
  decimal-string amount form: zero in any leading-zero form, and the numeric
  ordering of values up to 78 digits. `Amount` still does not implement
  `Ord`/`PartialOrd`, because equality is on the string form.

### Fixed

- Align exact EVM Permit2 ledger retention with Permit2's inclusive deadline
  by keeping keys through `deadline + 1` (saturating) instead of expiring at
  the start of the final valid second. The double-settlement boundary is
  latent rather than reachable in the current exact facilitator because exact
  verification keeps the reference implementations' six-second propagation
  margin and rejects new preparations within that window.

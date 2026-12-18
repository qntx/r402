# Changelog

All notable changes to the `r402` workspace are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Breaking

- Workspace MSRV raised to **Rust 1.99**. `siwx` 0.8.1 is the highest
  declared `rust-version` in the locked normal/build dependency closure.
- SIWX migrates from `siwx` / `siwx-evm` / `siwx-svm` 0.6 to `siwx` 0.8.1
  (`evm` + `svm`). `EvmVerifier` is replaced by the re-exported
  `r402_extensions::siwx::Evm`, and `SiwxProof::verify_at` takes `&Evm`.
- Feature `siwx-eip1271` now enables `siwx/rpc` and r402-built alloy HTTP
  providers instead of siwx-evm `eip1271` + `eip6492`.
  `r402_extensions::siwx::evm_with_rpc_map` is the provider-construction API;
  it and `SiwxGate::with_evm_rpc_map` return `Result` and require an explicit
  `std::time::Duration` RPC timeout. There is no hidden default: callers own
  transport timeout policy, and siwx applies no transport timeout itself.
- EVM all-lowercase and all-uppercase addresses are accepted; mixed-case
  addresses must pass the EIP-55 checksum.
- Solana proofs without a statement now sign the SIWS layout
  (`address\n\nURI:`) rather than the EIP-4361 no-statement layout.
- ERC-6492 signatures without a configured provider now fail with
  `invalid_siwx_verifier_error` rather than `invalid_siwx_malformed_signature`.

## [0.22.0] — 2026-11-28

### Breaking

- `r402-near` NEAR crates 0.37 → 0.38 (`near-jsonrpc-client` 0.22 →
  0.23). The API shape is unchanged, but `near_crypto` /
  `near_primitives` types in the public surface are now the 0.38 line;
  downstream NEAR deps must move to 0.38 too.
- Direct `k256` / `p256` 0.14. `JwsPublicKey` now wraps 0.14
  `VerifyingKey` types. Alloy workspace pins are 2.4 / alloy-core 1.7.

### Security

- Cleared the rustls advisory set: `rustls` 0.23.43 → 0.23.46 and
  `rustls-webpki` 0.103.13 → 0.103.17 close RUSTSEC-2026-0285,
  RUSTSEC-2026-0346, RUSTSEC-2026-0348, RUSTSEC-2026-0349, and
  RUSTSEC-2026-0382; `url` 2.5.8 → 2.5.9 closes RUSTSEC-2026-0592.
  The near-* 0.38 bump relaxes `aws-lc-rs` to ^1.18 (resolved 1.19.0),
  which is what the rustls fixes require.
- `RUSTSEC-2026-0387` (`crypto-bigint`) stays ignored: patched only in
  >= 0.7.6 while `alloy-signer` still requires elliptic-curve 0.13
  (crypto-bigint 0.5) and `keetanetwork-crypto` 0.3.0 requires
  crypto-bigint ^0.6.1. No in-range upstream release exists.

### Changed

- Workspace dependencies: `rmcp` 3.2, `reqwest` 0.13.5, `serde_with`
  3.23, `sha2` 0.11. `data-encoding`, `num-bigint`, `num-traits`,
  `axum`, and `http-body-util` are workspace pins. rustfmt
  `style_edition = "2024"`.
- Solana stays on the 3.x client/tx line: `solana-client` 4.2.2's upper
  bounds (`pubkey <4.3`, `message <4.5`, `transaction <4.2`,
  `signature <3.5`) do not co-resolve with
  `solana-compute-budget-interface` 3.1. Stellar RPC stays on 27
  (`stellar-rpc-client` 28 is still rc). `bincode` stays 1. `dashmap`
  stays 6 (7 is rc). `num-bigint` stays 0.4 (`tonlib-core` 0.26).
- `r402-svm`: `spl-token-2022-interface` 3.1 → 4.0 (`solana-instruction`
  3.5.1 unifies its types with the 4.x line).
- Workspace version **0.22.0**. Path workspace deps use `version = "0.22"`.

### Documentation

- Top-level README is the QuantX project postcard; long-form content
  moves to `docs/` (`index.mdx` + `meta.json` stub, ingested via
  `ci-docs.yml`).

## [0.21.0] — 2026-09-05

### Breaking

- `r402-evm` `MetaTransaction` now has `value: U256`. `new()` and existing
  literals use `U256::ZERO`. `send_transaction` applies
  `TransactionRequest::with_value`.
- `Eip155ExactFacilitator` / `Eip155UptoFacilitator`
  `with_erc20_approval_gas_sponsoring` is gone. ERC-20 covering is always
  on. `supported()` lists `eip2612GasSponsoring` and
  `erc20ApprovalGasSponsoring`.
- `SchemePaymentRequiredContext` carries `network: &'a ChainId`.
  `new()` takes it. Enrich may add `extra` keys only on the matching
  `(scheme, network)` accept.

### Added

- `Eip155MetaTransactionProvider::send_raw_transaction` broadcasts a
  buyer-signed EIP-2718 envelope via `eth_sendRawTransaction` and waits
  for the receipt with the same confirmation count and
  `receipt_timeout_secs` as `send_transaction`. Does not consume a
  facilitator nonce.
- Permit2 ERC-20 covering (spec Option B): verify `eth_simulateV1` of
  optional native fund + unsigned approve + settle (`validation: false`,
  copied gas/fees, `calls[].status`). Missing method is
  `FacilitatorTransportKind::RpcMethodMissing` (HTTP 502). Settle
  funds native if needed (deficit cap 0.002 ETH), `send_raw` the
  buyer-signed approve, then `settle`. Per-payer+token mutex;
  allowance-first skip; pinned `fund_from`. Invalid ERC-20 envelope
  is 402 `erc20_approval_*`. Isolated `settle` eth_call is not the
  covering path.
- `X402Middleware::with_extension` and `X402Layer::with_extension`.
  402-build inserts `eip2612GasSponsoring` on every Permit2 accept;
  `erc20ApprovalGasSponsoring` only when `/supported.extensions` lists
  it. EIP-3009 accepts do not gain the keys.
- `Eip155Upto::price_tag` copies EIP-712 `name` / `version` (Base USDC
  `"USD Coin"` / `"2"`).

### Changed

- Workspace version **0.21.0**. Path workspace deps use `version = "0.21"`.

### Fixed

- Scheme 402 enrich is bound to the accept network. Two EVM nets in one
  402 no longer trip the mutation policy (HTTP 500).

### Documentation

- EVM Permit2 rustdoc and README lead with gasless
  `eip2612GasSponsoring` / `erc20ApprovalGasSponsoring` attach.
  `auto_approve` is spec Option A and runs only when no
  sponsoring extension was attached. `new(signer)` stays signer-only
  (no RPC). `.provider` needs `r402-evm` `client-provider`.

## [0.20.0] — 2026-09-04

### Breaking

- `ClientExtension::on_payment_required` and
  `PaymentClient::extension_headers` take the 402 response URL
  (`request_url: &str`).
- `SiwxExtension::new` is no longer `const fn` (default challenge
  statement).

### Added

- Feature `siwx-eip1271` on `r402-extensions` and `r402-http` enables
  siwx-evm `eip1271` + `eip6492`. `SiwxGate::with_evm_rpc_map` takes a
  server-configured chain-id → RPC URL map and optional timeout. Chains
  missing from the map stay EIP-191. RPC URLs are never read from proof
  JSON.
- `r402-http` `siwx` debug-logs parse denials, `invalid_siwx_*` codes,
  valid unpaid proofs, nonce replays, and grants. Optional `tracing`
  is enabled by `siwx`; there is no crate-level `telemetry` feature.

### Changed

- Workspace version **0.20.0**. Path workspace deps use `version = "0.20"`.
- README / rustdoc: `SettlementMode` is the after-handler settle scheduler
  for `paymentFlow = authorization`, not a fourth `paymentFlow`. Concurrent
  and Background overlap that settle with the handler; `upfront` / `escrow`
  reject them.
- Umbrella `r402` re-exports every chain crate and MCP behind features
  (`svm`, `near`, `xrpl`, `hedera`, `avm`, `aptos`, `keeta`, `tvm`,
  `stellar`, `concordium`, `mcp`, plus `tron` / `casper`). `full` is the
  production set. Default stays `["evm", "http"]`. 0.19 had dropped this
  facade to evm+http+concordium only.
- `crates/README.md` crate graph is a mermaid flowchart (solid = always,
  dashed = feature-gated).
- `siwx` / `siwx-evm` / `siwx-svm` are crates.io **0.6.1**. Git source
  `https://github.com/qntx/siwx` is gone. `deny.toml` `allow-git` is empty.
- SIWX signing string is `Verifier::format_message` (siwx 0.6). The
  handwritten CAIP-122 renderer is gone. No-statement messages use
  EIP-4361 `address\\n\\n\\nURI:`. Timestamp originals are preserved.
- SIWX proof `type` must match `chainId` prefix (`eip155` ⇔ `eip191`,
  `solana` ⇔ `ed25519`). `version` other than `"1"` is
  `SiwxProofError::InvalidField` at parse and `invalid_siwx_signature`
  on hand-built structs. `eip155:0` and leading-zero chain ids
  (`eip155:01`) are `invalid_siwx_chain_id`. Optional `signatureScheme`
  is echoed.
- `SiwxProof::verify_at` takes `&EvmVerifier`. `SiwxGate` stores the
  verifier and calls `verify_at`; `verify` remains an EOA helper.
- SIWX 402 challenges include `statement` `"Sign in to access this
  resource"` (`DEFAULT_STATEMENT`).
- Workspace `Cargo.lock` refreshed (`cargo update`).

### Fixed

- Path members in `[workspace.dependencies]` carry `version = "0.20"`
  so `cargo publish` can rewrite them to crates.io. Tag `v0.19.1`
  uploaded only `r402-protocol`; `r402-client` died on a missing version.
  Do not yank `r402-protocol 0.19.1`. 0.20.0 is the first complete graph.
- SIWX client origin bind uses the 402 response URL after redirects, not
  `PaymentRequired.resource.url`.

## [0.19.1] — 2026-09-04

### Fixed

- `r402-svm` lib tests compile under default features. `hex` was only
  on the `client` feature; `voucher_message_matches_cross_language_golden`
  used it unconditionally. `cargo test --workspace` (publish.yml Test, no
  `--all-features`) failed compiling `r402-svm`. crates.io never received
  0.19.0. GitHub tag `v0.19.0` is unchanged.
- EVM HTTP RPC client is HTTP/1.1-only and ignores env/system proxies.
  Workspace unification enables `reqwest/{http2,system-proxy}` via other
  crates; HTTP/2 or a macOS system proxy against loopback JSON-RPC
  (wiremock) mapped to `rpc_read_failed` / bad signatures.
  `Eip155ChainProviderError::HttpClient` added.

## [0.19.0] — 2026-09-04

### Breaking

- Workspace version **0.19.0**. GitHub `0.18.0` at `6363c18` was never
  tagged; crates.io remains 0.17.1 until this 0.19 publish.
- `BuildError` expanded (`MissingScheme`, `PaymentFlow`, `Mode`,
  `EmptyPriceTags`, `MissingSettleOnCancel`); no longer `Copy`.
- `X402Layer::with_price_tag` and `with_settlement_mode` return
  `Result`. Static `with_siwx` / `with_auth_only` return `Result`.
- Empty static price tags fail unless `with_auth_only` was already set.
- `SchemeNetworkServer::settles_on_cancel` /
  `validate_facilitator_support` (defaulted).
- `FacilitatorClient::try_new` enables `SupportedCache` (10 min).
  `without_supported_cache` still disables it.
- Empty `/supported.kinds` is `KindMissing` (HTTP 500 / MCP construct),
  not 502.
- `GateError::FacilitatorSupport`.
- `PaymentWrapperConfigError::{SupportedTransport, FacilitatorSupport}`.
  `PaymentWrapper::try_new` fetches `/supported`.

### Added

- `SECURITY.md` — private disclosure via GitHub security advisories for
  `qntx/r402`.
- Explicit `cargo deny check` job in `.github/workflows/ci.yml`.
- `deny.toml` exception: `nacl` may use `LGPL-3.0-or-later` (`tonlib-core`).
- `r402-concordium` in `.github/workflows/publish.yml` (official
  `@x402/concordium` 2.24.0).
- `BuilderCodeClient` implements `ClientExtension`. Register with
  `PaymentClient::with_extension` / `X402Client::with_extension`. Feature
  `ext-builder-code` depends on `r402-client`. Enrich merges payload `s[]`
  and copies advertised `builder-code.a` when payload `a` is absent. Never
  invents `a` when undeclared. Never overwrites existing payload `a`.
- `validate_accepts_against_supported` for this accept list.
- EVM `batch-settlement` advertised `receiverAuthorizer` and SVM `upto`
  advertised `feePayer` `validate_facilitator_support`.

### Changed

- **`r402-algorand` crate** — renamed to **`r402-avm`**. Types `AlgorandExact` /
  `ExactAvmPayload` and CAIP-2 `algorand:` are unchanged. crates.io first
  publish is `r402-avm` 0.19.0; last `r402-algorand` remains 0.17.1 (not yanked).
  No alias crate. No umbrella `avm` feature.
- **`r402-solana` crate** — renamed to **`r402-svm`**. Types `SolanaExact` /
  `UptoSvmScheme` and CAIP-2 `solana:` are unchanged. crates.io resumes
  `r402-svm` at 0.19.0; last `r402-solana` remains 0.17.1 (not yanked).
  No alias crate. No umbrella `svm` feature.
- Product README restored for 0.19 (unpublished 0.18 crate split, shipping
  as 0.19). Install/API stay `features = ["evm","http"]`, three-arg
  `price_tag`, required `with_base_url`. Concordium is listed; Tron is
  experimental; Casper is extra — neither is an x402 protocol mechanism.
- Module roots are `foo.rs` XOR `foo/mod.rs`. `scripts/check-layout.sh`
  fails on dual roots and on leftover `r402-solana` / `r402-algorand` in
  product paths.
- `r402-evm` and `r402-tron` import `r402_protocol::payment` directly
  (no `use r402_protocol::payment as wire`).
- `r402-casper` crate description and README: extra Casper chain support
  (not an x402 protocol mechanism). `R402_CASPER_FACILITATOR_URL` unchanged.
- `ResourceServer` records `r402_facilitator_verify_total` /
  `r402_facilitator_settle_total` and the matching duration histograms on
  the inner facilitator call when the `metrics` feature is enabled. The
  default HTTP/MCP path emits without wrapping in `HookedFacilitator`.

### Removed

- Tracked `docs/` construction notes. `.gitignore` ignores `docs/`.

### Security

- Reject external `$ref`/`$id` in untrusted extension schemas
  (`r402_protocol::schema_has_external_ref`). Same-document `#` fragments
  only. Discovery fails the page (`BazaarDiscoveryError::ExternalSchemaRef`);
  verify returns `VerificationError::InvalidFormat` (`invalid_payload`).

## [0.17.1] — 2026-08-20

### Fixed

- crates.io publish is idempotent: skip a crate version already on the
  registry, retry HTTP 429 until the `try again after` timestamp. Completes
  the 0.17 set that 0.17.0 did not finish under the new-crate rate limit
  (`r402-tvm`, `r402-stellar`, `r402-http`, `r402-mcp`, umbrella `r402`).
  First versions of `r402-tvm` and `r402-stellar` are 0.17.1. Do not yank
  0.17.0.

## [0.17.0] — 2026-08-20

### Security

- **TVM**: Highload batcher no longer `abort()`s an in-flight flush. Size vs idle
  wait uses a per-network worker (`Weak<Inner>`, fixed deadline, notify does not
  flush). Callers cannot observe `batcher dropped` after `SettlementCache::reserve`.
- **Keeta**: settle serializes per payer account (not fee-payer). Adds reserve-only
  `SettlementCache` keyed by block hash. Same-account concurrent settles cannot
  fork the DAG.
- **Algorand**: payment `axfer` rejects `aclose` / `asnd` / `rekey` / `close`.
  Exact groups are payment-only or payment + unsigned facilitator 0-amount self-pay.
- **Aptos**: gas caps apply when the transaction is sponsored; missing
  `extra.feePayer` on a sponsored txn is rejected. Expiration is bounded by
  `maxTimeoutSeconds`.
- **Hedera**: `AliasPolicy::Allow` still requires a well-formed alias
  (`HederaAddress` / entity id / `AccountId`), not an arbitrary string.
- **XRPL**: settlement cache is capacity-bounded (fail-closed at 10_000). IOU
  amounts compare with `Decimal::from_str_exact`.

### Fixed

- CI and publish workflows install `protobuf-compiler` (`hedera-proto` build)
  and publish the eight chain-parity crates before `r402-http` / `r402-mcp` /
  umbrella `r402`.

### Added

- **`r402-near`** — NEAR `exact` E2E: NEP-366 `SignedDelegate` client, server
  `price_tag` (`USDC::near()` / `USDC::near_testnet()`, `enricher: None`),
  in-process facilitator with the official TS `invalidReason` table and
  `SettlementCache` (120s, keyed by the base64 delegate). Umbrella feature
  `near` is optional and is included in `full`.
- **`r402-solana`**: `solana-testnet` (`solana:4uhcVJyU9pJkvQyS88uRDiswHXSCkY3z`); `SolanaTokenDeployment.token_program` (legacy SPL Token vs Token-2022); default mints for USDT, USDG, PYUSD, and CASH. Testnet USDC uses the Circle devnet mint.
- **`r402-xrpl`** — XRPL `exact` E2E: payer-signed `Payment` blob, server
  `price_tag` (`XRP::mainnet()` / `RLUSD::mainnet()` / `RLUSD::testnet()`,
  `areFeesSponsored: false`), in-process facilitator with sequence/ticket
  checks, simulation, `tesSUCCESS` settle, and `SettlementCache` keyed by
  transaction hash (TTL floor 120s). `getSigners` is empty. Umbrella
  feature `xrpl` is optional and is included in `full`.
- **`r402-hedera`** — Hedera `exact` E2E: payer-signed `TransferTransaction`
  (HBAR `0.0.0` / HTS USDC), server `price_tag` (`USDC::hedera()` /
  `USDC::hedera_testnet()`, `feePayer` enricher), in-process facilitator
  with `aliasPolicy` config (default `reject`) and `SettlementCache` keyed
  by the base64 transaction. Umbrella feature `hedera` is optional and is
  included in `full`.
- **`r402-algorand`** — Algorand `exact` E2E: algod REST + canonical msgpack
  client (optional 0-amount fee-payer txn + ASA transfer), server
  `price_tag` (`USDC::algorand()` / `USDC::algorand_testnet()`, `feePayer`
  enricher), in-process facilitator (simulate, broadcast, confirmation,
  `SettlementCache` keyed by the payment group). Umbrella feature
  `algorand` is optional and is included in `full`.
- **`r402-keeta`** — Keeta `exact` E2E: `UserClient::init_builder` /
  `send` / `send_external` / `build` client, server `price_tag`
  (`USDC::keeta()` / `USDC::keeta_testnet()`, `enricher: None`),
  `Block::try_from` verify, per-fee-payer `mpsc` settle with
  `TransmitOptions::with_fee_signer`. Umbrella feature `keeta` is optional
  and is included in `full`.
- **`r402-tvm`** — TON `exact` E2E: W5R1 client settlement BoC, server
  `price_tag` (`USDT::tvm()` / `USDT::tvm_testnet()`, `areFeesSponsored: true`),
  Highload V3 facilitator batcher (1s / 100 / max 185) and `SettlementCache`
  reserve-only (120s, keyed by settlement BoC hash). Umbrella feature `tvm`
  is optional and is included in `full`. CAIP-2 `tvm:-239` / `tvm:-3`
  round-trip through `ChainId`.
- **`r402-stellar`** — Stellar `exact` E2E: client signs Soroban auth
  entries only (`stellar-rpc-client` 27 / `stellar-xdr` 27), server
  `price_tag` (`USDC::stellar()` / `USDC::stellar_testnet()`,
  `areFeesSponsored: true` only), in-process facilitator rebuilds the
  transaction as source / optional fee bump, simulates, and submits.
  Pubnet requires an operator RPC URL. Umbrella feature `stellar` is
  optional and is included in `full`.
- **`r402-aptos`** — Aptos `exact` E2E: `aptos-sdk` 0.6.0 sponsored
  `primary_fungible_store::transfer`, TS JSON-of-bytes payload encoding,
  server `price_tag` (`USDC::aptos()` / `USDC::aptos_testnet()`, `feePayer`
  enricher), in-process facilitator with gas caps `500_000` / `1000` and
  `SettlementCache` keyed by the base64 payload. Umbrella feature `aptos`
  is optional and is included in `full`.

### Changed

- **MSRV raised to 1.95.** Required by `aptos-sdk` 0.6.0 (unlocks `stellar-rpc-client` 27).
- Catalog order is `evm, solana, tron, casper, near, xrpl, hedera, algorand, aptos, keeta, tvm, stellar`.
- NEAR / TVM / Stellar settlement cache stays the 120s spec floor; replay after TTL
  is closed by on-chain nonce / seqno / `validUntil`. XRPL keeps landable-window TTL.

### Removed

- Public `*_enricher_v2` names. Use `solana_fee_payer_enricher`,
  `hedera_fee_payer_enricher`, `algorand_fee_payer_enricher`,
  `aptos_fee_payer_enricher`, `xrpl_fee_enricher`, `casper_fee_payer_enricher`.
- Empty cargo features `exact` / `upto` on `r402-evm`, `exact` on `r402-solana`
  and `r402-casper`.
- Unused `v2::{VerifyRequest, SettleRequest}` aliases on the new chain crates.
- `use r402_core::wire as proto_v2` import alias.

## [0.16.0] — 2026-08-19

### Security

- **auth-capture**: off-chain verify rejects signatures whose length is not 65 bytes
  (remaining fail-open after #67). `/verify` is the access gate; non-EOA blobs
  were accepted with no recover. Official EIP-6492 envelopes now fail closed
  (they were previously accepted without recover).

### Removed

- **`r402-svm` crate** — renamed to **`r402-solana`**. Umbrella feature
  `svm` is `solana`; `r402::svm` is `r402::solana`. crates.io stops
  publishing `r402-svm`.
- **`r402_evm::exact::{PERMIT2_ADDRESS, VALIDATOR_ADDRESS, AssetTransferMethod, Permit2TokenPermissions, X402_UPTO_PERMIT2_PROXY}`**
  and **`exact::client::{SignerLike, Permit2Approver}`** —
  shared primitives live at crate root (`SignerLike`, `Permit2Approver`,
  `PERMIT2_ADDRESS`, `AssetTransferMethod`, `VALIDATOR_ADDRESS`,
  `StructuredSignatureFormatError`). The upto Permit2 proxy is only
  `upto::X402_UPTO_PERMIT2_PROXY`. `exact/client/` is `exact/client.rs`.
- **`r402_core::payment`** — unused `Payment<S>` typestate deleted.
  `SettlementOverrides` and amount-resolution helpers live on `wire` /
  crate root.
- **`r402_core::scheme::SchemeServer`** — unused sealed server trait
  deleted. Scheme sealing is `SchemeId` + `SchemeClient`.
- **`r402_http::client/` directory** — client is `src/client.rs`.
- **`r402_http::server::NoopPaygateHooks`** — use `()`; `PaygateHooks`
  is implemented for `()`.
- **`r402_http::server::X402LayerBuilder`** — the Tower `Layer` type is
  `X402Layer`.
- **`r402_mcp::constants`** — MCP wire constants live on the crate root.
- **`PAYGATE_REQUEST_TOTAL`** — unused metrics counter deleted.
- **`r402_http::server::{cors, status, layer}`** — CORS/status helpers live
  on `server` / `paygate`; Tower adapter is `server::middleware`. HTTP
  `VerificationError` is gone; variants sit on `PaygateError`.
- **`r402_evm::exact::facilitator::Eip155ExactError`** — use
  `r402_evm::Eip155ExactError`.
- **`r402_mcp::ClientHooks`** — renamed to `McpClientHooks`.
- **`r402_core` module paths** `error_reason`, `hooks`, `settlement_override`,
  and `scheme::sealed`. Types live at crate root and in `error`, `facilitator`,
  `wire`, and `scheme` respectively (`ErrorReason`, `HookedFacilitator`,
  `SettlementOverrides`, `scheme::Sealed`). Extension modules
  `eip2612_gas_sponsoring` / `erc20_approval_gas_sponsoring` are
  `extensions::eip2612` / `extensions::erc20_approval`.
- **`r402_svm::settlement_cache`** — compatibility re-export of
  `r402_core::cache`. Import `SettlementCache` / `Duplicate` (and
  `DEFAULT_SETTLEMENT_TTL` / `DEFAULT_SETTLEMENT_CAPACITY`) from
  `r402_core::cache`.
- **`r402_evm::exact::facilitator::VALIDATOR_ADDRESS`** — import
  `r402_evm::VALIDATOR_ADDRESS`.
- **`X402Middleware::new`** — panicking constructor. Use
  `X402Middleware::try_new`, which returns `FacilitatorClientError`
  on an invalid facilitator URL.
- **`r402_http::client` re-exports** of `r402_core` hook / `PaymentClient`
  types. Implement `r402_core::ClientHooks` and construct
  `r402_core::PaymentClient` from core.

### Changed

- **Vendor tree** — gitignore `3rdparty/` is `vendor/`.
- **`deny.toml`** — replaced the cargo-deny template dump with the
  workspace license / advisory / source policy.

- **Dependencies** — `http` 1.5, `sha3` 0.12, alloy stack 2.1 /
  `alloy-primitives`/`alloy-sol-types` 1.6, `rmcp` 3.1.3,
  `spl-token-2022-interface` 3.1. Solana `client` / `transaction` /
  `message` / `account` stay on 3.x: 4.2 wants `solana-pubkey` 4.2 while
  `solana-compute-budget-interface` 3.1 (latest) requires 4.3, and the 4.5
  message crate pulls a second `wincode` major.
- **`X402Middleware::try_new` / `TryFrom<&str>` / `TryFrom<String>`**
  now return `FacilitatorClientError` instead of
  `Box<dyn std::error::Error>`.
- **`Eip155ChainProvider::rpc_client`** returns `Result` when no HTTP(S)
  endpoint remains after filtering, instead of panicking.

### Settle pipeline hardening (SettlementMode **unchanged**)

- **Three settlement modes kept**: Sequential / Concurrent / Background
  (verify-then-settle timing as originally designed; Concurrent and Background
  still start settlement before or alongside the handler for stream/latency use).
- **`ResourceServer::settle_payment(..., overrides)`** — amount overrides
  (atomic / `%` / `$`) apply before settle hooks on the Sequential path.
- **`isValid: false`** runs `on_verify_failure` recovery (Go security semantics).
- **`SettleResponse` success may use empty `transaction`** (batch-settlement vouchers).
- **batch-settlement**: reject deposit on request path; EOA 65-byte voucher sigs
  only; atomic `MemoryChannelStore::try_charge`.
- **auth-capture**: reject settled txs with `receipt.status() == false`.
- **MCP** `StillRequired` carries corrective challenge + `recovery_requested`.

### Transport parity fixes (SkipHandler body + Settlement-Overrides)

- **`SkipHandlerDirective` body** — HTTP Paygate (sequential / concurrent /
  background) and MCP `PaymentWrapper` now write the directive `body` /
  `content_type` (default `application/json`, body `null` when unset), matching
  foundation Go Gin middleware instead of returning an empty 200 / empty tool
  result.
- **`Settlement-Overrides`** — official HTTP header + amount formats (atomic,
  `"50%"`, `"$0.05"`) via `r402_core::resolve_settlement_override_amount` and
  `r402_http::set_settlement_overrides`. Sequential settle resolves and strips
  the header; `UptoActualAmount` remains as in-process atomic precedence.
  Concurrent rejects partial overrides (use Sequential); background strips the
  billing header and settles the signed max.

### Resource server lifecycle (official X402ResourceServer V2 parity)

- **`ResourceServerHooks`** in `r402-core` — transport-agnostic server lifecycle:
  `before_verify` / `after_verify` / `on_verify_failure`,
  `before_settle` / `after_settle` / `on_settle_failure`,
  **`on_verified_payment_canceled`** (`handler_threw` | `handler_failed` |
  `after_verify_aborted`).
- **`BeforeOpDecision`** — `Continue` | `Abort` | `Skip { result }` (local
  short-circuit, for batch-settlement vouchers later).
- **`AfterVerifyDecision`** — `Continue` | `Abort` | **`SkipHandler`**
  (inline settle without resource handler).
- **`VerifyPaymentOutcome`** — verify path returns response + optional
  `skip_handler` directive.
- **`CancellationGuard`** — fires cancel hooks at most once per payment.
- **`r402-http` `Paygate`** — holds `ResourceServer` (not a bare facilitator);
  sequential/concurrent/background paths dispatch cancel on handler failure;
  `PaygateBuilder::with_resource_hook` registers server hooks.
- **`r402-mcp` `PaymentWrapper`** — cancel on tool error / before-execution
  abort; honors `SkipHandler`.

### Facilitator multi-scheme + docs polish

- **Facilitator** registers EVM `exact` / `upto` / `auth-capture` /
  `batch-settlement` (and Solana `exact`) by scheme id; auto-`[[schemes]]`
  generates the full EVM set when omitted.
- **Tron docs**: networks are mainnet + Nile only (Shasta claim removed).
- **HTTP/MCP READMEs**: aligned with `PaymentClient` / `ResourceServer` surface.

### EVM `batch-settlement` scheme

- **`r402-evm::batch_settlement`** — capital-backed channel micropayments:
  - CREATE2 addresses: settlement contract + ERC-3009 / Permit2 deposit collectors
  - Wire: `ChannelConfig`, deposit / voucher / refund payloads, `BatchSettlementExtra`
  - EIP-712 `compute_channel_id` + cumulative `sign_voucher` / EOA verify
  - Pluggable [`ChannelStore`] + [`MemoryChannelStore`] (monotonic charge accounting)
  - Client: `Eip155BatchSettlementClient` / `sign_voucher_payload`
  - Server: `Eip155BatchSettlement::price_tag`
  - Facilitator: off-chain verify + settle updates charged totals (`SchemeBuilder`)
  - On-chain claim/sweep left to operators (store is the request-path contract)

### EVM `auth-capture` scheme

- **`r402-evm::auth_capture`** — full client / server / facilitator path for
  Base commerce-payments escrow:
  - Canonical addresses: escrow + EIP-3009 / Permit2 collectors
  - Wire: `AuthCaptureExtra`, EIP-3009 + Permit2 payloads, `salt`
  - Payer-agnostic `PaymentInfo` nonce derivation (spec formula)
  - Client: `sign_auth_capture` / `Eip155AuthCaptureClient` (`SchemeClient`)
  - Server: `Eip155AuthCapture::price_tag` (+ deployment helper)
  - Facilitator: off-chain verify + on-chain `authorize` / `charge`
  - Marker: `Eip155AuthCapture` + `SchemeBuilder` registration

### First-party extensions (official wire)

- **`payment-identifier`** — **breaking** advertise `info.required: bool` +
  official schema (`required` / `id`); removed non-spec
  `idempotency` / `maxAgeSeconds` from wire. Local TTL dedup remains config-only.
  `validate_payload_entry` / `validate_id_format` (16–128, alnum/`-`/`_`).
- **`ext-eip2612`** — core server advertise helper for `eip2612GasSponsoring`.
- **`ext-erc20-approval`** — core server advertise helper for
  `erc20ApprovalGasSponsoring`.
- **`r402-evm` EIP-2612 wire** — shared crate-root module for exact+upto;
  official fields `amount` / `nonce` / `version` (removed legacy `value`);
  `sign_eip2612_permit` re-exported at crate root for both schemes.
- **`r402-evm` ERC-20 approval wire** — `Erc20ApprovalGasSponsoringInfo`
  (`signedTransaction`, etc.).

### Client orchestration (official x402Client V2 parity)

- **`PaymentClient`** in `r402-core` — scheme register / selector / policies /
  lifecycle hooks (V2-only; no V1 path).
- **`ClientHooks`** — `before_payment_creation`, `after_payment_creation`,
  `on_payment_creation_failure`, **`on_payment_response`** (corrective
  recovery signal).
- **`CreatedPayment` / `PaymentResponseContext`** — transport-agnostic signed
  payload + settle / corrective-402 context.
- **`r402-http::X402Client`** — thin adapter over `PaymentClient`; dispatches
  `on_payment_response` after paid retry and performs **one** corrective
  recovery retry when hooks set `recovered`.
- **`r402-mcp`** — `ClientHooks::on_payment_response` +
  `PaidToolCallResult::recovery_requested` (caller-driven; no auto tool retry).

### Facilitator consumer

- External `facilitator` crate path-depends on local r402 0.15; uses
  `DynFacilitator` + `wire::*` (no `proto` module); alloy 2.x aligned.

## [0.15.0] — 2026-08-08

### Production alignment (ex-chain-breadth program)

- **Scheme markers** — `BatchSettlementScheme` (`"batch-settlement"`) and
  `AuthCaptureScheme` (`"auth-capture"`) sealed markers in `r402-core`
  (unblocks EVM scheme crates).
- **`find_matching_requirements`** — Go `FindMatchingRequirements` semantics
  in `r402-core` (scheme/network/amount/asset/payTo; ignore maxTimeout/extra).
- **SVM Path 2 foundation** — opt-in
  `SolanaExactFacilitatorConfig::enable_smart_wallet_verification` (default
  `false`, matches TS). Path 1 layout failures fall through to outcome-based
  TransferChecked matching (`smart_wallet` module). CPI inner-instruction
  plumbing through the provider remains follow-up for CPI-only wallets.
- **`r402-mcp` rewrite on official `rmcp` 3.x** (breaking):
  - Constants match Go/TS (`MCP_PAYMENT_REQUIRED_CODE = 402` i32).
  - Encode layer implements transport `mcp.md` dual structuredContent+text.
  - `PaymentWrapper` ports Go `server.go` control flow on `rmcp` types.
  - `X402McpClient` + `McpToolCaller` / `PaymentSigner` (Go `MCPCaller` shape).
  - Removed the prior JSON/`Value` shell API.

### Protocol alignment (x402 foundation / Go / TS)

- **`r402-svm` exact amount rule** now matches `scheme_exact_svm.md` §1.4
  and the official Go/TS facilitators: on-chain `TransferChecked` amount
  must be **`>=` required** (overpayment allowed for wallet fee-rounding).
  Underpayment still fails with `VerificationError::InvalidPaymentAmount`.
  **Breaking** relative to the previous strict-equality behaviour.
- **`SolanaExactFacilitator::settle`** reports the **actual** on-chain
  transfer amount in `SettleResponse.amount` (not the requirements floor).
- **`AssetTransferMethod`** rejects unknown wire values (including
  `erc7710`) with an explicit unsupported-method error. ERC-7710 settle
  is not implemented (spec-only; not present in foundation Go/TS packages).
- **`r402-http` Paygate** exposes `Payment-Response` via
  `Access-Control-Expose-Headers` on sequential and concurrent **success**
  paths (error paths already did).

### Documentation honesty

- Removed dead `../audit/` links from crate READMEs (no audit tree in-repo).
- Clarified EVM network table as default stablecoin deployments (not all USDC).
- Crate catalog: `r402-mcp` documented as production V2 transport on `rmcp`
  (no longer a placeholder).

Comprehensive audit pass against `3rdparty/x402/specs/`. **31 P1/P2
findings** addressed plus four new regression-test suites. The release
is fully wire- and behaviour-compatible with the v2 spec; the breaking
changes below are API ergonomics (sealed wire types, builder APIs)
rather than protocol semantics.

### Breaking changes

- **`#[non_exhaustive]` on every public wire envelope** (F-115).
  `PaymentRequired`, `PaymentRequirements<…>`, `PaymentPayload<…>`,
  `ResourceInfo`, `SupportedPaymentKind`, `SupportedResponse`,
  `Extensions::ExtensionEntry`, plus the hook / extension contexts
  (`HookVerifyContext`, `HookSettleContext`, `AdvertiseContext`,
  `VerifyContext`, `SettleContext`) are sealed against direct struct
  literals. Construct via the new builder APIs (`new(...)`, fluent
  `with_*` setters) so server / facilitator code stays source-compatible
  when the spec gains new optional fields.
- **`SettleResponse::Failure.transaction` always serialises** (F-002).
  The wire format now emits `"transaction": ""` on every failure
  response, matching spec §5.3.2 and the Go / TS reference SDKs.
  Consumers that previously treated absence of `transaction` as a
  failure marker must now check `success: false` instead.
- **`SettlementCache` moved to `r402-core::cache`** (F-101). The
  former SVM-specific cache is replaced by a chain-agnostic
  `SettlementCache<TKey>` reused by EVM `exact` / `upto` facilitators
  and the SVM `exact` facilitator. The SVM type alias is preserved
  during the deprecation window via a re-export.

### Added

- **`r402-casper` chain crate** — Casper Network support for the x402
  `exact` scheme (layout aligned with other chain crates; **settlement
  is remote** via a Casper facilitator, not an in-process RPC stack):
  - Networks `casper:casper` (mainnet) and `casper:casper-test`
    (testnet) with CAIP-2 chain IDs, plus a built-in wCSPR CEP-18
    deployment table and the `WCSPR` accessor.
  - Local preflight + facilitator client (`verify` / `settle` /
    `supported`) targeting `https://x402-facilitator.cspr.cloud`,
    overridable through `R402_CASPER_FACILITATOR_URL`.
  - 9-decimal mote arithmetic is exact integer math — sub-mote
    precision returns a typed `MotesParseError` rather than silently
    truncating.

- **`BackgroundSettlementTracker`** (F-101 / F-102, `r402-http`). RAII
  in-flight counter + `tokio::sync::Notify` for graceful shutdown of
  background settlement tasks.
  - `Paygate::settlement_tracker()` exposes the tracker; operators call
    `BackgroundSettlementTracker::wait_for_drain(timeout)` from their
    shutdown handler to await pending settlements with a deadline.
  - `PaygateBuilder::with_settlement_tracker` wires it in.
  - Lock-free steady state — single `AtomicUsize` + cloneable `Arc`
    inner for sharing across multiple paygates.
- **Metrics facade** (F-100, `r402-core::metrics`, opt-in `metrics`
  feature). Stable Prometheus-/StatsD-/OpenTelemetry-compatible metric
  names: `r402_facilitator_verify_total`,
  `r402_facilitator_settle_total`,
  `r402_facilitator_verify_duration_seconds`,
  `r402_facilitator_settle_duration_seconds`,
  `r402_settlement_cache_reserve_total`,
  `r402_paygate_request_total`,
  `r402_paygate_background_settle_total`. Cardinality is strictly
  controlled — labels never carry addresses, signatures, or payment
  IDs. Backend choice is the operator's; macros expand to no-ops when
  no recorder is installed.
- **Hot-path instrumentation**.
  `SettlementCache::reserve` emits `r402_settlement_cache_reserve_total`
  with `outcome=inserted|duplicate`; the background settlement
  supervisor emits `r402_paygate_background_settle_total` with
  `result=ok|error|panic|cancelled`.
- **Supervised background settlement** (F-103, `r402-http`). Background
  spawn is wrapped in a supervisor that catches panics, downgrades
  `JoinError::is_cancelled()` to a `tracing::warn!`, and logs full
  context (resource, payer, scheme, network) on failure. No more silent
  task drops on shutdown races.
- **cargo-hack feature-matrix CI** (F-117,
  `.github/workflows/feature-matrix.yml`). Runs
  `cargo hack check --workspace --feature-powerset --depth 2` on every
  push / PR plus a Monday 09:00 UTC schedule, catching upstream feature
  drift.
- **Property-based wire round-trip suite** (F-123,
  `r402-core/tests/wire_proptest.rs`). 10 proptest groups @ 256 cases
  each (≈ 2 560 generated inputs) cover `ResourceInfo`,
  `SupportedPaymentKind`, `SupportedResponse`, `Extensions`,
  `PaymentRequirements`, `PaymentRequired`, `VerifyResponse`,
  `SettleResponse`, and `ErrorReason` (including the `Custom(..)`
  catch-all and totality of `from_wire`).
- **Public-API integration tests** (F-122,
  `r402-core/tests/public_api.rs`, 5 tests). Compiled as a separate
  binary, links r402-core through `pub` only, locks down the F-001 /
  F-002 / wildcard signer behaviours.
- **Spec-fixture cross-SDK suite** (F-121,
  `r402-core/tests/fixtures/spec_v2/` + `tests/spec_fixtures.rs`,
  8 tests). Seven verbatim JSON examples lifted from
  `3rdparty/x402/specs/x402-specification-v2.md` round-trip through
  every wire type. A directory-completeness sanity test fails the build
  if a fixture is added without a matching deserialisation test.

### Fixed

- **`r402-casper` local preflight hardening** (post-merge):
  - `paymentPayload.accepted` must match `paymentRequirements` on
    scheme / network / amount / asset / payTo (EVM/SVM parity).
  - `publicKey` is bound to `authorization.from` via Casper account-hash
    derivation (`blake2b-256(name || 0x00 || key)`); signature algorithm
    tag must match the public-key tag.
  - Validity window uses strict `validAfter < now < validBefore` and
    requires remaining time ≥ `maxTimeoutSeconds` (floor
    `MIN_SETTLEMENT_WINDOW_SECS`).
  - `CasperFacilitatorConfig.timeout` is forwarded to
    `FacilitatorTransport` on every request.
  - Optional `http-client` feature provides `ReqwestTransport` plus
    `CasperExactFacilitator::hosted_http` / `from_env_http`.
  - `CasperExactClient` implements `SchemeClient` for `X402Client`
    registration; CEP-3009 EIP-712 digests follow casper-eip-712 domain
    fields (`name`, `version`, `chain_name`, `contract_package_hash`).
  - `Motes::FromStr` parses base-unit integers (wire form), matching
    `Deserialize` / EVM `TokenAmount` — use `from_cspr_str` for decimals.

- **Docs / facade: surface all chains.** Root README and umbrella
  `r402` document EVM, SVM, Tron, and Casper (crate table, support
  matrix, feature flags). `r402-core` / `r402-mcp` listed. Umbrella
  feature `tron` + crate READMEs for `r402-tron` and `r402-casper`.

- **Scheme markers decode from owned JSON** (`r402-core`).
  `ExactScheme` / `UptoScheme` implemented `Deserialize` via
  `<&str>::deserialize`, which `serde_json::from_value` cannot satisfy.
  This broke `TypedVerifyRequest::from_verify` for every chain crate
  with `invalid type: string "exact", expected a borrowed string`.
  The markers now decode through `Cow<'de, str>`, so both borrowed and
  owned inputs work; covered by a `markers_decode_from_owned_value`
  regression test.
- **F-001** wire envelopes reject typo'd top-level fields
  (`deny_unknown_fields`).
- **F-002** `SettleResponse::Failure` always serialises
  `transaction: ""`.
- **F-003** scheme / network / amount fields use `CompactString`
  instead of `String` (no extra heap allocation for the inline
  case).
- **F-004** `ErrorReason::from_wire` is total — any input maps to
  either a canonical variant or `Custom(...)`.
- **F-016 / F-019 / F-025 / F-028 / F-030 / F-037** — scheme-level
  fixes across `r402-evm` and `r402-svm`.
- **F-044 / F-046 / F-047** Facilitator trait API hardening (`AFIT`,
  `DynFacilitator`, `Sync` requirement on hooks).
- **F-055** HTTP transport headers + status-code mapping aligned with
  spec §7.
- **F-073 / F-074 / F-075 / F-076 / F-077** security audit findings
  (zeroize delegation, PII tracing audit, signature-handling
  invariants, replay-window enforcement).
- **F-143 / F-144 / F-145** maintainability — module reorganisation,
  doctest correctness, public-API documentation completeness.
- **F-117** every clippy lint level promoted to `-D warnings` in
  CI; zero warnings across the whole workspace and every feature
  combination.

### Documentation

- All public APIs documented (`#![warn(missing_docs)]` enforced
  workspace-wide; `cargo doc --all-features --no-deps` reports zero
  warnings).
- crates.io metadata (`keywords`, `categories`, `homepage`) populated
  on every member crate.

## [0.14.0-beta.1] — 2026-04-24

### Breaking changes

- **Crate layout renamed.** The former `r402` core crate is now [`r402-core`]; a new facade crate `r402` re-exports every chain, transport, and extension under feature flags. Downstream consumers should depend on `r402` and enable the features they need.
- **Wire types sealed and strict.** All JSON envelopes carry `#[serde(deny_unknown_fields)]`, identifier / network / scheme / amount fields switched from `String` to `CompactString`, and public enums are `#[non_exhaustive]`. The legacy `proto::` module was renamed to `wire::` with an explicit v2 namespace.
- **`Facilitator` trait migrated to AFIT.** Native `async fn` replaces the previous `BoxFuture`-returning signature. A new `DynFacilitator` dyn-safe shim provides object-safety, with blanket impls over every `T: Facilitator`.
- **`FacilitatorHooks` and `PaygateHooks` are AFIT.** The hook runners now require the inner facilitator be `Sync`. A `DynFacilitatorHooks` shim mirrors `DynFacilitator`.
- **Sealed scheme trait hierarchy.** `SchemeId`, `SchemeServer`, and `SchemeClient` are now sealed; only `ExactScheme` and `UptoScheme` can be registered. Out-of-tree extensions must register via the extension trait framework instead.
- **Typestate `Payment<S>`.** The new `payment` module exposes `Payment<Unverified>` → `verify` → `Payment<Verified>` → `settle` → `Payment<Settled>`, with compile-time enforcement of lifecycle ordering.
- **Layered error enums.** `VerificationError`, `SettlementError`, `FacilitatorError`, and `ClientError` replace the former monolithic `Error`. Every variant carries an `ErrorReason` mapping via `AsPaymentProblem::as_payment_problem`.
- **`PaymentRequirements<TScheme, TAmount, TAddress, TExtra>`.** Made generic; chain crates instantiate concrete variants. The wire-level alias keeps the all-compact-string shape.
- **`SettleResponse::Success.amount`.** Facilitators now report the on-chain amount that actually moved (required by x402 v2 §Settlement Response). The value is always present on success.
- **`ResourceInfo.description` / `mime_type` optional.** Fields now use `Option<CompactString>`, matching the v2 spec where both are optional.
- **MSRV raised to 1.91.** Required for `Duration::from_mins` and const slice methods in the Solana provider / HTTP server modules.

### Added

- **P0 fixes (Fix-1 … Fix-9).**
  - **Fix-1:** `r402-evm` enforces `transfer.value == maxAmountRequired` exactly via the new `assert_exact_value` helper (previously `>=`, violating x402 v2 "exact" semantics).
  - **Fix-2:** `r402-svm` `SolanaExactFacilitator` carries a `SettlementCache` TTL-deduplicator keyed by the base-64 transaction payload. Replays within the (2× blockhash lifetime, 120 s) window fail with `VerificationError::DuplicateSettlement`.
  - **Fix-3:** `r402-svm` honours `SupportedPaymentKindExtra::memo`. Facilitators enforce exactly one SPL Memo instruction whose data bytes equal the declared memo and whitelist the SPL Memo program (v2) + Solflare Lighthouse.
  - **Fix-5:** HTTP paygate maps `ErrorReason::Permit2AllowanceRequired` to HTTP 412 (all other reasons remain 402).
  - **Fix-6:** HTTP paygate sets `Access-Control-Expose-Headers: Payment-Required, Payment-Response` on every `402` / `412` response, merging with any existing value idempotently.
  - **Fix-7:** `r402-evm` `verify_permit2_payment` simulates the `x402Permit2Proxy.settle` call via `eth_call` after signature verification, catching nonce / allowance / deadline reverts before gas is committed.
  - **Fix-8:** HTTP paygate exposes `PaygateHooks` (`on_protected_request` / `on_payment_verified`) with a `DynPaygateHooks` dyn-safe shim. Hooks can grant access, short-circuit with an arbitrary status, or stamp request extensions.
  - **Fix-9:** `r402-svm` `SolanaExactFacilitatorConfig.max_instruction_count` default lowered from 10 to 6 per x402 v2 §SVM exact scheme.
- **Extension framework (`r402-core::extensions`).** `Extension` trait, `DynExtension` shim, `ExtensionRegistry`, `AdvertiseContext`, `VerifyContext`, and `SettleContext` with built-in `BazaarExtension` (resource-discovery metadata) and `PaymentIdentifierExtension` (idempotency key with TTL cache). Both ship behind the `cache` feature.
- **TTL cache primitive.** `r402-core::cache::TtlSet` and the `Duplicate` outcome type.
- **CORS / status helpers.** `r402-http::server::{cors, status}`: `X402_EXPOSED_HEADERS`, `ensure_expose_headers`, and `reason_to_status` are now part of the public API.
- **`r402-mcp` crate.** Placeholder for the forthcoming MCP transport implementation.
- **Upto scheme (`r402-evm::upto`).** Implements the x402 v2 `upto` scheme (`schemes/upto/scheme_upto_evm.md`) with full byte-level interop against the official Solidity / TypeScript / Go reference implementations:
  - `Witness(address to, address facilitator, uint256 validAfter)` — the on-chain proxy enforces `msg.sender == witness.facilitator`, so each authorisation is bound to a specific facilitator address.
  - `UptoPaymentRequirementsExtra` carries `name`, `version`, `assetTransferMethod` and the required `facilitatorAddress`. `Eip155Upto::price_tag` ships an enricher that lifts the address from the facilitator's `/supported.signers` map; `Eip155Upto::price_tag_with_facilitator` pins one explicitly.
  - `Eip155UptoFacilitator::supported()` advertises one signer as `kinds[0].extra.facilitatorAddress` and exposes the full set under `signers["eip155:*"]`.
  - `Eip155UptoClient` reads `extra.facilitatorAddress` and embeds it into `witness.facilitator`; the verify / settle pipeline rejects payloads whose witness disagrees with the announced address (`AcceptedRequirementsMismatch`) or is not in the facilitator's signer set (`UptoFacilitatorMismatch`).
  - The facilitator pins the on-chain settle submitter to `witness.facilitator` via the new `MetaTransaction::from` field; sending from any other signer triggers the contract's `UnauthorizedFacilitator` revert.
  - Buyer signs a maximum and the resource server settles for any amount in `[0, max]` (`actualAmount == 0` triggers a zero-shortcut with no on-chain tx). Ships `Eip155Upto`, `Eip155UptoClient`, `Eip155UptoFacilitator`, `UptoPermit2Payload`, the canonical proxy address `X402_UPTO_PERMIT2_PROXY` (`0x4020A4f3b7b90ccA423B9fabCc0CE57C6C240002`), and the `IX402UptoPermit2Proxy` ABI binding (including `settleWithPermit` for the future EIP-2612 extension path and the four canonical revert selectors).
- **Upto error reasons.** `ErrorReason::SettlementExceedsAmount` (`invalid_upto_evm_payload_settlement_exceeds_amount`), `UptoFacilitatorMismatch` (`upto_facilitator_mismatch`), `UptoUnauthorizedFacilitator` (`upto_unauthorized_facilitator`), and `UptoAmountExceedsPermitted` (`upto_amount_exceeds_permitted`) — each backed by a dedicated `VerificationError` variant with structured context. The `eth_call` simulation in verify decodes proxy revert selectors (`AmountExceedsPermitted`, `UnauthorizedFacilitator`, `PaymentTooEarly`, …) into these wire-level reasons; operator-side invariants fall back to `SimulationFailed` with the raw transport message preserved.
- **EIP-2612 gas-sponsoring extension (`r402-evm::upto::eip2612`).** Implements the `eip2612GasSponsoring` payload extension from x402 v2 §upto:
  - `Eip2612SignedPermit` wire type with `from_extensions` / `to_extension_entry` round-trip helpers.
  - Off-chain consistency invariants (`from`, `asset`, `spender`, `value`) cross-validated against the embedded Permit2 authorisation in `assert_offchain_valid_shared`; mismatches surface as `VerificationError::InvalidFormat` before any RPC.
  - `assert_onchain_valid` and `settle_permit2_upto` route through `proxy.settleWithPermit` when sponsorship is attached, atomically broadcasting the EIP-2612 `permit` against the token before invoking the standard Permit2 settle path. The Permit2 allowance precondition is suppressed in this mode (the allowance is granted in-line).
  - Limited to EOA Permit2 signatures by design — smart-contract wallets cannot produce EIP-2612 signatures since the token contract's `ecrecover` rejects ERC-1271 / ERC-6492 envelopes. Mismatched combinations are rejected with `InvalidFormat`.
  - Client-side `sign_eip2612_permit` helper (`r402-evm::upto::client::eip2612`) signs the standard EIP-2612 typed data with a buyer wallet; the token's EIP-712 `name` / `version` are read from `paymentRequirements.extra` and the `nonces(owner)` query is the caller's responsibility.
- **HTTP upto bridge (`r402-http::server::upto`).** `UptoActualAmount` response extension lets handlers communicate usage-based charges back to the middleware. `VerifiedPayment::settle_with_override` forwards the amount to the facilitator. Honoured by `SettlementMode::Sequential`; concurrent / background modes settle at the signed maximum.
- **`MetaTransaction::from`.** New optional pinned-signer field on the EVM meta-transaction primitive. Required by the upto scheme; the exact scheme passes `None` to keep the existing round-robin behaviour.

### Fixed

- `Eip155ExactFacilitator::settle` now populates `SettleResponse.amount` from `paymentRequirements.amount` — previously the field was always `None`.
- `SolanaExactFacilitator::settle` populates `SettleResponse.amount` analogously.
- Removed the unsafe `IndexMut`-style JSON access inside `r402-core`'s production code paths.

### Removed

- `r402-ext` crate (merged into `r402-core::extensions`).
- `BoxFuture`-returning variants of `Facilitator::verify` / `settle` / `supported`; call sites should move to the AFIT signatures or use the `DynFacilitator` shim.
- `as_registered` builder method on `BazaarExtension` — renamed to `registered` to satisfy `clippy::wrong_self_convention`.

[0.22.0]: https://github.com/qntx/r402/releases/tag/v0.22.0
[0.21.0]: https://github.com/qntx/r402/releases/tag/v0.21.0
[0.20.0]: https://github.com/qntx/r402/releases/tag/v0.20.0
[0.19.1]: https://github.com/qntx/r402/releases/tag/v0.19.1
[0.19.0]: https://github.com/qntx/r402/releases/tag/v0.19.0
[0.17.1]: https://github.com/qntx/r402/releases/tag/v0.17.1
[0.17.0]: https://github.com/qntx/r402/releases/tag/v0.17.0
[0.16.0]: https://github.com/qntx/r402/releases/tag/v0.16.0
[0.15.0]: https://github.com/qntx/r402/releases/tag/v0.15.0
[0.14.0-beta.1]: https://github.com/qntx/r402/releases/tag/v0.14.0-beta.1
[`r402-core`]: https://docs.rs/r402-core/0.16.0

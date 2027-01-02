# r402 — architecture of the rewrite

Status: decided by the owner on 2026-12-06. Baseline: upstream x402 specification at `dcd6d4f6` (2026-12-22 UTC),
protocol version 2.

## Inputs

The canonical design record of the rewrite program lives in `qntx/handbook` (merged at `bb94b0f`):
`docs/architecture/r402/` for the architecture, baseline, verification and roadmap pages, and
`docs/decisions/r402/` for decision records R402-001 through R402-019. This file is the binding engineering
contract inside `qntx/r402`; a lane that finds it wrong against the specification stops and reports instead of
improvising.

The repository keeps specification and interoperability pins separate. The vendored requirements and wire vectors
(`crates/r402-conformance/requirements/in-scope.json` and `crates/r402-conformance/vectors/provenance.json`) pin
upstream `dcd6d4f6ad32c9bcb4d917426acb773334ed003f`. The exact-EVM and SVM cross-implementation fixtures are pinned
in their metadata to the published SDK 2.34.0 release commit `6db240ae6b70fd8b5bc9eb02b9224c53a9d664da`; the
`upto` EVM cross-implementation fixtures are pinned to `b2028c6ab75149c8baaf6bcb9195bbd74452bcdf`.

## 1. Goals and non-goals

- A Rust implementation of x402 v2 that is conformant by test: every in-scope MUST/SHOULD in
  `dossier/requirements.json` is linked to a test or to a written waiver; every upstream wire vector is replayed.
- Interoperable by test: the Rust client, resource server and facilitator join the upstream e2e harness and pass
  against the TypeScript, Go and Python components.
- Safe under hostile input: no panic, no unbounded allocation and no unbounded wait reachable from the network.
- Small public surface, one way to do each thing, no stringly-typed control flow, no paired `X`/`DynX` traits.
- Non-goals: x402 v1 (no v1 types, branches or `legacy` adapters); mechanisms with no upstream spec document
  (TRON); the non-spec settlement modes of 0.22 (`Concurrent`, `Background`); hook systems beyond one observer seam
  per role; backward compatibility with any 0.x API.

## 2. Repositories and branches

- `qntx/r402`: the SDK workspace. `qntx/facilitator`: the server product, depends on r402 by a pinned revision.
- `qntx/r402` was rebuilt on a long-lived branch `next` whose first commit removes the 0.22/0.8 tree; `next` became
  `main` on 2026-12-19 (decision R402-018) and pull requests target `main`. `qntx/facilitator` made its own `main`
  the 1.0 development line on the same day; its `next` is frozen. The 0.22 code stays reachable at the r402 branch
  `archive/legacy-main` and tag `v0.22.0`, the 0.8 code at the facilitator branch `archive/legacy-main` and tag
  `v0.8.0`; the old code is a reference to read, never a base to copy files from wholesale: logic is re-derived
  from the spec and the dossier, and each ported detail cites the audit's "hard-won details" entry it preserves.
- Version line: `1.0.0-alpha.N` on `main`; `1.0.0` is a release from `main`.

## 3. Workspace layout (r402)

```text
crates/
  r402-core/          sans-IO protocol core: wire types, CAIP-2, amounts, error codes, header codec,
                      payment flows, extension model, mechanism traits, settlement ledger trait.
                      No async runtime, no HTTP, no clock, no RNG; builds for wasm32-unknown-unknown.
  r402-client/        buyer engine: requirement selection, policies, spend limits, payload assembly.
  r402-server/        resource-server engine: requirement building, flow phases, facilitator port, /supported cache.
  r402-facilitator/   facilitator engine: mechanism registry, request validation, the settle state machine,
                      the one HTTP contract (pure request -> response functions; axum router behind feature `axum`).
  r402-http/          HTTP transport: tower layer for sellers, reqwest middleware for buyers, remote facilitator client.
  r402-transport/     redacting one-exchange HTTP seam under mechanism RPC clients; implementations are injected.
  r402-mcp/           MCP transport (stage 3).        r402-a2a/   A2A transport (stage 3).
  r402-extensions/    spec extensions, one cargo feature each: wire types, extraction, validation, the
                      canonical server declaration and merge participation per extension. First shipped:
                      `eip2612-gas`. Depends on r402-core only; builds for wasm32.
  r402-evm/ r402-svm/ mechanisms (stage 1); further families one crate each (stage 4), features `client`,
                      `server`, `facilitator` so a buyer never compiles a node client it does not use.
  r402/               facade: feature-gated re-exports only.
  r402-testkit/       publish = false: settlement model, fake providers, manual clock, vector loaders.
  r402-conformance/   publish = false: requirement-linked tests, vector replay, e2e harness binaries.
  r402-wasm-example/  publish = false: wasm-only proof that a fetch transport satisfies both mechanism RPC stacks.
fuzz/  bench/         own workspaces, excluded from the main one.
e2e/                  files the upstream harness needs for the Rust client, server and facilitator.
```

Members are listed explicitly. Every member except `r402-ledger-sqlite` builds for `wasm32-unknown-unknown`; the wasm matrix exercises each feature set whose closure does not reach SQLite or the native reqwest transport. Dependency direction is strict and checked in CI with `cargo metadata`:
`core` <- {`client`, `server`, `facilitator`} <- `http`/`mcp`/`a2a`; mechanism crates depend on `core` and `transport`
(plus their chain SDK), and on `extensions` for the extensions they implement; `extensions` depends on `core`;
nothing depends on `testkit`/`conformance` outside dev-deps.

## 4. Core model (`r402-core`)

### 4.1 Wire types

- One closed set of v2 types: `PaymentRequired`, `PaymentRequirements`, `PaymentPayload`, `ResourceInfo`,
  `VerifyRequest`, `SettleRequest`, `VerifyResponse`, `SettleResponse`, `SupportedResponse`, `SupportedKind`,
  `Extensions`. `x402Version` is a unit-like type that serialises as the JSON number `2` and rejects anything else.
- Scheme-specific data (`requirements.extra`, `payload.payload`, `SettleResponse.extra`, `VerifyResponse.extra`) is
  carried as `serde_json::Value` at this layer and parsed into typed structs by the mechanism that owns it. No
  generic parameters on the wire types.
- Serialisation is strict (never emits `null`, field names exactly as the spec); deserialisation accepts `null` as
  absent for optional fields and rejects wrong-typed fields. Unknown fields are preserved where the spec says
  clients echo them (extensions) and ignored elsewhere.
- Every type has explicit size limits enforced at decode time (constants in one module, each with its reason).
- `Network` is a validated CAIP-2 id (`namespace:reference`, CAIP-2 grammar); `NetworkPattern` is `Network` or
  `namespace:*`. `Amount` is a non-empty ASCII decimal string of atomic units with no sign, no leading `+`, no
  whitespace; mechanisms convert it to their integer type with checked parsing. `Price`/money parsing for sellers
  (decimal dollars to atomic units) is checked arithmetic with no float and no lossy stripping.
- Base64: emit RFC 4648 §4 standard alphabet with padding; accept unpadded; reject URL-safe with `invalid_payload`.

### 4.2 Outcomes and errors

- Business results are values, infrastructure faults are errors:
  `verify(..) -> Result<Verified, Rejection>` inside mechanisms and engines, where `Rejection { code: ErrorCode,
  message: Option<String>, payer: Option<String> }`; the HTTP contract maps `Rejection` to `isValid:false` /
  `success:false` bodies. `Fault` (RPC down, store unavailable, timeout) is a separate error type and maps to the
  `unexpected_*_error` codes without leaking RPC URLs, keys or upstream response bodies.
- `ErrorCode` is an enum generated from a table checked against `dossier/requirements.json` (every code string the
  spec defines exists exactly once; mechanism crates extend it through their own enums that implement
  `AsErrorCode`, never through string literals at use sites). `permit2_allowance_required` is spelled lowercase.
- One `thiserror` enum per operation, named `<Op>Error`, defined next to the operation. No workspace-wide error enum.

### 4.3 Time and randomness

Core takes `now: UnixTime` as an argument. Engines hold a `Clock` trait object (system clock in production, manual
clock in tests). Randomness is injected through `r402_core::entropy::Entropy`, the only randomness seam; core draws
none itself. The optional core `getrandom` feature provides `OsEntropy`. EVM and SVM clients draw replay and memo
nonces through it, both RPC stacks draw backoff jitter through it, and the resource server draws claimant keys through it.

### 4.4 Payment flows

`PaymentFlow::{Authorization, Upfront, Escrow}` with the fixed phase table of spec §6.1. A server mechanism declares,
per asset transfer method, the flows it supports and the default; `resolve_flow(requirements, declaration)` is a pure
function. The server's own matched requirements are authoritative; a payload whose `accepted` disagrees on scheme,
network, asset, payTo, amount, `extra.assetTransferMethod` or `extra.paymentFlow` is rejected before any facilitator
call. The amount in those requirements is the charge for a `Fixed` mechanism and the authorized maximum for an
`UpTo` mechanism; the server mechanism's `AmountRule`, never a scheme-name branch, decides which. Only an `UpTo`
authorization may carry a smaller actual amount chosen at settle time (decision R402-019, UPTO U1-U2).

### 4.5 Mechanism traits (object-safe, one per role, no generic twins)

```rust
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub trait ClientMechanism: Send + Sync {
    fn scheme(&self) -> &Scheme;
    /// Builds the scheme payload for the requirements the engine selected.
    fn create_payload<'a>(&'a self, requirements: &'a PaymentRequirements, ctx: &'a PayloadContext<'a>)
        -> BoxFuture<'a, Result<SchemePayload, CreatePayloadError>>;
}

pub trait ServerMechanism: Send + Sync {
    fn scheme(&self) -> &Scheme;
    fn flows(&self) -> &FlowDeclaration;
    fn amount_rule(&self) -> AmountRule { AmountRule::Fixed }
    fn parse_price(&self, price: &Price, network: &Network) -> Result<AssetAmount, PriceError>;
    /// Adds facilitator-provided data (fee payer, domain, ...) from the matching /supported kind.
    fn finish_requirements(&self, draft: PaymentRequirements, kind: &SupportedKind)
        -> Result<PaymentRequirements, RequirementsError>;
}

pub trait FacilitatorMechanism: Send + Sync {
    fn scheme(&self) -> &Scheme;
    fn family(&self) -> &str;                       // CAIP-2 namespace grouping for /supported.signers
    fn kind_extra(&self, network: &Network) -> Option<serde_json::Value>;
    fn signers(&self, network: &Network) -> Vec<String>;
    /// Read-only. Must not sign with a fee payer, broadcast or write any state.
    fn verify<'a>(&'a self, request: &'a PaymentRequest, ctx: &'a VerifyContext<'a>)
        -> BoxFuture<'a, Result<Result<Verified, Rejection>, Fault>>;
    /// Chain-specific half of settlement, driven by the engine's state machine (4.6).
    fn settlement(&self) -> &dyn Settlement;
}
```

Optional capabilities of the reference SDKs (asset decimals, dynamic extra fields, settle-on-cancel, 402 enrichment)
are added only when a stage needs them, as provided trait methods with defaults, each with a test.

### 4.6 Settlement state machine (the part 0.22 got wrong)

Settlement is one engine-owned state machine; mechanisms implement only chain steps:

```rust
pub trait Settlement: Send + Sync {
    /// Idempotency key for this payment (e.g. EIP-3009: chain + asset + from + nonce).
    fn key(&self, request: &PaymentRequest) -> Result<SettlementKey, Rejection>;
    /// Re-check and build + sign + broadcast. Returns the transaction reference as soon as it is broadcast.
    fn broadcast<'a>(&'a self, request: &'a PaymentRequest, ctx: &'a SettleContext<'a>)
        -> BoxFuture<'a, Result<Result<Broadcast, Rejection>, Fault>>;
    /// One bounded observation of a broadcast transaction.
    fn observe<'a>(&'a self, tx: &'a TxRef, ctx: &'a SettleContext<'a>)
        -> BoxFuture<'a, Result<Observation, Fault>>;   // Confirmed{..} | Failed{code} | NotYet
}

pub trait SettlementLedger: Send + Sync {
    fn reserve<'a>(&'a self, key: &'a SettlementKey, ttl: Duration) -> BoxFuture<'a, Result<Reservation, LedgerError>>;
    fn record_broadcast<'a>(&'a self, key: &'a SettlementKey, tx: &'a TxRef) -> BoxFuture<'a, Result<(), LedgerError>>;
    fn complete<'a>(&'a self, key: &'a SettlementKey, outcome: &'a SettledOutcome) -> BoxFuture<'a, Result<(), LedgerError>>;
    fn release<'a>(&'a self, key: &'a SettlementKey) -> BoxFuture<'a, Result<(), LedgerError>>;
}
```

Rules, each a test in the testkit model that every ledger backend and every mechanism passes:

1. `reserve` is atomic across processes sharing the ledger; a second settle of the same key gets the stored outcome
   (idempotent replay), the stored pending transaction (reconcile path), or `duplicate_settlement` while the first is
   in flight. The ledger fails closed: if it is unavailable, settle returns a `Fault`, never proceeds.
2. The reservation TTL is derived from the payment's validity window, not a fixed constant.
3. The settle deadline is enforced inside the state machine. The task is spawned detached from the HTTP request:
   client disconnects and HTTP timeouts never cancel a settle between `broadcast` and `record_broadcast`.
4. After broadcast, the machine observes with bounded backoff until the deadline; on deadline it returns
   `settlement_pending` with the transaction reference, and the ledger keeps the pending record so a later call with
   the same key reconciles instead of re-broadcasting.
5. `release` happens only when nothing was broadcast. A mechanism's `prepare` may instead return
   `Prepare::NoCharge` for a validated zero charge defined by its scheme (decision R402-019, UPTO U1-U2): the
   machine releases the reservation with the holder lease, stores nothing and answers success with an empty
   transaction, zero amount and the payer. The reservation still runs first, so a stored confirmed outcome follows
   the claimant rule and an in-flight key still answers `duplicate_settlement`. Every path that sends a transaction
   keeps the write-ahead record; `NoCharge` is the only empty-transaction success.
6. The resource server treats `settlement_pending` as indeterminate: it withholds the paid response, surfaces the
   transaction reference, and performs at most one reconcile call after a delay; it never re-broadcasts.

In-memory ledger ships in core (explicitly single-process). Durable backends are crates of this workspace. `r402-ledger-sql` owns the stored format, SQL statements and transitions behind a synchronous connection seam so constrained hosts such as Durable Objects run the identical state machine; `r402-ledger-sqlite` is the native rusqlite driver (WAL, writer thread, bounded queue). Backends are proven by the testkit ledger suite, the differential driver and the multi-process linearizability check.

### 4.7 Extensions

`Extension` is one trait with a key, a declared merge rule (server wins at every leaf, client may add keys, arrays
merge only if the extension declares the field additive), and optional per-role callbacks. Core knows no extension
by name. Facilitator-side outcomes travel in the `EXTENSION-RESPONSES` sidechannel and are never forwarded to buyers.

The buyer channel is an overlay on the echo: a mechanism's payload may carry extension data of its own
(`SchemePayload.extensions`), which the client engine merges into the server declaration with the same rule —
server leaves win, client keys are added — so the wire payload keeps the server's `description`/`schema`/`version`
untouched while carrying, for `eip2612GasSponsoring`, the client-signed permit fields. Facilitator mechanisms read
extension data only through the extracting crate (`r402-extensions`): extraction treats data as present only when
every required client field exists with its expected shape, so a bare echo of the server's own declaration is not
data and falls through to the unextended path.

## 5. Engines

- **Facilitator** (`r402-facilitator`): registry keyed by (scheme, network or pattern); `handle_verify`,
  `handle_settle`, `handle_supported` are pure async functions from decoded bodies to response values. The HTTP
  contract is fixed here, not left to integrators: malformed JSON or missing fields -> 400 with `invalid_payload` /
  `invalid_payment_requirements`; unknown scheme -> 200 `isValid:false` `unsupported_scheme`; unknown network ->
  `invalid_network`; version other than 2 -> `invalid_x402_version`; `permit2_allowance_required` -> 412. Body size,
  JSON depth and string lengths are bounded before parsing. `/supported` always emits `kinds`, `extensions`,
  `signers`.
- **Resource server** (`r402-server`): builds `accepts` from seller config + `/supported` (TTL cache, single-flight
  refresh, last good value kept on refresh failure); matches a payload to its own requirements; runs the flow phases
  against a `FacilitatorPort` trait (remote HTTP client or in-process engine). For an authorization payment it
  captures the matched mechanism's `AmountRule`; `Authorized::settle(None)` charges the matched requirements, while
  `Some(amount)` is valid only for `AmountRule::UpTo` up to their maximum and then changes only the settle-time
  requirements amount. The payload and its accepted echo stay unchanged, and reconciliation retries reuse that
  exact request.
- **HTTP seller layer** (`r402-http`): buffers the handler response, settles, then releases it with
  `PAYMENT-RESPONSE`; the handler communicates an upto settle amount through the response-extension `SettleAmount`,
  which the layer always removes before the buyer can see it (ignored for upfront flows) and whose invalid value is a
  500 with an empty body and no receipt. If settlement is rejected the buyer gets 402 and never sees the body;
  streaming responses are
  an explicit opt-in that requires the `upfront` flow. A malformed `PAYMENT-SIGNATURE` is 400 with a
  `PAYMENT-REQUIRED` header whose `error` is `invalid_payload` (spec text; the reference SDKs' silent 402 is not
  copied). Handler failure after an `authorization` verify never settles.
- **Client** (`r402-client`): filters `accepts` by registered mechanisms and policies (max amount per payment, per
  host budget, allowed networks/assets), selects deterministically, assembles the `PaymentPayload` echoing
  `accepted` and extensions verbatim. Refuses flows it does not know.
- One observer seam per engine (`Observer` trait: started/finished events with outcome and duration) for metrics and
  tracing. No before/after hook chains that can alter protocol behaviour.

## 6. Mechanisms: shared structure

Each mechanism crate separates: `wire` (typed `extra` and payload structs with strict decode), `verify` (pure checks
over decoded data + a read-only `Provider` trait), `settle` (implements `Settlement` over a `Submitter` that owns
signing and nonce/sequence allocation), `client` (payload creation over a `Signer` trait), `server` (pricing and
requirement finishing). "Signer" never means wallet + RPC + receipts in one object. Providers have timeouts on every
call, bounded retries with jitter, and redact URLs in errors. All decode paths are fuzzed.

Stage-1 scope: EVM `exact` (EIP-3009 with EOA, ERC-1271 and ERC-6492 signatures behind a fail-closed factory
allowlist; Permit2 via the x402 proxy) and SVM `exact` path 1 (spec §3.1 layout by instruction identity, v0 and legacy
transactions, sanitize before use, memo taken from the server's requirements, fee-payer isolation, simulate before
sign, bounded confirmation). Order of later mechanisms: gas-sponsoring extensions (atomic only), then other families
in order of upstream reference availability, then `batch-settlement` and `auth-capture` written from their specs.

SVM `exact` checks local signatures, version, size and durable-nonce exclusion before resolving lookup tables.
Path 2 verifies allowlisted wallet programs, compute and price limits, sponsor isolation and payment legs using simulation.
For Agave 4.4.2 a missing limit costs at most 3,000 CU per Compute Budget instruction and 200,000 per other
instruction, capped at 1,400,000. Price and unit ceilings independently bound the priority fee, rounded up to a
lamport. Consumption in both simulations must also fit the admitted units.

The first successful prepare binds both sets of terms and the canonical buyer transaction to the single message key.
The broadcast stores their digest, the original tuple-filtered static layout or wallet path, commitment, ordered key digest
and managed key positions. Schema 3 persists these facts atomically. Retry checks precede observation and success
replay. Changed terms return `duplicate_settlement` with the original transaction. A matching foreign claimant can
finish reconciliation. Only the original claimant or the one keyless call storing the result can receive success.

Static payments without lookups need only signature status. Static ALT and Path 2 require trusted same-chain RPC
history with the matching signature, verified message, slot, ordered keys and successful metadata. Missing history
leaves the payment pending. Present inner instructions, even an empty list, take priority over balance deltas.
Balance evidence alone cannot establish transfer count, authority or every unrelated outflow.
An unknown wrapper carrying the sponsor yields UnknownInstruction with Path 2 disabled and fails sponsor isolation
when allowed on Path 2. An unavailable address lookup table yields `smart_wallet_alt_resolution_not_available`.

The payment timeout and request deadline set the earliest expiry. Wall time, absent history and an expired
blockhash cannot prove non-execution. Recorded SVM payments stay pinned across cleanup and restart unless a
finalized execution failure is recorded and the deadline has passed. Plan ledger capacity accordingly. A full
ledger rejects new reservations. Opening an older schema fails. Operators must reconcile outstanding payments
before retiring an old store.

Of the two gas-sponsoring extensions, `eip2612GasSponsoring` ships for exact and upto Permit2: the EIP-2612
approval and the settlement land atomically inside a single facilitator-sent `settleWithPermit` proxy transaction,
so there is no funding step (the payer needs zero native gas) and the single-transaction write-ahead ledger model
is untouched. Verification is deliberately stricter than both reference implementations: before simulating, the
facilitator probes the asset's `IERC20Permit` surface in one Multicall3 read (`DOMAIN_SEPARATOR()` and
`nonces(from)`; either failing is `invalid_payload` "asset does not implement IERC20Permit") and piecewise-verifies
the permit signature — low-`s`, 65 bytes, recovering to `from` over the digest rebuilt from the on-chain domain
separator — because simulation alone cannot catch a wrong-signer permit when allowance already exists (the proxy
swallows permit failure by design). `erc20ApprovalGasSponsoring` does not ship: the atomic batch it mandates is
impossible for an EOA-signed approval on standard EVM chains — no in-protocol batching exists for externally owned
accounts, bundle APIs are non-standard, chain-specific and absent on anvil, both reference implementations execute
the sequence non-atomically and never implement the spec's funding step at all, and the ledger cannot honestly
represent the intermediate states. r402 therefore never implements and never advertises it, and ignores its key in
payloads: complete EIP-2612 extension data is handled, ERC-20 approval extension data is neither handled nor
rejected.

EVM Permit2 time bounds are inclusive on chain: a permit can land while `validAfter <= block.timestamp <= deadline`.
For both exact and upto Permit2, `Settlement::valid_until` is therefore the first invalid instant (`deadline + 1`,
saturating), so ledger retention covers the entire final valid second and derives from the payment's validity window
rather than facilitator policy. EIP-3009 `validBefore` is exclusive and already has that first-invalid-instant form.
Upto verification and submission accept the inclusive Permit2 bound directly. Exact verification keeps the reference
facilitators' six-second propagation margin for both EIP-3009 `validBefore` and Permit2 `deadline` (rejecting when the
bound is before `now + 6`); a new exact Permit2 preparation is therefore refused from `deadline - 5` onward, while an
already prepared exact submission may still be sent through the inclusive Permit2 deadline.

### 6.1 EVM `upto` with Permit2 and EIP-3009

`r402-evm::upto` implements the `upto` scheme for the Permit2 and EIP-3009 asset-transfer methods and the
`authorization` flow. The method travels in the requirements' `extra.assetTransferMethod`; an unknown or
unimplemented method is rejected without fallback. The gas-sponsoring extension keys are likewise rejected as
unsupported with `invalid_payload` until the extension lane, rather than being silently ignored and executed as a
direct settlement.

The requirements amount is phase-dependent. `/verify` treats it as the signed maximum and requires equality with
the authorization's maximum (`permit2Authorization.permitted.amount`, `authorization.value` for EIP-3009);
`/settle` treats it as the actual charge, compares the payload's accepted echo against the signed maximum,
re-verifies the EIP-712 signature over that signed maximum, and rejects a charge above the maximum before signing.
Because both methods pull only the actual charge, settle-time allowance, balance and simulation checks use that
actual amount. A zero actual amount still must be well-formed, bound to the recipient and facilitator, and
correctly signed; it then returns `Prepare::NoCharge` without time-window, allowance, balance, nonce-bitmap or
simulation checks, sends nothing and leaves the nonce usable.

The validity window is phase-dependent too. `/verify` answers the specification window exactly: Permit2
`validAfter <= now <= deadline`, EIP-3009 `validAfter < now < validBefore`. Settle-time verification of a charge
that will send a transaction additionally refuses inside the six-second propagation margin, with the exact
scheme's expressions — Permit2 `deadline < now + 6`, EIP-3009 `validBefore < now + 6` — because a transaction
submitted that close to expiry can land after it and revert, costing the settling facilitator gas for nothing.
A no-charge settle sends nothing and is unaffected by the margin. Neither the submit gate nor the ledger TTL
uses the margin: both stay at the first invalid instant (`valid_until`, deadline + 1 or validBefore), since a
transaction already sent must be observed for as long as it can still land.

Upto payments name one facilitator (Permit2 `witness.facilitator`, EIP-3009 `paymentInfo.settler`).
`TxRequest.from` is the submitter's account-directed sending seam: `Some(account)` signs with exactly that pooled
account and its own nonce sequence (an unknown account is a task fault before nonce allocation), while `None`
keeps the exact scheme's round-robin pool selection. The upto mechanism always directs settlement to the bound
account because either canonical proxy reverts for any other `msg.sender`.

For EIP-3009 the authorization's `nonce` is not random: the canonical proxy requires it to equal
`keccak256(abi.encode(chainId, token, payTo, settler, salt))` (`x402UptoERC3009Proxy.sol` at the pin), binding
the authorization to exactly one recipient and facilitator. The client derives the commitment from the published
requirements and a fresh random salt; verification recomputes it and rejects any mismatch before any chain read,
so a signed authorization can never be consumed for a different recipient, facilitator or chain.

#### upto permit2 settled amount

The canonical Permit2 proxy emits the parameterless `Settled()` at `x402UptoPermit2Proxy.sol:72`, declared in
`x402BasePermit2Proxy.sol:32`; it does not emit the rich `Settled(token,from,payTo,nonce,amount,refund)` event.
That rich event exists only on the upto EIP-3009 proxy, although upstream spec security note 12 describes it without
that qualification. The upto-Permit2 observer therefore proves the actual amount from the transaction receipt, never
from balances or requirements alone: status must be success, `to` must be the canonical proxy, `from` must be the
witness facilitator, exactly one strict parameterless proxy `Settled()` log must be present, and exactly one strict
ERC-20 `Transfer` log from the permitted token must move the requested amount from payer to `witness.to`. Every
other mined shape is `Failed(invalid_transaction_state)`; unrelated logs are ignored.

#### upto eip3009 settled amount

The canonical EIP-3009 proxy never moves funds payer-to-recipient directly: the payer's
`receiveWithAuthorization` pull delivers the full signed value to the proxy, which forwards the actual charge to
the recipient and refunds the remainder to the payer. The observer therefore proves settlement from the receipt
against the verified expectation (never from the receipt alone): status success, `to` the canonical proxy, `from`
the settler-bound facilitator account, exactly one proxy-emitted rich `Settled(token, from, payTo, nonce, amount,
refund)` log with every field equal to the expectation — amount the requested charge, refund exactly value minus
charge — and the token's `Transfer` logs exactly the multiset of payer-to-proxy value, proxy-to-recipient charge
and, only when non-zero, proxy-to-payer refund. A missing, extra or duplicated leg, any wrong value and any
mismatched `Settled` field is `Failed(invalid_transaction_state)`; non-`Transfer` token logs and other contracts'
logs are ignored. `payTo == payer` at half charge still matches because the two proxy-to-payer legs coexist in the
multiset.

## 7. Verification strategy

- `r402-conformance/requirements/`: the in-scope slice of `dossier/requirements.json` vendored with its upstream
  commit. Tests carry `/// req: <ID>`; `cargo run -p r402-conformance --bin reqcheck` fails when an in-scope
  MUST/SHOULD has neither a test nor a waiver entry (`waivers.toml`: id, reason, owner decision date).
- Vector replay: every vector in `dossier/wire-vectors/` is decoded/validated with the expected verdict; vectors the
  dossier marks inconsistent are listed with the chosen verdict and reason.
- Testkit model: a reference model of the settlement state machine with a differential driver (random interleavings
  of concurrent settles, crashes between steps, ledger failures); run against every ledger backend and, with fake
  providers, against every mechanism.
- Chain tests: EVM against anvil with deployed USDC-like, Permit2 and proxy contracts; SVM against
  `solana-test-validator`. No test needs a funded public-network key. Public testnet settlements are a release
  checklist item recorded with transaction hashes.
- Fuzz targets for every decoder reachable from the network; proptest for money and CAIP-2; regressions committed.
- Upstream e2e harness: Rust client, server and facilitator registered under `e2e/`; the local matrix (mock
  facilitator and local chains) runs in CI; the funded matrix is run manually and recorded.

## 8. Quality bar (binding for every lane)

- House style of qntx/nosfry (`audit/house-style.md`): explicit members, workspace lints copied verbatim,
  `clippy.toml`, `rustfmt.toml`, pinned `rust-toolchain.toml` (1.100.1; MSRV floor 1.100) and the nightly
  rustfmt pin, `.taplo.toml`,
  `deny.toml` at nosfry strictness with graph-specific exceptions each carrying a reachability analysis and review
  date, Justfile, CI/release workflows on the nosfry pattern with reusable workflows pinned by full version.
- `#![forbid(unsafe_code)]` in every crate. No `unwrap`/`expect`/`panic!`/indexing/slicing that can fail outside
  tests (clippy restriction lints on, `allow` only with `reason`). No `as` casts that can truncate.
- No `async-trait` on our own traits; no locks held across `.await`; every map/cache reachable from the network is
  bounded; every network call has a timeout; every spawned task is owned and shut down.
- Secrets: key material in `zeroize`-on-drop types, never `Debug`/`Display`, never logged; payload signatures and
  authorisation data are not logged above trace level and never at all in release default config.
- Docs: crate-level `//!` stating scope and non-goals; every public item documented; examples compile
  (`doc` tests on). `README` per crate generated from the crate doc.
- Gate for every PR: `cargo fmt --check` (nightly pin), `taplo fmt --check`, `cargo clippy --workspace --all-targets
  --all-features -- -D warnings`, `cargo test --workspace --all-features`, feature-matrix check (each crate with no
  default features and with each single feature), `RUSTDOCFLAGS="-D warnings" cargo doc`, `cargo deny check`,
  wasm32 build matrix of every crate except `r402-ledger-sqlite`, `reqcheck`, dependency-direction check, and fuzz smoke (60 s per target) for touched
  decoders.

## 9. Decisions on the dossier's open questions

All 24 recommendations in `dossier/open-questions.md` are adopted as written. Where a recommendation deviates from
all three reference SDKs (Q2 malformed header -> 400; Q6 facilitator-side reconcile; Q13 TTL cache), the deviation is
kept, covered by a test that states it, and reported upstream as an issue once the implementation exists.

## 10. Stages

0. Foundation: workspace, `r402-core` complete, testkit model + in-memory ledger, conformance crate with vector
   replay and `reqcheck`, fuzz targets for core decoders, CI.
1. In parallel on the frozen core API: (a) `r402-facilitator` engine + HTTP contract + `r402-server` + `r402-http` +
   `r402-client`; (b) `r402-evm` exact; (c) `r402-svm` exact path 1.
2. `qntx/facilitator` product on `next` (config, secrets, signers, durable ledger, limits, observability, deploy,
   release) + upstream e2e harness (local matrix) + first recorded testnet settlements.
3. EVM `upto`, SVM path 2, extensions, MCP, A2A.
4. Further families; `batch-settlement`; `auth-capture`. Release `1.0.0` from `main`.

## 11. Decisions added 2026-12-06 (after stage 0b and the stage-1a report)

- **Write-ahead settlement** (stage 0b, merged): `Settlement` is `prepare` / `submit` / `observe`; the transaction
  reference is recorded in the ledger before anything is sent; reconcilers get a lease that can only complete.
- **Who gets `success` for a settled payment** (supersedes rule 1 of §4.6, "a settled key replays the stored
  outcome"). Problem: replaying the stored success to every caller lets one payment buy several deliveries
  (a replayed `PAYMENT-SIGNATURE` on an upfront flow gets `success:true` again), which the specification forbids
  ("MUST deduplicate settlements atomically"). Refusing every replay instead loses a paid delivery when the response
  to the seller's own call is lost. Rule:
  1. A settle call may carry a **claimant key**: an opaque idempotency key (1–128 visible ASCII) chosen by the
     resource server per incoming paid request and sent as the `Idempotency-Key` header on `/settle` (in-process:
     a field of the settle call). `r402-server` always sends one and reuses it for its own retries of that request
     only.
  2. The ledger stores the claimant of the first reservation of a key, atomically with the reservation.
  3. If the stored reservation has a claimant: only calls carrying the same key ever receive `success:true` (the
     original call, its retries, a reconcile after a facilitator restart). Every other call receives
     `duplicate_settlement` with the transaction reference once it is known.
  4. If it has none (a foreign resource server): `success:true` is returned exactly once, to the call that performs
     the transition to the confirmed outcome (the ledger's `complete` reports whether the caller made the
     transition); every other call receives `duplicate_settlement` with the transaction.
  5. Failed outcomes are replayed to every caller unchanged (no delivery follows from them).
  The reference model, the differential driver (global check: at most one distinct claimant, or one keyless call,
  ever observes a nonzero success for a payment; zero-charge outcomes transfer nothing and never count as charges)
  and the ledger suite are extended accordingly. A buyer that repeats an
  HTTP request after losing the seller's response is a new seller request and gets `duplicate_settlement`; that is
  the specification's behaviour and is documented for sellers (receipts are the seller's remedy).
- **`permit2_allowance_required`**: the facilitator answers 200 with `isValid:false` (dossier Q1); the 412 is the
  resource server's HTTP mapping. §5's wording that placed the 412 on the facilitator is corrected by this entry.
- **EVM `upto` core seams** (R402-019, UPTO U1-U2): core settlement distinguishes a transaction prepare from a
  validated zero charge; server mechanisms declare `AmountRule::{Fixed, UpTo}`; and the authorization-flow seller
  passes the actual atomic amount at settle time while the signed payload and its accepted echo stay at the maximum.
  This decision adds seams only; the EVM `upto` mechanisms are separate lanes.
- **`accepted` matching** on the seller uses the field set of §4.4 (`check_accepted`), not the whole object.
- **Cooldown exception**: `pin-project-lite` 0.2.19 (all earlier 0.2 releases yanked for unsoundness).

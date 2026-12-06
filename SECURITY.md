# Security

## Supported versions

The 1.0 line is developed on the `next` branch as `1.0.0-alpha.N`
pre-releases; only the latest pre-release receives security fixes until
cutover. The 0.22 line on `main` receives security fixes only; there are
no backports to older 0.x versions.

## Reporting a vulnerability

Report privately through GitHub's private vulnerability reporting:
[open a draft security advisory](https://github.com/qntx/r402/security/advisories/new).
Only the maintainers can read it. Do not open a public issue, pull
request, or discussion that describes the problem before a fix is
released.

Include the affected version or commit, the crate, and the shortest
reproduction you have. A report is acknowledged in the advisory thread,
the fix is developed in a private fork of that advisory, and the
advisory is published, with credit unless you ask otherwise, when the
fixed release is out.

## Threat model and limits of r402-core

- Every byte string arriving from the network is untrusted input.
  Decoders bound input size and nesting depth and never panic on network
  input; every decoder reachable from the network is fuzzed.
- `r402-core` holds no secrets: key material lives in the mechanism
  crates' signer types, which zeroize on drop and never implement
  `Debug` or `Display` over the key.
- Errors never carry RPC URLs, keys or upstream response bodies: a
  `Fault` displays only its kind, so logs and error responses cannot
  leak endpoints or credentials. `LedgerError::Unavailable` text is
  logged when a settlement write fails, so a durable ledger must never
  put connection strings or credentials in it.
- The in-memory settlement ledger shipped in core is single-process
  only. A facilitator running more than one process must use a shared
  durable ledger; with the in-memory ledger, two processes can settle
  the same payment twice.
- Settlement idempotency depends on mechanisms deriving the ledger
  reservation TTL from the payment's validity window. A mechanism that
  uses a fixed short TTL can re-send a payment whose first settlement
  is still valid.
- The ledger records the transaction reference before anything is sent
  (write-ahead), so a crash after the send never loses a payment and no
  payment is ever sent twice. The trade-off: a transaction that was
  recorded but never sent answers `settlement_pending` until the payment
  expires, because the chain cannot tell it apart from one still
  propagating.

## EVM settlement trade-offs

- Stage 1 EVM settlement never rebroadcasts or fee-bumps. If the chain's
  base fee rises beyond a signed transaction's cap, that transaction can be
  stuck until the payment expires, and later transactions of the same
  facilitator account can queue behind it. Operators should configure
  several settlement accounts and conservative fee caps.
- Nonce recovery reuses a nonce only when the node certainly rejected its
  transaction or after the signed-never-sent reclaim delay. Reuse makes the
  older signed bytes impossible to mine; the old ledger record can still
  answer `settlement_pending` until the payment validity window ends. This
  is deliberate: it prevents permanent account nonce gaps without allowing
  two different transactions for one payment to land.

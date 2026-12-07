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

## Settlement de-duplication

A confirmed payment delivers once. Success goes to its claimant only — the
resource server's idempotency key for that paid request — or, for a keyless
reservation, to the single call whose ledger completion stored the outcome.
Every other caller receives `duplicate_settlement` with the transaction
reference once that reference is known.

A buyer repeating a request after losing the seller's response receives a
402 `duplicate_settlement` answer whose `PAYMENT-RESPONSE` carries the
transaction reference. The protocol does not give at-least-once delivery of
the resource body; the transaction reference is the receipt, and matching
that receipt to honour a purchase whose delivery was lost is the seller's
remedy.

A party that obtains a `PAYMENT-SIGNATURE` before the seller settles it can
claim it first under its own key. The seller then sees
`duplicate_settlement`: there is no double delivery, but this delivery is
lost and the buyer still has the transaction reference. A call that finds
the key reserved with nothing recorded receives `duplicate_settlement`
even when it carries the reservation's own key; that narrow window is
accepted. A keyless call whose outcome write fails answers
`settlement_pending`.

## Durable settlement ledger

`r402-ledger-sqlite` keeps reservations, recorded transactions and outcomes
in one SQLite file so a facilitator stays correct across restarts and
across processes on one host. The file holds settlement keys, lease
tokens, claimant keys, transaction references, payers and outcomes; never
payloads, signatures or signed transactions. Every row is strictly
decoded and a malformed row fails closed for its key, but a well-formed
row is trusted: whoever can write the file can make the facilitator refuse
payments, replay a forged outcome, or forget a recorded transaction and
settle that payment again. Give the file and its directory to the
facilitator's user only. Every storage failure (lock held
past the busy timeout, read-only, full or corrupt file, a full queue, a
stopped writer thread) answers `LedgerError::Unavailable` and the
settlement driver refuses to proceed. Durability relies on `fsync`: on
macOS it does not flush the drive cache, so power-loss durability holds on
Linux deployments. Several hosts must not share the file (network file
systems break SQLite's locking).

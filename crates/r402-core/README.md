# r402-core

`r402-core` — sans-IO core of the x402 v2 payment protocol.

The closed set of v2 wire types with strict serialisation and bounded
decoding, CAIP-2 network identifiers, atomic amounts and seller price
parsing, the base64 header codec, the error-code table, payment flows,
the extension merge rule, the three mechanism traits and the settlement
state machine with its ledger trait and an in-memory ledger. The state
machine records the transaction reference in the ledger before anything
is sent (write-ahead), so a crash after the send never loses a payment
and no payment is ever sent twice. Optional claimant keys make a
confirmed outcome available only to the request that owns the settlement,
while every other caller receives `duplicate_settlement` with its
transaction reference.

No async runtime, no HTTP, no system clock and no randomness: time
arrives through `time::Clock` and `time::Sleeper`, randomness through
`entropy::Entropy`, tasks are spawned through `settle::Spawn`, and the
crate builds for `wasm32-unknown-unknown`. The optional `getrandom`
feature provides `entropy::OsEntropy`; on `wasm32-unknown-unknown` the
final binary selects `getrandom`'s backend (for example its `wasm_js`
feature), and core never selects one. Protocol version 1 is not
implemented.

Decoding a `PAYMENT-RESPONSE` header value:

```rust
use r402_core::header;
use r402_core::wire::SettleResponse;

let value = "eyJzdWNjZXNzIjp0cnVlLCJ0cmFuc2FjdGlvbiI6IjB4YWJjIiwibmV0d29yayI6ImVpcDE1NTo4NDUzMiJ9";
let response: SettleResponse = header::decode(value)?;
assert!(response.success);
assert_eq!(response.network.as_str(), "eip155:84532");
```

## License

Licensed under either of MIT or Apache-2.0 at your option.

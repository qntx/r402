# r402-svm

`r402-svm` — the Solana `exact` payment mechanism for x402.

This crate contains the pure layer of the mechanism: wire shapes,
fixed Solana program layouts, canonical transaction decoding, static
Path 1 inspection, simulation-based Path 2 smart-wallet verification,
ledger-bound post-settlement reconciliation, and the provider/submitter/signer
traits. Legacy and version-0 messages are accepted by inspection.
Version-0 address lookup tables are resolved before inspection so account
references use runtime key order. Version-1 transactions are rejected
before path selection.

The `rpc` feature reads with bounded endpoint failover. Sends are never
retried on one endpoint, but identical signed transaction bytes are
rebroadcast to later endpoints after uncertain outcomes; the transaction
signature and recent-blockhash deduplication rules make that rebroadcast
safe, while a definitive refusal remains terminal before any uncertainty.
Smart-wallet and static ALT payments require same-chain transaction history.
Providers return verified message hashes, execution slots and ordered keys.
Retries reuse the initial admission path and terms across configuration changes.
Unknown signatures remain pending after blockhash expiry and restart.

## License

Licensed under either of MIT or Apache-2.0 at your option.

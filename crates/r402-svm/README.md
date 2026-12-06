# r402-svm

`r402-svm` — the Solana `exact` payment mechanism for x402.

This stage contains the pure layer of the mechanism: wire shapes,
fixed Solana program layouts, canonical transaction decoding, static
Path 1 inspection, and the provider/submitter/signer traits. Path 2
smart-wallet verification and version-1 transaction construction are
not in this stage. Legacy and version-0 messages are accepted by
inspection; address lookup tables are rejected because this layer does
not resolve them.

## License

Licensed under either of MIT or Apache-2.0 at your option.

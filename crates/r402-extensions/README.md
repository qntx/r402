# r402-extensions

Wire types, merge participation and validation of x402 protocol extensions,
one cargo feature per extension. Depends on `r402-core` only; all chain
behaviour lives in the mechanism crates.

- `eip2612-gas` — the `eip2612GasSponsoring` extension: gasless Permit2
  approval for EIP-2612 tokens, settled atomically through the canonical
  proxy's `settleWithPermit`.

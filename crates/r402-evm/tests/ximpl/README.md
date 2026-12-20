# Cross-implementation EVM vectors

The offline vectors in this directory compare r402 with the upstream
TypeScript EVM implementation. They use fixed keys, fixed deterministic
randomness and a fixed clock of Unix time 10000. The generation environment
was Node.js `v22.23.5` (upstream CI pins Node 22) and pnpm `11.1.1` (upstream
`packageManager`).

## Exact vectors

`ximpl.cjs` drives the upstream TypeScript exact-EVM implementation at commit
`6db240ae6b70fd8b5bc9eb02b9224c53a9d664da` (`@x402/core` and `@x402/evm`
2.34.0).

To reproduce the upstream build in a copy of the upstream repository:

```sh
git clone --shared --no-checkout ~/Desktop/qntx/x402-research/x402 /tmp/x402-ximpl
cd /tmp/x402-ximpl
git checkout 6db240ae6b70fd8b5bc9eb02b9224c53a9d664da
cd typescript
npx -y -p node@22.23.5 -p pnpm@11.1.1 pnpm install --frozen-lockfile
npx -y -p node@22.23.5 -p pnpm@11.1.1 pnpm --filter @x402/core --filter @x402/evm build
```

Then regenerate the TypeScript vectors and the upstream verification results:

```sh
cd crates/r402-evm/tests/ximpl
npx -y node@22.23.5 ximpl.cjs \
  --evm-package /tmp/x402-ximpl/typescript/packages/mechanisms/evm \
  --rust-input rust-payloads.json \
  --ts-output ts-payloads.json \
  --results-output upstream-results.json
```

The verification path is the real upstream `@x402/evm`
`ExactEvmScheme.verify`, not a reimplementation. Its `FacilitatorEvmSigner` is
an offline deterministic stub: the payer has no code, token/proxy contracts
exist, simulations succeed, balances and allowances are sufficient, and permit
nonces are unused. Signature verification still uses the upstream facilitator's
strict `verifyHashSignatureWithCode`/ecrecover path because the payer is an
EOA.

## Upto Permit2 vectors

`ximpl-upto.cjs` drives the upstream TypeScript upto-EVM implementation at the
pinned research commit `b2028c6ab75149c8baaf6bcb9195bbd74452bcdf` (`@x402/core`
and `@x402/evm` 2.34.0). Build that commit with the same pnpm commands shown
above, replacing the checkout commit, then run:

```sh
cd crates/r402-evm/tests/ximpl
npx -y node@22.23.5 ximpl-upto.cjs \
  --evm-package /tmp/x402-ximpl/typescript/packages/mechanisms/evm \
  --rust-input upto-rust-payloads.json \
  --ts-output upto-ts-payloads.json \
  --results-output upto-upstream-results.json
```

The verification path is the real upstream `@x402/evm`
`UptoEvmScheme.verify`. Its deterministic offline `FacilitatorEvmSigner` stub
answers the chain reads needed by verification—EOA payer code, existing token
and proxy contracts, sufficient balance and allowance, an unused Permit2 nonce
and a successful simulation—but never writes or waits for transactions. The
Rust tests additionally verify the TypeScript payload and settle it offline at
both the signed maximum and a partial amount, proving the receipt amount from
the strict upto Permit2 receipt shape.

## Upto EIP-3009 vectors: none exist

No cross-implementation vectors cover the upto EIP-3009 asset-transfer
method because no upstream SDK implements it at the pin. The TypeScript
upto server scheme hardcodes `assetTransferMethod: "permit2"`
(`typescript/packages/mechanisms/evm/src/upto/server/scheme.ts:118,144`)
and its README states "Uses **Permit2** exclusively (no EIP-3009 path)";
the Go implementation is identical
(`go/mechanisms/evm/upto/server/scheme.go:32,38,121`). With no reference
implementation to compare against, the upto EIP-3009 behaviour is instead
pinned by the wire-type unit vectors, the anvil chain tests against the
canonical proxy built from the pinned reference source, and the mixed
permit2/eip3009 differential schedules.

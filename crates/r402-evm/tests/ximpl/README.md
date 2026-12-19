# Cross-implementation exact-EVM vectors

`ximpl.cjs` drives the upstream TypeScript exact-EVM implementation at commit
`6db240ae6b70fd8b5bc9eb02b9224c53a9d664da` (`@x402/core` and `@x402/evm`
2.34.0). It uses fixed keys, fixed deterministic randomness and a fixed clock
of Unix time 10000.

The generation environment used for the committed files was:

- Node.js `v22.23.5` (upstream CI pins Node 22)
- pnpm `11.1.1` (upstream `packageManager`)
- upstream commit `6db240ae6b70fd8b5bc9eb02b9224c53a9d664da`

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

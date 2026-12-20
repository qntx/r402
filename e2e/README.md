# Upstream x402 e2e registration

This directory mirrors the upstream x402 harness layout for the Rust SDK.

## What runs now

`./e2e/smoke.sh` runs one shared fake/EVM/SVM process structure:

- `facilitators/rust`: `/verify`, `/settle`, `/supported`, `/health`, `/close`;
- `servers/rust/http/axum`: a priced `GET /protected` exact endpoint and, for
  EVM, the `GET /upto/evm/permit2` and `GET /upto/evm/eip3009` upto
  endpoints, plus `/health` and `/close`;
- `clients/rust/http/reqwest`: a one-shot buyer.

`R402_E2E_MECHANISM` selects the mechanism family: `fake` (the default),
`evm`, or `svm`. `R402_E2E_SCHEME` selects `exact` (the default) or `upto`;
upto is available only for EVM. Any other value exits non-zero. Component
ports are selected from 18531–18549. Logs, balances and `summary.txt` are
written to
`${R402_E2E_LOG_DIR:-target/e2e-smoke/$R402_E2E_MECHANISM-$R402_E2E_SCHEME}`.

The smoke validates the readiness strings, JSON health responses, graceful
`POST /close`, the compact client JSON result line, a successful payment
receipt, the expected network, and a non-empty transaction. Real chains also
record balances before and after and verify exact token deltas on chain. The
upto smoke additionally requires the receipt amount to be the partial charge.

## Solana smoke

`R402_E2E_MECHANISM=svm bash e2e/smoke.sh` uses a local
`solana-test-validator`. Set `R402_SOLANA_TEST_VALIDATOR` to the pinned Agave
binary; `solana`, `solana-keygen` and `spl-token` are read from the same
directory. The validator uses RPC port 18500, faucet 18502, gossip 18503 and
dynamic ports 18504–18530.

For the Rust validator-backed tests, an explicitly set non-empty
`R402_SOLANA_TEST_VALIDATOR` is a requirement: a missing binary panics
rather than skipping. CI's `svm-chain` job sets the pinned path for the
chain tests, this smoke and the live TypeScript SVM interop test.

Environment names:

- facilitator: `SVM_NETWORK`, `SVM_RPC_URL`, `FACILITATOR_SVM_PRIVATE_KEY`;
- server: `SVM_NETWORK`, `SERVER_SVM_ADDRESS`, optional `SVM_ASSET` and
  `SVM_AMOUNT` (default 1000);
- client: `SVM_RPC_URL`, `CLIENT_SVM_PRIVATE_KEY`, optional `SVM_NETWORK` (derived from the RPC's genesis hash when absent).

## EVM smoke

`R402_E2E_MECHANISM=evm bash e2e/smoke.sh` uses `anvil` and `cast` from the
pinned Foundry toolchain. It creates fresh keys, funds them with anvil test
RPCs, deploys the committed `TestUSDC` fixture, mints to the client and
settles 1000 atomic units through the exact endpoint.

`R402_E2E_MECHANISM=evm R402_E2E_SCHEME=upto bash e2e/smoke.sh` additionally
deploys canonical Permit2, `x402UptoPermit2Proxy` and
`x402UptoERC3009Proxy` through the CREATE2 deployer, approves Permit2 for
the client, advertises a 2000-unit maximum and settles the harness's
1000-unit partial charge. `R402_E2E_UPTO_METHOD` selects `permit2` (the
default) or `eip3009`; the method picks the `/upto/evm/permit2` or
`/upto/evm/eip3009` endpoint, which advertises that asset transfer method.

Environment names:

- facilitator: `EVM_NETWORK`, `EVM_RPC_URL`, `FACILITATOR_EVM_PRIVATE_KEY`;
- server: `EVM_NETWORK`, `SERVER_EVM_ADDRESS`, optional `EVM_ASSET`,
  `EVM_ASSET_NAME`, `EVM_ASSET_VERSION`, `EVM_PERMIT2_ASSET` and `EVM_AMOUNT`
  (default 1000);
- client: `CLIENT_EVM_PRIVATE_KEY`.

Keys are passed only through child-process environments. The Rust examples
read them into zeroizing strings and never print them.

## Upstream harness registration

`e2e/upstream-matrix.sh /path/to/x402` installs the Rust component launchers
and config into a local upstream checkout, registers `rust` for
`/upto/evm/permit2`, widens the harness language unions, and applies the
test-only approval-script narrowing needed for a custom local token. The
script edits that checkout in place; use a disposable or lane-specific
upstream worktree. Gas-sponsoring upto rows remain registered only for the
SDKs that implement those extensions.

After the upstream workspace is installed, the Rust Permit2 row is:

```sh
cd /path/to/x402/e2e
pnpm test --testnet --schemes=upto --assetTransferMethod=permit2 \
  --sdks=rust --servers=rust/http/axum --clients=rust/http/reqwest \
  --facilitators=rust
```

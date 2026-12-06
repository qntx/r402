# Upstream x402 e2e registration

This directory mirrors the upstream x402 harness layout for the Rust SDK.

## What runs now

`./e2e/smoke.sh` runs the three Rust components against each other with the
fake test mechanism on loopback ports selected from 18400–18449:

- `facilitators/rust`: `/verify`, `/settle`, `/supported`, `/health`, `/close`;
- `servers/rust/http/axum`: a priced `GET /protected`, `/health`, `/close`;
- `clients/rust/http/reqwest`: a one-shot buyer.

The smoke validates the upstream process contract: the readiness strings
`Facilitator listening` and `Server listening`, JSON health responses with a
`status` field, graceful `POST /close`, and exactly one compact client JSON
line containing `success`, `data`, `status_code`, and `payment_response` as the
first line beginning with `{`.

The fake mechanism is selected by `R402_E2E_MECHANISM=fake` (the default) and
uses network `fake:1`. `R402_E2E_MECHANISM=svm` selects the Solana `exact`
mechanism; any other family exits non-zero with
`mechanism family not available in this build`.

## Real-chain smoke: Solana

`./e2e/svm-smoke.sh` runs the same three components against a local
`solana-test-validator` (the pinned Agave v4.4.2 binary, passed as
`R402_SOLANA_TEST_VALIDATOR`; `solana`, `solana-keygen` and `spl-token` are
taken from the same directory). The script creates a 6-decimals SPL mint,
funds a client token account, settles `SVM_AMOUNT` (default 1000) atomic
units through the facilitator with the fee payer submitting, and asserts the
exact token deltas of the client and merchant accounts. The network is
`solana:<first 32 chars of the genesis hash>`, the CAIP-2 form the mechanism
expects.

The svm selection uses the upstream e2e environment names:

- facilitator: `SVM_NETWORK`, `SVM_RPC_URL`, `FACILITATOR_SVM_PRIVATE_KEY`
  (base58 keypair);
- server: `SVM_NETWORK`, `SERVER_SVM_ADDRESS` (payTo), plus the r402-specific
  `SVM_ASSET` (mint; falls back to the network's default USDC when one is
  known) and `SVM_AMOUNT` (atomic units, default 1000);
- client: `SVM_RPC_URL`, `CLIENT_SVM_PRIVATE_KEY` (base58 keypair).

Keys never leave the process environment: the examples read them into
zeroizing buffers and never print them, and the smoke passes them only
through the environment of the child processes.

## What needs upstream harness edits

Discovery by the upstream TypeScript harness needs the edits listed in the
research dossier `e2e-integration.md` §7: add `rust` to `LANGUAGES`, widen the
catalog `SdkId` union, update route SDK lists, and teach `setup.sh` (or the
component hooks) how to build Rust components. The component-local `run.sh`
files and `test.config.json` files are already present here.

## What waits for mechanism lanes

The SVM lane settles on a local validator through `e2e/svm-smoke.sh`; the EVM
lane still waits for the stage-1b mechanism crates. Catalog routes against
public testnets additionally wait for funded testnet keys.

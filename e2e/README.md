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
uses network `fake:1`. Any real mechanism family exits non-zero with
`mechanism family not available in this build (stage 1b/1c)`.

## What needs upstream harness edits

Discovery by the upstream TypeScript harness needs the edits listed in the
research dossier `e2e-integration.md` §7: add `rust` to `LANGUAGES`, widen the
catalog `SdkId` union, update route SDK lists, and teach `setup.sh` (or the
component hooks) how to build Rust components. The component-local `run.sh`
files and `test.config.json` files are already present here.

## What waits for mechanism lanes

Every real catalog route waits for the EVM/SVM mechanism lanes of stage 1b/1c
and for funded testnet keys. Until those lanes exist, the declared EVM/SVM
capabilities in `test.config.json` describe the intended upstream registration
surface, not executable settlement support in this build.

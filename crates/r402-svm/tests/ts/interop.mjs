// TypeScript x402 exact-SVM interop harness.
//
// Exact invocation used by crates/r402-svm/tests/ts_interop.rs:
//   cd "$R402_TS_INTEROP_DIR" && \
//   NODE_PATH="$R402_TS_INTEROP_DIR/node_modules" \
//   node "$R402_SVM_REPO/crates/r402-svm/tests/ts/interop.mjs" <input.json >output.json
//
// Pinned reference environment: node 26.14.0, pnpm 11.1.1,
// @x402/svm 2.34.0 at x402 6db240ae6b70fd8b5bc9eb02b9224c53a9d664da,
// @solana/kit 8.4.0. The workspace is resolved through its own
// packages/mechanisms/svm/package.json so @x402/svm uses package self-reference
// and its pnpm dependency closure rather than any globally installed package.
// The Rust test skips only while R402_TS_INTEROP_DIR is unset; once set, it
// must name this upstream TypeScript workspace. CI sets it in svm-chain after
// building the pinned workspace above.

import { createRequire } from "node:module";
import { join } from "node:path";
import process from "node:process";

const workspace = process.env.R402_TS_INTEROP_DIR ?? process.cwd();
const require = createRequire(join(workspace, "packages/mechanisms/svm/package.json"));

const { toClientSvmSigner, toFacilitatorSvmSigner } = require("@x402/svm");
const { ExactSvmScheme: ClientExactSvmScheme } = require("@x402/svm/exact/client");
const { ExactSvmScheme: FacilitatorExactSvmScheme } = require("@x402/svm/exact/facilitator");
const { createKeyPairSignerFromBytes } = require("@solana/kit");

function fail(error) {
  console.error(error?.stack ?? String(error));
  process.exit(1);
}

async function readInput() {
  const chunks = [];
  for await (const chunk of process.stdin) {
    chunks.push(chunk);
  }
  return JSON.parse(Buffer.concat(chunks).toString("utf8"));
}

function keypair(bytes) {
  return createKeyPairSignerFromBytes(new Uint8Array(bytes));
}

function json(value) {
  return JSON.stringify(value, (_key, item) => (typeof item === "bigint" ? item.toString() : item));
}

async function clientMode(input) {
  const signer = toClientSvmSigner(await keypair(input.buyerKeypair));
  const client = new ClientExactSvmScheme(signer, { rpcUrl: input.rpcUrl });
  const payloads = [];
  for (const requirements of input.requirements) {
    payloads.push(await client.createPaymentPayload(2, requirements));
  }
  return { payloads };
}

async function verifyMode(input) {
  const signer = await keypair(input.feePayerKeypair);
  const facilitatorSigner = toFacilitatorSvmSigner(signer, { defaultRpcUrl: input.rpcUrl });
  const facilitator = new FacilitatorExactSvmScheme(facilitatorSigner);
  const results = [];
  for (const item of input.cases) {
    results.push(await facilitator.verify(item.payload, item.requirements));
  }
  return { results };
}

try {
  const input = await readInput();
  const output =
    input.mode === "client"
      ? await clientMode(input)
      : input.mode === "verify"
        ? await verifyMode(input)
        : null;
  if (!output) {
    throw new Error(`unknown mode: ${input.mode}`);
  }
  process.stdout.write(`${json(output)}\n`);
} catch (error) {
  fail(error);
}

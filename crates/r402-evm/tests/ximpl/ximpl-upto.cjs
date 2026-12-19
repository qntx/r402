#!/usr/bin/env node
// Cross-implementation upto-EVM vector generator/checker.
// This script is intentionally dependency-free; it loads the already built
// upstream @x402/evm package from --evm-package.

const fs = require("node:fs");
const path = require("node:path");
const { createRequire } = require("node:module");

function arg(name, fallback) {
  const index = process.argv.indexOf(`--${name}`);
  return index >= 0 ? process.argv[index + 1] : fallback;
}

const here = __dirname;
const evmPackage = arg("evm-package", process.env.X402_EVM_PACKAGE);
if (!evmPackage) {
  throw new Error("pass --evm-package /path/to/typescript/packages/mechanisms/evm");
}
const rustInput = path.resolve(arg("rust-input", path.join(here, "upto-rust-payloads.json")));
const tsOutput = path.resolve(arg("ts-output", path.join(here, "upto-ts-payloads.json")));
const resultsOutput = path.resolve(
  arg("results-output", path.join(here, "upto-upstream-results.json")),
);

const upstreamRequire = createRequire(path.join(evmPackage, "package.json"));
const { privateKeyToAccount } = upstreamRequire("viem/accounts");
const clientModule = require(path.join(evmPackage, "dist/cjs/upto/client/index.js"));
const facilitatorModule = require(path.join(evmPackage, "dist/cjs/upto/facilitator/index.js"));

const FIXED_CLOCK_SECONDS = 10_000;
const FIXED_KEY = `0x${"0".repeat(62)}02`;
const FIXED_FACILITATOR_KEY = `0x${"0".repeat(62)}03`;
const ASSET = "0x036CbD53842c5426634e7929541eC2318f3dCF7e";
const PAY_TO = "0x209693Bc6afc0C5328bA36FaF03C514EF312287C";
const PERMIT2 = "0x000000000022D473030F116dDEE9F6B43aC78BA3";

// The upstream client intentionally uses wall-clock time and cryptographic
// randomness. Pin both in this process so the committed vectors are stable.
Date.now = () => FIXED_CLOCK_SECONDS * 1000;
let randomFill = 0x70;
Object.defineProperty(globalThis.crypto, "getRandomValues", {
  configurable: true,
  value(array) {
    array.fill(randomFill);
    randomFill += 1;
    return array;
  },
});

const facilitatorAccount = privateKeyToAccount(FIXED_FACILITATOR_KEY);
const FACILITATOR = facilitatorAccount.address;

function requirements() {
  return {
    scheme: "upto",
    network: "eip155:84532",
    asset: ASSET,
    amount: "10000",
    payTo: PAY_TO,
    maxTimeoutSeconds: 60,
    extra: {
      assetTransferMethod: "permit2",
      facilitatorAddress: FACILITATOR,
    },
  };
}

function fullPayload(result, accepted) {
  return {
    x402Version: result.x402Version,
    accepted,
    payload: result.payload,
  };
}

function stableWrite(file, value) {
  fs.writeFileSync(file, `${JSON.stringify(value, null, 2)}\n`);
}

function deterministicFacilitatorSigner(payer) {
  const payerLower = payer.toLowerCase();
  return {
    getAddresses() {
      return [FACILITATOR];
    },
    async getCode({ address }) {
      // The payer is an EOA. Token/proxy contracts exist so the upstream
      // facilitator reaches its normal simulation path.
      return address.toLowerCase() === payerLower ? "0x" : "0x01";
    },
    async readContract({ functionName }) {
      switch (functionName) {
        case "settle":
          return undefined;
        case "allowance":
        case "balanceOf":
          return 10_000n;
        case "nonceBitmap":
          return 0n;
        case "PERMIT2":
          return PERMIT2;
        default:
          return undefined;
      }
    },
    async verifyTypedData() {
      throw new Error("the EOA test path must use local ecrecover, not verifyTypedData");
    },
    async writeContract() {
      throw new Error("verification must not write");
    },
    async sendTransaction() {
      throw new Error("verification must not write");
    },
    async waitForTransactionReceipt() {
      throw new Error("verification must not wait for receipts");
    },
  };
}

async function main() {
  const account = privateKeyToAccount(FIXED_KEY);
  const client = new clientModule.UptoEvmScheme(account);
  const accepted = requirements();
  const result = await client.createPaymentPayload(2, accepted);
  const generated = [
    {
      id: "ts-upto-permit2",
      method: "permit2",
      paymentPayload: fullPayload(result, accepted),
      requirements: accepted,
    },
  ];

  const tsVectors = {
    metadata: {
      upstreamCommit: "b2028c6ab75149c8baaf6bcb9195bbd74452bcdf",
      upstreamPackages: { "@x402/core": "2.34.0", "@x402/evm": "2.34.0" },
      node: process.version,
      fixedClockSeconds: FIXED_CLOCK_SECONDS,
      fixedKey: FIXED_KEY,
      fixedFacilitatorKey: FIXED_FACILITATOR_KEY,
      deterministicRandomBytes: ["0x70 repeated 32 times"],
    },
    payloads: generated,
  };
  stableWrite(tsOutput, tsVectors);

  const rustVectors = JSON.parse(fs.readFileSync(rustInput, "utf8"));
  const results = [];
  for (const entry of rustVectors.payloads) {
    const paymentPayload = entry.paymentPayload;
    const payer = paymentPayload.payload.permit2Authorization?.from;
    const facilitator = new facilitatorModule.UptoEvmScheme(
      deterministicFacilitatorSigner(payer),
    );
    const response = await facilitator.verify(paymentPayload, entry.requirements);
    results.push({
      id: entry.id,
      valid: response.isValid,
      invalidReason: response.invalidReason ?? null,
      invalidMessage: response.invalidMessage ?? null,
      payer: response.payer ?? null,
    });
  }
  stableWrite(resultsOutput, {
    metadata: {
      upstreamCommit: tsVectors.metadata.upstreamCommit,
      verificationPath:
        "@x402/evm UptoEvmScheme.verify with a deterministic offline FacilitatorEvmSigner stub",
      node: process.version,
      fixedClockSeconds: FIXED_CLOCK_SECONDS,
    },
    results,
  });
}

main().catch(error => {
  console.error(error);
  process.exitCode = 1;
});

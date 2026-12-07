#!/usr/bin/env node
// Cross-implementation exact-EVM vector generator/checker.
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
const rustInput = path.resolve(arg("rust-input", path.join(here, "rust-payloads.json")));
const tsOutput = path.resolve(arg("ts-output", path.join(here, "ts-payloads.json")));
const resultsOutput = path.resolve(
  arg("results-output", path.join(here, "upstream-results.json")),
);

const upstreamRequire = createRequire(path.join(evmPackage, "package.json"));
const { privateKeyToAccount } = upstreamRequire("viem/accounts");
const clientModule = require(path.join(evmPackage, "dist/cjs/exact/client/index.js"));
const facilitatorModule = require(path.join(evmPackage, "dist/cjs/exact/facilitator/index.js"));

const FIXED_CLOCK_SECONDS = 10_000;
const FIXED_KEY = `0x${"0".repeat(62)}02`;
const ASSET = "0x036CbD53842c5426634e7929541eC2318f3dCF7e";
const PAY_TO = "0x209693Bc6afc0C5328bA36FaF03C514EF312287C";
const PERMIT2 = "0x000000000022D473030F116dDEE9F6B43aC78BA3";
const EXACT_PERMIT2_PROXY = "0x402085c248EeA27D92E8b30b2C58ed07f9E20001";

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

function requirements(method) {
  return {
    scheme: "exact",
    network: "eip155:84532",
    asset: ASSET,
    amount: "10000",
    payTo: PAY_TO,
    maxTimeoutSeconds: 60,
    extra: {
      assetTransferMethod: method,
      name: "USDC",
      version: "2",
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
      return ["0x000000000000000000000000000000000000fAc1"];
    },
    async getCode({ address }) {
      // The payer is an EOA. Token/proxy contracts exist so the upstream
      // facilitator reaches its normal simulation path.
      return address.toLowerCase() === payerLower ? "0x" : "0x01";
    },
    async readContract({ functionName }) {
      switch (functionName) {
        case "transferWithAuthorization":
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
  const client = new clientModule.ExactEvmScheme(account);
  const eip3009Requirements = requirements("eip3009");
  const permit2Requirements = requirements("permit2");
  const generated = [];
  for (const [id, method, accepted] of [
    ["ts-eip3009", "eip3009", eip3009Requirements],
    ["ts-permit2", "permit2", permit2Requirements],
  ]) {
    const result = await client.createPaymentPayload(2, accepted);
    generated.push({
      id,
      method,
      paymentPayload: fullPayload(result, accepted),
      requirements: accepted,
    });
  }

  const tsVectors = {
    metadata: {
      upstreamCommit: "ab40a491a32de8378f86017e680190c52ebb6bfb",
      upstreamPackages: { "@x402/core": "2.33.0", "@x402/evm": "2.33.0" },
      node: process.version,
      fixedClockSeconds: FIXED_CLOCK_SECONDS,
      fixedKey: FIXED_KEY,
      deterministicRandomBytes: ["0x70 repeated 32 times", "0x71 repeated 32 times"],
    },
    payloads: generated,
  };
  stableWrite(tsOutput, tsVectors);

  const rustVectors = JSON.parse(fs.readFileSync(rustInput, "utf8"));
  const results = [];
  for (const entry of rustVectors.payloads) {
    const paymentPayload = entry.paymentPayload;
    const payer = paymentPayload.payload.authorization?.from
      ?? paymentPayload.payload.permit2Authorization?.from;
    const facilitator = new facilitatorModule.ExactEvmScheme(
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
        "@x402/evm ExactEvmScheme.verify with a deterministic offline FacilitatorEvmSigner stub",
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

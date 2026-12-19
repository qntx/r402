#!/usr/bin/env bash
# Install the r402 harness components into a local upstream x402 checkout and
# register Rust for the base upto/EVM/Permit2 catalog route.
set -euo pipefail

ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
UPSTREAM="${1:-${X402_REPO:-}}"
if [ -z "$UPSTREAM" ]; then
  echo "usage: $0 /path/to/x402" >&2
  echo "   or: X402_REPO=/path/to/x402 $0" >&2
  exit 2
fi
UPSTREAM="$(cd -- "$UPSTREAM" && pwd)"
E2E="$UPSTREAM/e2e"
for path in \
  "$E2E/src/component.ts" \
  "$E2E/src/mechanisms.ts" \
  "$E2E/src/cli/args.ts" \
  "$E2E/config/mechanisms_evm.json"; do
  [ -f "$path" ] || { echo "missing upstream harness file: $path" >&2; exit 1; }
done

python3 - "$E2E" <<'PY'
import json
import sys
from pathlib import Path

root = Path(sys.argv[1])


def replace_once(relative, old, new):
    path = root / relative
    text = path.read_text()
    if new in text:
        return
    if old not in text:
        raise SystemExit(f"{relative}: expected text not found")
    path.write_text(text.replace(old, new, 1))


replace_once(
    "src/component.ts",
    "const LANGUAGES = new Set(['typescript', 'go', 'python']);",
    "const LANGUAGES = new Set(['typescript', 'go', 'python', 'rust']);",
)
replace_once(
    "src/mechanisms.ts",
    "export type SdkId = 'typescript' | 'python' | 'go';",
    "export type SdkId = 'typescript' | 'python' | 'go' | 'rust';",
)
replace_once(
    "src/cli/args.ts",
    "--sdk=<list>               SDK languages: ts, go, python (aliases: typescript, py)",
    "--sdk=<list>               SDK languages: ts, go, python, rust (aliases: typescript, py)",
)

# The upstream approval helper enumerates hard-coded Base tokens before it
# applies its explicit token filter. On the local anvil matrix those canonical
# token addresses do not exist, so narrow the scan before any contract reads
# and represent an explicit custom token with the local six-decimal fixture.
replace_once(
    "scripts/permit2-approval.ts",
    """  // Display balance and allowance for all known tokens
  const tokenStates: { name: string; address: `0x${string}`; decimals: number; balance: bigint; allowance: bigint }[] = [];

  for (const token of Object.values(TOKENS)) {
""",
    """  const knownTokens = Object.values(TOKENS);
  const matchingTokens = filterAddress
    ? knownTokens.filter((token) => getAddress(token.address) === filterAddress)
    : knownTokens;
  const tokensToScan =
    filterAddress && matchingTokens.length === 0
      ? [{ address: filterAddress, decimals: 6, name: 'custom token' }]
      : matchingTokens;

  // Display balance and allowance for the tokens being processed
  const tokenStates: { name: string; address: `0x${string}`; decimals: number; balance: bigint; allowance: bigint }[] = [];

  for (const token of tokensToScan) {
""",
)

catalog_path = root / "config/mechanisms_evm.json"
catalog = json.loads(catalog_path.read_text())
route = catalog["routes"]["/upto/evm/permit2"]
if "rust" not in route["sdks"]:
    route["sdks"].append("rust")
catalog_path.write_text(json.dumps(catalog, indent=2) + "\n")
PY

install_component() {
  local source_dir="$1"
  local dest_dir="$2"
  mkdir -p "$dest_dir"
  cp "$source_dir/run.sh" "$source_dir/test.config.json" "$dest_dir/"
  python3 - "$dest_dir/run.sh" "$ROOT" <<'PY'
import sys
from pathlib import Path

path = Path(sys.argv[1])
root = sys.argv[2]
lines = path.read_text().splitlines()
for index, line in enumerate(lines):
    if line.startswith("R402_REPO="):
        lines[index] = f'R402_REPO="${{R402_REPO:-{root}}}"'
        break
else:
    raise SystemExit(f"{path}: R402_REPO line not found")
path.write_text("\n".join(lines) + "\n")
PY
  chmod +x "$dest_dir/run.sh"
}

install_component \
  "$ROOT/e2e/facilitators/rust" \
  "$E2E/facilitators/rust"
install_component \
  "$ROOT/e2e/servers/rust/http/axum" \
  "$E2E/servers/rust/http/axum"
install_component \
  "$ROOT/e2e/clients/rust/http/reqwest" \
  "$E2E/clients/rust/http/reqwest"

cat <<MSG
Rust upto components installed into $E2E
Registered route: /upto/evm/permit2
Gas-sponsoring upto rows remain TypeScript/Go/Python-only because r402 does not implement those extensions in this lane.

Run the Rust row with:
  cd "$E2E" && pnpm test --testnet --schemes=upto --assetTransferMethod=permit2 --sdks=rust --servers=rust/http/axum --clients=rust/http/reqwest --facilitators=rust
MSG

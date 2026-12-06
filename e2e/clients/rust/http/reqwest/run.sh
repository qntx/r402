#!/usr/bin/env bash
set -euo pipefail
SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
R402_REPO="${R402_REPO:-$(cd -- "$SCRIPT_DIR/../../../../.." && pwd)}"
exec cargo run -q --manifest-path "$R402_REPO/Cargo.toml" -p r402-conformance --example e2e_client

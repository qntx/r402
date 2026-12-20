#!/bin/sh
set -eu
cd "$(dirname "$0")"
mkdir -p artefacts
"$HOME/.foundry/bin/forge" build --use 0.8.24
for contract in TestUSDC TestUSDCPermit TestWallet TestWalletFactory; do
    jq -r '.bytecode.object' "out/$contract.sol/$contract.json" > "artefacts/$contract.hex"
done

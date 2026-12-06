#!/usr/bin/env bash
# Real-chain e2e smoke: solana-test-validator, the Rust facilitator, server
# and client with R402_E2E_MECHANISM=svm, settling USDC-like SPL tokens.
set -euo pipefail
ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

VALIDATOR_BIN="${R402_SOLANA_TEST_VALIDATOR:?R402_SOLANA_TEST_VALIDATOR is required (path to the pinned Agave v4.4.2 solana-test-validator)}"
BIN_DIR="$(cd -- "$(dirname -- "$VALIDATOR_BIN")" && pwd)"
SOLANA="$BIN_DIR/solana"
KEYGEN="$BIN_DIR/solana-keygen"
SPL_TOKEN="$BIN_DIR/spl-token"
for tool in "$SOLANA" "$KEYGEN" "$SPL_TOKEN"; do
  [ -x "$tool" ] || { echo "missing tool: $tool" >&2; exit 1; }
done

RPC_PORT=18500
FAUCET_PORT=18502
GOSSIP_PORT=18503
RPC_URL="http://127.0.0.1:$RPC_PORT"

pick_ports() {
  python3 - <<'PY'
import socket
ports = []
sockets = []
for port in range(18531, 18550):
    sock = socket.socket()
    try:
        sock.bind(("127.0.0.1", port))
    except OSError:
        sock.close()
        continue
    ports.append(port)
    sockets.append(sock)
    if len(ports) == 2:
        break
if len(ports) != 2:
    raise SystemExit("need two loopback ports free in 18531-18549")
print(*ports)
for sock in sockets:
    sock.close()
PY
}

rpc_call() {
  curl -fsS --max-time 5 -H 'content-type: application/json' \
    -d "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"$1\",\"params\":${2:-[]}}" "$RPC_URL"
}

wait_validator() {
  for _ in $(seq 1 240); do
    if ! kill -0 "$VALIDATOR_PID" 2>/dev/null; then
      echo "solana-test-validator exited before becoming healthy" >&2
      return 1
    fi
    if rpc_call getHealth >/dev/null 2>&1; then
      slot="$(rpc_call getSlot 2>/dev/null | python3 -c 'import json,sys; print(json.load(sys.stdin).get("result") or 0)' 2>/dev/null || echo 0)"
      if [ "${slot:-0}" -gt 0 ] 2>/dev/null; then
        return 0
      fi
    fi
    sleep 0.25
  done
  echo "solana-test-validator did not become healthy within 60 seconds" >&2
  return 1
}

wait_health() {
  local url="$1"
  for _ in $(seq 1 200); do
    if curl -fsS --max-time 1 "$url/health" 2>/dev/null | grep -q '"status"'; then
      return 0
    fi
    sleep 0.05
  done
  echo "health timeout: $url" >&2
  return 1
}

b58encode() {
  python3 - "$1" <<'PY'
import json, sys
data = bytes(json.load(open(sys.argv[1])))
alphabet = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz"
num = int.from_bytes(data, "big")
out = ""
while num:
    num, rem = divmod(num, 58)
    out = alphabet[rem] + out
for byte in data:
    if byte == 0:
        out = "1" + out
    else:
        break
print(out)
PY
}

WORK="$ROOT/target/e2e-svm-smoke"
LOG_DIR="${R402_SVM_SMOKE_LOG_DIR:-$ROOT/target/lane-logs/e2e-svm-smoke}"
rm -rf "$WORK"
mkdir -p "$WORK" "$LOG_DIR"
LEDGER="$WORK/ledger"

read -r FACILITATOR_PORT SERVER_PORT <<<"$(pick_ports)"

cargo build -q -p r402-conformance --examples

"$VALIDATOR_BIN" \
  --ledger "$LEDGER" \
  --reset \
  --quiet \
  --bind-address 127.0.0.1 \
  --rpc-port "$RPC_PORT" \
  --faucet-port "$FAUCET_PORT" \
  --gossip-port "$GOSSIP_PORT" \
  --dynamic-port-range 18504-18530 \
  --ticks-per-slot 32 \
  >"$LOG_DIR/validator.log" 2>&1 &
VALIDATOR_PID=$!
FACILITATOR_PID=""
SERVER_PID=""
cleanup() {
  cp "$WORK/ledger/validator.log" "$LOG_DIR/validator-full.log" 2>/dev/null || true
  [ -n "$FACILITATOR_PID" ] && kill "$FACILITATOR_PID" 2>/dev/null || true
  [ -n "$SERVER_PID" ] && kill "$SERVER_PID" 2>/dev/null || true
  kill "$VALIDATOR_PID" 2>/dev/null || true
  wait 2>/dev/null || true
}
trap cleanup EXIT

wait_validator

"$KEYGEN" new --no-bip39-passphrase --force -o "$WORK/fee-payer.json" >/dev/null
"$KEYGEN" new --no-bip39-passphrase --force -o "$WORK/client.json" >/dev/null
"$KEYGEN" new --no-bip39-passphrase --force -o "$WORK/merchant.json" >/dev/null
FEE_PAYER_ADDR="$("$KEYGEN" pubkey "$WORK/fee-payer.json")"
CLIENT_ADDR="$("$KEYGEN" pubkey "$WORK/client.json")"
MERCHANT_ADDR="$("$KEYGEN" pubkey "$WORK/merchant.json")"

cat > "$WORK/cli-config.yml" <<YAML
json_rpc_url: $RPC_URL
websocket_url: ""
keypair_path: $WORK/fee-payer.json
commitment: confirmed
YAML

"$SOLANA" -C "$WORK/cli-config.yml" airdrop 10 "$FEE_PAYER_ADDR" >/dev/null
"$SOLANA" -C "$WORK/cli-config.yml" airdrop 1 "$CLIENT_ADDR" >/dev/null

MINT="$("$SPL_TOKEN" -C "$WORK/cli-config.yml" create-token --decimals 6 --output json-compact   | python3 -c 'import json,sys; print(json.loads(sys.stdin.read().strip().splitlines()[-1])["commandOutput"]["address"])')"
[ -n "$MINT" ] || { echo "cannot parse mint address" >&2; exit 1; }

ata_of() {
  "$SPL_TOKEN" -C "$WORK/cli-config.yml" address --verbose --owner "$1" --token "$MINT" --output json-compact     | python3 -c 'import json,sys; print(json.loads(sys.stdin.read().strip().splitlines()[-1])["associatedTokenAddress"])'
}
CLIENT_ATA="$(ata_of "$CLIENT_ADDR")"
MERCHANT_ATA="$(ata_of "$MERCHANT_ADDR")"

"$SPL_TOKEN" -C "$WORK/cli-config.yml" create-account "$MINT" --owner "$CLIENT_ADDR" --fee-payer "$WORK/fee-payer.json" >/dev/null
"$SPL_TOKEN" -C "$WORK/cli-config.yml" mint "$MINT" 1 "$CLIENT_ATA" --mint-authority "$WORK/fee-payer.json" --fee-payer "$WORK/fee-payer.json" >/dev/null
"$SPL_TOKEN" -C "$WORK/cli-config.yml" create-account "$MINT" --owner "$MERCHANT_ADDR" --fee-payer "$WORK/fee-payer.json" >/dev/null

SVM_AMOUNT=1000
GENESIS="$("$SOLANA" -C "$WORK/cli-config.yml" genesis-hash)"
SVM_NETWORK="solana:${GENESIS:0:32}"

token_balance() {
  "$SPL_TOKEN" -C "$WORK/cli-config.yml" balance --address "$1" --output json-compact 2>/dev/null \
    | python3 -c 'import json,sys; print(json.loads(sys.stdin.read().strip().splitlines()[-1])["amount"])' 2>/dev/null \
    || echo 0
}
lamports() {
  "$SOLANA" -C "$WORK/cli-config.yml" balance "$1" --lamports | grep -oE '^[0-9]+' || echo 0
}

CLIENT_BEFORE="$(token_balance "$CLIENT_ATA")"
MERCHANT_BEFORE="$(token_balance "$MERCHANT_ATA")"
FEE_PAYER_SOL_BEFORE="$(lamports "$FEE_PAYER_ADDR")"
CLIENT_SOL_BEFORE="$(lamports "$CLIENT_ADDR")"

FEE_PAYER_B58="$(b58encode "$WORK/fee-payer.json")"
CLIENT_B58="$(b58encode "$WORK/client.json")"

R402_E2E_MECHANISM=svm PORT="$FACILITATOR_PORT" \
  SVM_NETWORK="$SVM_NETWORK" \
  SVM_RPC_URL="$RPC_URL" \
  FACILITATOR_SVM_PRIVATE_KEY="$FEE_PAYER_B58" \
  cargo run -q -p r402-conformance --example e2e_facilitator \
  >"$LOG_DIR/facilitator.log" 2>&1 &
FACILITATOR_PID=$!
R402_E2E_MECHANISM=svm PORT="$SERVER_PORT" \
  SVM_NETWORK="$SVM_NETWORK" \
  SERVER_SVM_ADDRESS="$MERCHANT_ADDR" \
  SVM_ASSET="$MINT" \
  SVM_AMOUNT="$SVM_AMOUNT" \
  FACILITATOR_URL="http://127.0.0.1:$FACILITATOR_PORT" \
  cargo run -q -p r402-conformance --example e2e_server \
  >"$LOG_DIR/server.log" 2>&1 &
SERVER_PID=$!

wait_health "http://127.0.0.1:$FACILITATOR_PORT"
wait_health "http://127.0.0.1:$SERVER_PORT"
grep -q 'Facilitator listening' "$LOG_DIR/facilitator.log"
grep -q 'Server listening' "$LOG_DIR/server.log"

set +e
R402_E2E_MECHANISM=svm \
RESOURCE_SERVER_URL="http://127.0.0.1:$SERVER_PORT" \
ENDPOINT_PATH=/protected \
SVM_RPC_URL="$RPC_URL" \
CLIENT_SVM_PRIVATE_KEY="$CLIENT_B58" \
  cargo run -q -p r402-conformance --example e2e_client \
  >"$LOG_DIR/client.log" 2>&1
CLIENT_RC=$?
set -e
LINE="$(grep '^{' "$LOG_DIR/client.log" | head -1 || true)"
CLIENT_AFTER="$(token_balance "$CLIENT_ATA")"
MERCHANT_AFTER="$(token_balance "$MERCHANT_ATA")"
FEE_PAYER_SOL_AFTER="$(lamports "$FEE_PAYER_ADDR")"
CLIENT_SOL_AFTER="$(lamports "$CLIENT_ADDR")"
echo "client line: $LINE" >"$LOG_DIR/balances.txt"
{
  echo "client token: $CLIENT_BEFORE -> $CLIENT_AFTER"
  echo "merchant token: $MERCHANT_BEFORE -> $MERCHANT_AFTER"
  echo "fee-payer lamports: $FEE_PAYER_SOL_BEFORE -> $FEE_PAYER_SOL_AFTER"
  echo "client lamports: $CLIENT_SOL_BEFORE -> $CLIENT_SOL_AFTER"
} >>"$LOG_DIR/balances.txt"
SIGNATURE=""
if [ -n "$LINE" ]; then
  SIGNATURE="$(printf '%s' "$LINE" | SVM_NETWORK_EXPECT="$SVM_NETWORK" python3 -c '
import json, os, sys
result = json.loads(sys.stdin.read())
assert result["success"] is True, result
assert result["status_code"] == 200, result
receipt = result["payment_response"]
assert receipt["success"] is True, result
assert receipt["network"] == os.environ["SVM_NETWORK_EXPECT"], receipt["network"]
assert receipt["transaction"], result
print(receipt["transaction"])
' 2>"$LOG_DIR/client-assert.err" || true)"
fi
if [ -z "$SIGNATURE" ]; then
  echo "client assertions failed:" >&2
  cat "$LOG_DIR/client-assert.err" >&2
  echo "client line: $LINE" >&2
  cat "$LOG_DIR/balances.txt" >&2
  exit 1
fi

"$SOLANA" -C "$WORK/cli-config.yml" confirm -v "$SIGNATURE" >"$LOG_DIR/confirm.log" 2>&1
grep -q 'Confirmed\|Finalized\|confirmed\|finalized' "$LOG_DIR/confirm.log"
! grep -q 'Transaction error\|failed' "$LOG_DIR/confirm.log"

python3 - "$CLIENT_BEFORE" "$CLIENT_AFTER" "$MERCHANT_BEFORE" "$MERCHANT_AFTER" "$SVM_AMOUNT" <<'PY'
import sys
client_before, client_after, merchant_before, merchant_after, amount = (int(x) for x in sys.argv[1:6])
assert merchant_after - merchant_before == amount, (merchant_before, merchant_after, amount)
assert client_before - client_after == amount, (client_before, client_after, amount)
PY

curl -fsS -X POST "http://127.0.0.1:$SERVER_PORT/close" >/dev/null
curl -fsS -X POST "http://127.0.0.1:$FACILITATOR_PORT/close" >/dev/null
wait "$SERVER_PID" 2>/dev/null || true
wait "$FACILITATOR_PID" 2>/dev/null || true
kill "$VALIDATOR_PID" 2>/dev/null || true
wait "$VALIDATOR_PID" 2>/dev/null || true
trap - EXIT

cat <<SUMMARY
svm smoke ok
  signature:            $SIGNATURE
  network:              $SVM_NETWORK
  mint:                 $MINT
  client token:         $CLIENT_BEFORE -> $CLIENT_AFTER (delta -$SVM_AMOUNT)
  merchant token:       $MERCHANT_BEFORE -> $MERCHANT_AFTER (delta +$SVM_AMOUNT)
  fee-payer lamports:   $FEE_PAYER_SOL_BEFORE -> $FEE_PAYER_SOL_AFTER
  client lamports:      $CLIENT_SOL_BEFORE -> $CLIENT_SOL_AFTER
  client_rc:            $CLIENT_RC
SUMMARY

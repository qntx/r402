b58encode() {
  python3 - "$1" <<'PY'
import json
import sys

data = bytes(json.load(open(sys.argv[1])))
alphabet = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz"
number = int.from_bytes(data, "big")
encoded = ""
while number:
    number, remainder = divmod(number, 58)
    encoded = alphabet[remainder] + encoded
for byte in data:
    if byte == 0:
        encoded = "1" + encoded
    else:
        break
print(encoded)
PY
}

rpc_call() {
  curl -fsS --max-time 5 -H 'content-type: application/json' \
    -d "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"$1\",\"params\":${2:-[]}}" \
    "$RPC_URL"
}

wait_validator() {
  for _ in $(seq 1 240); do
    if ! kill -0 "$CHAIN_PID" 2>/dev/null; then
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

chain_up() {
  VALIDATOR_BIN="${R402_SOLANA_TEST_VALIDATOR:?R402_SOLANA_TEST_VALIDATOR is required}"
  BIN_DIR="$(cd -- "$(dirname -- "$VALIDATOR_BIN")" && pwd)"
  SOLANA="$BIN_DIR/solana"
  KEYGEN="$BIN_DIR/solana-keygen"
  SPL_TOKEN="$BIN_DIR/spl-token"
  for tool in "$SOLANA" "$KEYGEN" "$SPL_TOKEN"; do
    [ -x "$tool" ] || { echo "missing tool: $tool" >&2; exit 1; }
  done

  RPC_PORT="$(python3 -c '
import socket
from contextlib import ExitStack
for _ in range(64):
    with ExitStack() as stack:
        seed = stack.enter_context(socket.socket())
        seed.bind(("127.0.0.1", 0))
        base = seed.getsockname()[1]
        if base > 65505:
            continue
        try:
            for port in range(base + 1, base + 31):
                for proto in (socket.SOCK_STREAM, socket.SOCK_DGRAM):
                    stack.enter_context(socket.socket(type=proto)).bind(("127.0.0.1", port))
        except OSError:
            continue
        print(base)
        break
else:
    raise SystemExit("no free validator port range")
')"
  FAUCET_PORT=$((RPC_PORT+2))
  GOSSIP_PORT=$((RPC_PORT+3))
  RPC_URL="http://127.0.0.1:$RPC_PORT"
  LEDGER="$LOG_DIR/ledger"
  mkdir -p "$LEDGER"
  "$VALIDATOR_BIN" \
    --ledger "$LEDGER" \
    --reset \
    --quiet \
    --bind-address 127.0.0.1 \
    --rpc-port "$RPC_PORT" \
    --faucet-port "$FAUCET_PORT" \
    --gossip-port "$GOSSIP_PORT" \
    --dynamic-port-range "$((RPC_PORT+4))-$((RPC_PORT+30))" \
    --ticks-per-slot 32 \
    >"$LOG_DIR/validator.log" 2>&1 &
  CHAIN_PID=$!
  wait_validator

  "$KEYGEN" new --no-bip39-passphrase --force -o "$LOG_DIR/fee-payer.json" >/dev/null
  "$KEYGEN" new --no-bip39-passphrase --force -o "$LOG_DIR/client.json" >/dev/null
  "$KEYGEN" new --no-bip39-passphrase --force -o "$LOG_DIR/merchant.json" >/dev/null
  FEE_PAYER_ADDR="$("$KEYGEN" pubkey "$LOG_DIR/fee-payer.json")"
  CLIENT_ADDR="$("$KEYGEN" pubkey "$LOG_DIR/client.json")"
  MERCHANT_ADDR="$("$KEYGEN" pubkey "$LOG_DIR/merchant.json")"

  cat > "$LOG_DIR/cli-config.yml" <<YAML
json_rpc_url: $RPC_URL
websocket_url: ""
keypair_path: $LOG_DIR/fee-payer.json
commitment: confirmed
YAML

  "$SOLANA" -C "$LOG_DIR/cli-config.yml" airdrop 10 "$FEE_PAYER_ADDR" >/dev/null
  "$SOLANA" -C "$LOG_DIR/cli-config.yml" airdrop 1 "$CLIENT_ADDR" >/dev/null
  MINT="$("$SPL_TOKEN" -C "$LOG_DIR/cli-config.yml" create-token --decimals 6 --output json-compact \
    | python3 -c 'import json,sys; print(json.loads(sys.stdin.read().strip().splitlines()[-1])["commandOutput"]["address"])')"
  [ -n "$MINT" ] || { echo "cannot parse mint address" >&2; exit 1; }

  ata_of() {
    "$SPL_TOKEN" -C "$LOG_DIR/cli-config.yml" address --verbose --owner "$1" --token "$MINT" --output json-compact \
      | python3 -c 'import json,sys; print(json.loads(sys.stdin.read().strip().splitlines()[-1])["associatedTokenAddress"])'
  }
  CLIENT_ATA="$(ata_of "$CLIENT_ADDR")"
  MERCHANT_ATA="$(ata_of "$MERCHANT_ADDR")"
  "$SPL_TOKEN" -C "$LOG_DIR/cli-config.yml" create-account "$MINT" --owner "$CLIENT_ADDR" --fee-payer "$LOG_DIR/fee-payer.json" >/dev/null
  "$SPL_TOKEN" -C "$LOG_DIR/cli-config.yml" mint "$MINT" 1 "$CLIENT_ATA" --mint-authority "$LOG_DIR/fee-payer.json" --fee-payer "$LOG_DIR/fee-payer.json" >/dev/null
  "$SPL_TOKEN" -C "$LOG_DIR/cli-config.yml" create-account "$MINT" --owner "$MERCHANT_ADDR" --fee-payer "$LOG_DIR/fee-payer.json" >/dev/null

  SVM_AMOUNT=1000
  GENESIS="$("$SOLANA" -C "$LOG_DIR/cli-config.yml" genesis-hash)"
  EXPECTED_NETWORK="solana:${GENESIS:0:32}"
  FEE_PAYER_B58="$(b58encode "$LOG_DIR/fee-payer.json")"
  CLIENT_B58="$(b58encode "$LOG_DIR/client.json")"
  FACILITATOR_ENV=(
    "SVM_NETWORK=$EXPECTED_NETWORK"
    "SVM_RPC_URL=$RPC_URL"
    "FACILITATOR_SVM_PRIVATE_KEY=$FEE_PAYER_B58"
  )
  SERVER_ENV=(
    "SVM_NETWORK=$EXPECTED_NETWORK"
    "SERVER_SVM_ADDRESS=$MERCHANT_ADDR"
    "SVM_ASSET=$MINT"
    "SVM_AMOUNT=$SVM_AMOUNT"
  )
  CLIENT_ENV=(
    "SVM_RPC_URL=$RPC_URL"
    "CLIENT_SVM_PRIVATE_KEY=$CLIENT_B58"
  )
}

token_balance() {
  "$SPL_TOKEN" -C "$LOG_DIR/cli-config.yml" balance --address "$1" --output json-compact 2>/dev/null \
    | python3 -c 'import json,sys; print(json.loads(sys.stdin.read().strip().splitlines()[-1])["amount"])' 2>/dev/null \
    || echo 0
}

lamports() {
  "$SOLANA" -C "$LOG_DIR/cli-config.yml" balance "$1" --lamports | grep -oE '^[0-9]+' || echo 0
}

chain_balances() {
  local label="$1"
  local client_token="CLIENT_TOKEN_$label"
  local merchant_token="MERCHANT_TOKEN_$label"
  local fee_payer_sol="FEE_PAYER_SOL_$label"
  local client_sol="CLIENT_SOL_$label"
  printf -v "$client_token" '%s' "$(token_balance "$CLIENT_ATA")"
  printf -v "$merchant_token" '%s' "$(token_balance "$MERCHANT_ATA")"
  printf -v "$fee_payer_sol" '%s' "$(lamports "$FEE_PAYER_ADDR")"
  printf -v "$client_sol" '%s' "$(lamports "$CLIENT_ADDR")"
  {
    echo "client token: ${!client_token}"
    echo "merchant token: ${!merchant_token}"
    echo "fee-payer lamports: ${!fee_payer_sol}"
    echo "client lamports: ${!client_sol}"
  } > "$LOG_DIR/balances-$label.txt"
}

chain_verify() {
  local tx="$1"
  "$SOLANA" -C "$LOG_DIR/cli-config.yml" confirm -v "$tx" >"$LOG_DIR/confirm.log" 2>&1
  grep -q 'Confirmed\|Finalized\|confirmed\|finalized' "$LOG_DIR/confirm.log"
  ! grep -q 'Transaction error\|failed' "$LOG_DIR/confirm.log"
  python3 - "$CLIENT_TOKEN_before" "$CLIENT_TOKEN_after" \
    "$MERCHANT_TOKEN_before" "$MERCHANT_TOKEN_after" "$SVM_AMOUNT" <<'PY'
import sys

client_before, client_after, merchant_before, merchant_after, amount = (
    int(value) for value in sys.argv[1:6]
)
assert merchant_after - merchant_before == amount, (
    merchant_before,
    merchant_after,
    amount,
)
assert client_before - client_after == amount, (
    client_before,
    client_after,
    amount,
)
PY
}

chain_summary() {
  echo "  asset: $MINT"
  echo "  client token: $CLIENT_TOKEN_before -> $CLIENT_TOKEN_after (delta -$SVM_AMOUNT)"
  echo "  merchant token: $MERCHANT_TOKEN_before -> $MERCHANT_TOKEN_after (delta +$SVM_AMOUNT)"
  echo "  fee-payer lamports: $FEE_PAYER_SOL_before -> $FEE_PAYER_SOL_after"
  echo "  client lamports: $CLIENT_SOL_before -> $CLIENT_SOL_after"
}

chain_down() {
  cp "$LEDGER/validator.log" "$LOG_DIR/validator-full.log" 2>/dev/null || true
  [ -n "${CHAIN_PID:-}" ] && kill "$CHAIN_PID" 2>/dev/null || true
}

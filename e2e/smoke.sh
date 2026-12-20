#!/usr/bin/env bash
set -euo pipefail
ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
MECHANISM="${R402_E2E_MECHANISM:-fake}"
SCHEME="${R402_E2E_SCHEME:-exact}"
case "$MECHANISM" in
  fake|evm|svm) ;;
  *)
    echo "mechanism family not available in this build" >&2
    exit 1
    ;;
esac
case "$SCHEME" in
  exact) PAID_PATH=/protected ;;
  upto)
    case "${R402_E2E_UPTO_METHOD:-permit2}" in
      permit2|eip3009) PAID_PATH="/upto/evm/${R402_E2E_UPTO_METHOD:-permit2}" ;;
      *)
        echo "upto asset transfer method not available in this build" >&2
        exit 1
        ;;
    esac
    ;;
  *)
    echo "payment scheme not available in this build" >&2
    exit 1
    ;;
esac
if [ "$SCHEME" = upto ] && [ "$MECHANISM" != evm ]; then
  echo "upto smoke is available only for the evm mechanism family" >&2
  exit 1
fi
LOG_DIR="${R402_E2E_LOG_DIR:-$ROOT/target/e2e-smoke/$MECHANISM-$SCHEME}"
mkdir -p "$LOG_DIR"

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
    if len(ports) == 3:
        break
if len(ports) != 3:
    raise SystemExit("need three loopback ports free in 18531-18549")
print(*ports)
for sock in sockets:
    sock.close()
PY
}

read -r FACILITATOR_PORT SERVER_PORT CHAIN_PORT <<<"$(pick_ports)"
export CHAIN_PORT
CHAIN_PID=""
source "e2e/chains/$MECHANISM.sh"
FACILITATOR_PID=""
SERVER_PID=""
cleanup() {
  [ -n "$SERVER_PID" ] && kill "$SERVER_PID" 2>/dev/null || true
  [ -n "$FACILITATOR_PID" ] && kill "$FACILITATOR_PID" 2>/dev/null || true
  chain_down
  wait 2>/dev/null || true
}
trap cleanup EXIT

chain_up
cargo build -q -p r402-conformance --examples

env ${FACILITATOR_ENV[@]+"${FACILITATOR_ENV[@]}"} \
  R402_E2E_MECHANISM="$MECHANISM" PORT="$FACILITATOR_PORT" \
  cargo run -q -p r402-conformance --example e2e_facilitator \
  >"$LOG_DIR/facilitator.log" 2>&1 &
FACILITATOR_PID=$!
env ${SERVER_ENV[@]+"${SERVER_ENV[@]}"} \
  R402_E2E_MECHANISM="$MECHANISM" R402_E2E_SCHEME="$SCHEME" PORT="$SERVER_PORT" \
  FACILITATOR_URL="http://127.0.0.1:$FACILITATOR_PORT" \
  cargo run -q -p r402-conformance --example e2e_server \
  >"$LOG_DIR/server.log" 2>&1 &
SERVER_PID=$!

wait_health() {
  for _ in $(seq 1 200); do
    if curl -fsS --max-time 1 "$1/health" 2>/dev/null | grep -q '"status"'; then
      return 0
    fi
    sleep 0.05
  done
  echo "health timeout: $1" >&2
  return 1
}

wait_health "http://127.0.0.1:$FACILITATOR_PORT"
wait_health "http://127.0.0.1:$SERVER_PORT"
grep -q 'Facilitator listening' "$LOG_DIR/facilitator.log"
grep -q 'Server listening' "$LOG_DIR/server.log"
chain_balances before

set +e
env ${CLIENT_ENV[@]+"${CLIENT_ENV[@]}"} R402_E2E_MECHANISM="$MECHANISM" \
  R402_E2E_SCHEME="$SCHEME" \
  RESOURCE_SERVER_URL="http://127.0.0.1:$SERVER_PORT" ENDPOINT_PATH="$PAID_PATH" \
  cargo run -q -p r402-conformance --example e2e_client \
  >"$LOG_DIR/client.log" 2>&1
CLIENT_RC=$?
set -e
LINE="$(grep '^{' "$LOG_DIR/client.log" | head -1 || true)"
chain_balances after
PARSED="$(LINE="$LINE" EXPECTED_NETWORK="$EXPECTED_NETWORK" SCHEME="$SCHEME" python3 - <<'PY'
import json
import os

line = os.environ["LINE"]
if not line:
    raise SystemExit("client printed no JSON result line")
result = json.loads(line)
assert result["success"] is True, result
assert result["status_code"] == 200, result
receipt = result["payment_response"]
assert receipt["success"] is True, result
network = receipt.get("network") or ""
transaction = receipt.get("transaction") or ""
assert network == os.environ["EXPECTED_NETWORK"], (
    network,
    os.environ["EXPECTED_NETWORK"],
)
assert transaction, result
if os.environ["SCHEME"] == "upto":
    assert receipt.get("amount") == "1000", result
print(transaction)
print(network)
PY
)"
TX="$(printf '%s\n' "$PARSED" | sed -n '1p')"
NETWORK="$(printf '%s\n' "$PARSED" | sed -n '2p')"
chain_verify "$TX"

curl -fsS -X POST "http://127.0.0.1:$SERVER_PORT/close" >/dev/null
curl -fsS -X POST "http://127.0.0.1:$FACILITATOR_PORT/close" >/dev/null
wait "$SERVER_PID" 2>/dev/null || true
wait "$FACILITATOR_PID" 2>/dev/null || true
chain_down
trap - EXIT

{
  echo "$MECHANISM $SCHEME smoke ok"
  echo "  transaction: $TX"
  echo "  network: $NETWORK"
  chain_summary
  echo "  client_rc: $CLIENT_RC"
} | tee "$LOG_DIR/summary.txt"

#!/usr/bin/env bash
set -euo pipefail
ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

pick_ports() {
  python3 - <<'PY'
import socket
ports = []
sockets = []
for port in range(18400, 18450):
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
    raise SystemExit("need two loopback ports free in 18400-18449")
print(*ports)
for sock in sockets:
    sock.close()
PY
}

wait_health() {
  local url="$1"
  for _ in $(seq 1 100); do
    if curl -fsS --max-time 1 "$url/health" 2>/dev/null | grep -q '"status"'; then
      return 0
    fi
    sleep 0.05
  done
  echo "health timeout: $url" >&2
  return 1
}

read -r FACILITATOR_PORT SERVER_PORT <<<"$(pick_ports)"
LOG_DIR="$ROOT/target/lane-logs/e2e-smoke"
mkdir -p "$LOG_DIR"

cargo build -q -p r402-conformance --examples

R402_E2E_MECHANISM=fake PORT="$FACILITATOR_PORT" \
  cargo run -q -p r402-conformance --example e2e_facilitator \
  >"$LOG_DIR/facilitator.log" 2>&1 &
FACILITATOR_PID=$!
R402_E2E_MECHANISM=fake PORT="$SERVER_PORT" \
  FACILITATOR_URL="http://127.0.0.1:$FACILITATOR_PORT" \
  cargo run -q -p r402-conformance --example e2e_server \
  >"$LOG_DIR/server.log" 2>&1 &
SERVER_PID=$!
cleanup() {
  kill "$FACILITATOR_PID" "$SERVER_PID" 2>/dev/null || true
  wait "$FACILITATOR_PID" "$SERVER_PID" 2>/dev/null || true
}
trap cleanup EXIT

wait_health "http://127.0.0.1:$FACILITATOR_PORT"
wait_health "http://127.0.0.1:$SERVER_PORT"
grep -q 'Facilitator listening' "$LOG_DIR/facilitator.log"
grep -q 'Server listening' "$LOG_DIR/server.log"

set +e
R402_E2E_MECHANISM=fake \
RESOURCE_SERVER_URL="http://127.0.0.1:$SERVER_PORT" \
ENDPOINT_PATH=/protected \
  cargo run -q -p r402-conformance --example e2e_client \
  >"$LOG_DIR/client.log" 2>&1
CLIENT_RC=$?
set -e
LINE="$(grep '^{' "$LOG_DIR/client.log" | head -1 || true)"
printf '%s' "$LINE" | python3 -c '
import json, sys
line = sys.stdin.read()
if not line:
    raise SystemExit("client printed no JSON result line")
result = json.loads(line)
assert result["success"] is True, result
assert result["status_code"] == 200, result
assert result["payment_response"]["success"] is True, result
assert "Protected endpoint accessed successfully" in result["data"], result
'

curl -fsS -X POST "http://127.0.0.1:$SERVER_PORT/close" >/dev/null
curl -fsS -X POST "http://127.0.0.1:$FACILITATOR_PORT/close" >/dev/null
wait "$SERVER_PID"
wait "$FACILITATOR_PID"
trap - EXIT

echo "smoke ok: facilitator=$FACILITATOR_PORT server=$SERVER_PORT client_rc=$CLIENT_RC"
echo "client: $LINE"

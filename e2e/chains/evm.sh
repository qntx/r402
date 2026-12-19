deploy_create2() {
  local artifact="$1"
  local salt="$2"
  local expected="$3"
  local initcode data code
  initcode="$(tr -d ' \n' < "crates/r402-evm/tests/contracts/artefacts/$artifact")"
  code="$(cast code "$expected" --rpc-url "$RPC_URL" 2>/dev/null || echo 0x)"
  if [ "$code" != "0x" ]; then
    return 0
  fi
  data="0x${salt}${initcode}"
  cast send "$CREATE2_DEPLOYER" --private-key "$DEPLOYER_KEY" --rpc-url "$RPC_URL" \
    --gas-limit 8000000 --data "$data" >/dev/null
  code="$(cast code "$expected" --rpc-url "$RPC_URL")"
  [ "$code" != "0x" ] || { echo "$artifact was not deployed at $expected" >&2; exit 1; }
}

wallet_new() {
  cast wallet new --json | python3 -c 'import json,sys; x=json.load(sys.stdin)["data"][0]; print(x["private_key"],x["address"])'
}

wait_anvil() {
  for _ in $(seq 1 100); do
    if ! kill -0 "$CHAIN_PID" 2>/dev/null; then
      echo "anvil exited before becoming ready" >&2
      return 1
    fi
    if cast block-number --rpc-url "$RPC_URL" >/dev/null 2>&1; then
      return 0
    fi
    sleep 0.05
  done
  echo "anvil did not become ready within 5 seconds" >&2
  return 1
}

chain_up() {
  command -v anvil >/dev/null || { echo "anvil is required" >&2; exit 1; }
  command -v cast >/dev/null || { echo "cast is required" >&2; exit 1; }
  RPC_URL="http://127.0.0.1:$CHAIN_PORT"
  anvil --port "$CHAIN_PORT" --chain-id 31337 --silent >"$LOG_DIR/anvil.log" 2>&1 &
  CHAIN_PID=$!
  wait_anvil

  read -r DEPLOYER_KEY DEPLOYER_ADDR <<<"$(wallet_new)"
  read -r FACILITATOR_KEY FACILITATOR_ADDR <<<"$(wallet_new)"
  read -r CLIENT_KEY CLIENT_ADDR <<<"$(wallet_new)"
  read -r _ MERCHANT_ADDR <<<"$(wallet_new)"
  for a in "$DEPLOYER_ADDR" "$FACILITATOR_ADDR" "$CLIENT_ADDR"; do
    cast rpc anvil_setBalance "$a" 0x56bc75e2d63100000 --rpc-url "$RPC_URL" >/dev/null
  done

  local creation
  creation="$(tr -d ' \n' < crates/r402-evm/tests/contracts/artefacts/TestUSDC.hex)"
  local args
  args="$(cast abi-encode 'constructor(string,string)' USDC 2 | sed 's/^0x//')"
  TOKEN="$(cast send --private-key "$DEPLOYER_KEY" --rpc-url "$RPC_URL" --gas-limit 8000000 \
    --json --create "${creation}${args}" \
    | python3 -c 'import json,sys; print(json.load(sys.stdin)["contractAddress"])')"
  [ -n "$TOKEN" ] || { echo "cannot parse TestUSDC address" >&2; exit 1; }
  cast send --private-key "$DEPLOYER_KEY" --rpc-url "$RPC_URL" --json "$TOKEN" \
    'mint(address,uint256)' "$CLIENT_ADDR" 1000000 >/dev/null

  if [ "${R402_E2E_SCHEME:-exact}" = upto ]; then
    CREATE2_DEPLOYER=0x4e59b44847b379578588920cA78FbF26c0B4956C
    PERMIT2=0x000000000022D473030F116dDEE9F6B43aC78BA3
    UPTO_PROXY=0x4020A4f3b7b90ccA423B9fabCc0CE57C6C240002
    deploy_create2 Permit2.hex \
      0000000000000000000000000000000000000000d3af2663da51c10215000000 "$PERMIT2"
    deploy_create2 UptoProxy.hex \
      000000000000000000000000000000000000000000000000b000000001db633d "$UPTO_PROXY"
    UPTO_ERC3009_PROXY=0x4020ddd34dA855d0f7C1ab62f92C304015840006
    deploy_create2 UptoERC3009Proxy.hex \
      00000000000000000000000000000000000000000000000080000000107b139b "$UPTO_ERC3009_PROXY"
    cast send --private-key "$CLIENT_KEY" --rpc-url "$RPC_URL" --json "$TOKEN" \
      'approve(address,uint256)' "$PERMIT2" \
      115792089237316195423570985008687907853269984665640564039457584007913129639935 \
      >/dev/null
  fi

  EXPECTED_NETWORK="eip155:31337"
  EVM_AMOUNT=1000
  FACILITATOR_ENV=(
    "EVM_NETWORK=$EXPECTED_NETWORK"
    "EVM_RPC_URL=$RPC_URL"
    "FACILITATOR_EVM_PRIVATE_KEY=$FACILITATOR_KEY"
  )
  SERVER_ENV=(
    "EVM_NETWORK=$EXPECTED_NETWORK"
    "SERVER_EVM_ADDRESS=$MERCHANT_ADDR"
    "EVM_ASSET=$TOKEN"
    "EVM_PERMIT2_ASSET=$TOKEN"
    "EVM_ASSET_NAME=USDC"
    "EVM_ASSET_VERSION=2"
    "EVM_AMOUNT=$EVM_AMOUNT"
  )
  CLIENT_ENV=(
    "CLIENT_EVM_PRIVATE_KEY=$CLIENT_KEY"
  )
}

token_balance() {
  cast call "$TOKEN" 'balanceOf(address)(uint256)' "$1" --rpc-url "$RPC_URL" 2>/dev/null \
    | awk '{print $1}'
}

chain_balances() {
  local label="$1"
  local client_token="CLIENT_TOKEN_$label"
  local merchant_token="MERCHANT_TOKEN_$label"
  local facilitator_eth="FACILITATOR_ETH_$label"
  local client_eth="CLIENT_ETH_$label"
  printf -v "$client_token" '%s' "$(token_balance "$CLIENT_ADDR")"
  printf -v "$merchant_token" '%s' "$(token_balance "$MERCHANT_ADDR")"
  printf -v "$facilitator_eth" '%s' "$(cast balance "$FACILITATOR_ADDR" --rpc-url "$RPC_URL")"
  printf -v "$client_eth" '%s' "$(cast balance "$CLIENT_ADDR" --rpc-url "$RPC_URL")"
  {
    echo "client token: ${!client_token}"
    echo "merchant token: ${!merchant_token}"
    echo "facilitator wei: ${!facilitator_eth}"
    echo "client wei: ${!client_eth}"
  } > "$LOG_DIR/balances-$label.txt"
}

chain_verify() {
  local tx="$1"
  local status
  status="$(cast receipt "$tx" --json --rpc-url "$RPC_URL" \
    | python3 -c 'import json,sys; print(json.load(sys.stdin)["status"])')"
  [ "$status" = "0x1" ] || { echo "transaction status $status" >&2; return 1; }
  python3 - "$CLIENT_TOKEN_before" "$CLIENT_TOKEN_after" \
    "$MERCHANT_TOKEN_before" "$MERCHANT_TOKEN_after" "$EVM_AMOUNT" <<'PY'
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
  echo "  asset: $TOKEN"
  echo "  client token: $CLIENT_TOKEN_before -> $CLIENT_TOKEN_after (delta -$EVM_AMOUNT)"
  echo "  merchant token: $MERCHANT_TOKEN_before -> $MERCHANT_TOKEN_after (delta +$EVM_AMOUNT)"
  echo "  facilitator wei: $FACILITATOR_ETH_before -> $FACILITATOR_ETH_after"
  echo "  client wei: $CLIENT_ETH_before -> $CLIENT_ETH_after"
}

chain_down() {
  [ -n "${CHAIN_PID:-}" ] && kill "$CHAIN_PID" 2>/dev/null || true
}

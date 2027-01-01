#!/usr/bin/env bash
# Twin demo: fork Stellar mainnet, then use the Stellar CLI against the fork
# as if it were mainnet. Deploy a contract, call it, move real XLM to a real
# mainnet account, trade on mainnet's order book, and read the results back
# through the standard RPC.
# Nothing is sent to mainnet.
#
# Needs: Rust (cargo) with the wasm32v1-none target, the Stellar CLI,
# python3, curl, and internet access to mainnet.sorobanrpc.com and
# horizon.stellar.org. Set TWIN_PORT if port 8000 is taken, and TWIN_HORIZON to
# read the offers from another Horizon.
set -euo pipefail

PORT="${TWIN_PORT:-8000}"
URL="http://127.0.0.1:$PORT"
PASSPHRASE="Public Global Stellar Network ; September 2015"
XLM=CAS3J7GYLGXMF6TDJBBYYSE3HQ6BBSMLNUQ34T6TZMYMW2EVH34XOWMA   # native XLM token contract
# A long-lived public mainnet account (Circle's USDC issuer). The demo sends
# it 5 XLM on Twin; its mainnet balance is untouched.
MAINNET_ACCOUNT=GA5ZSEJYB37JRC5AVCIA5MOP4RHTM335X2KGX3IHOJAPP5RE34K4KZVN

cd "$(dirname "$0")/.."
step() { printf '\n\033[1m== %s\033[0m\n' "$*"; }
rpc() {
  curl -s "$URL" -H 'content-type: application/json' \
    -d "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"$1\",\"params\":${2:-null}}"
}

if ! rustup target list --installed 2>/dev/null | grep -q '^wasm32v1-none$'; then
  echo "The demo builds a contract, which needs the wasm32v1-none target:"
  echo "  rustup target add wasm32v1-none"
  exit 1
fi

step "Building Twin and the example contract"
cargo build --release --quiet
(cd examples/counter && stellar contract build --quiet)
WASM=examples/counter/target/wasm32v1-none/release/twin_counter.wasm

# A throwaway Stellar CLI config, so your own networks and keys are untouched.
export STELLAR_CONFIG_HOME="$(mktemp -d)"
export TWIN_HOME="$STELLAR_CONFIG_HOME/twin" # dev account keys, not ~/.twin
LOG="$STELLAR_CONFIG_HOME/twin.log"

step "Forking mainnet at its latest ledger"
./target/release/twin fork mainnet --port "$PORT" >"$LOG" 2>&1 &
TWIN=$!
disown "$TWIN" # stop the shell reporting the kill below
trap 'kill $TWIN 2>/dev/null || true; rm -rf "$STELLAR_CONFIG_HOME"' EXIT
until grep -q "serving Stellar RPC" "$LOG"; do
  if ! kill -0 "$TWIN" 2>/dev/null; then cat "$LOG"; exit 1; fi
  sleep 0.5
done
sed 's/\x1b\[[0-9;]*m//g' "$LOG"
stellar network add twin --rpc-url "$URL" --network-passphrase "$PASSPHRASE"

step "Funding a new account with Twin's friendbot"
stellar keys generate alice
stellar keys fund alice --network twin

step "Deploying the example contract (stellar contract deploy)"
echo "The CLI prints stellar.expert links because Twin uses mainnet's passphrase."
echo "These transactions exist only on this Twin, so the links will not resolve."
stellar contract deploy --wasm "$WASM" --source alice --network twin --alias counter

step "Calling it twice (stellar contract invoke)"
stellar contract invoke --id counter --source alice --network twin -- increment --caller alice --by 2
stellar contract invoke --id counter --source alice --network twin -- increment --caller alice --by 3
printf 'total: '
stellar contract invoke --id counter --source alice --network twin -- total

step "Sending 5 XLM to a real mainnet account, through mainnet's own XLM contract"
balance() { stellar contract invoke --id "$XLM" --source alice --network twin --send=no -- balance --id "$1"; }
printf 'before: '; balance "$MAINNET_ACCOUNT"
stellar contract invoke --id "$XLM" --source alice --network twin -- \
  transfer --from alice --to "$MAINNET_ACCOUNT" --amount 50000000
printf 'after:  '; balance "$MAINNET_ACCOUNT"

step "A classic payment of 1 XLM to the same account"
stellar tx new payment --source alice --destination "$MAINNET_ACCOUNT" \
  --asset native --amount 10000000 --network twin >/dev/null
printf 'after:  '; balance "$MAINNET_ACCOUNT"

step "Selling 100 XLM for USDC, to the offers on mainnet's order book"
USDC=USDC:$MAINNET_ACCOUNT
stellar tx new change-trust --source alice --line "$USDC" --network twin >/dev/null
stellar tx new path-payment-strict-send --source alice --send-asset native \
  --send-amount 1000000000 --destination alice --dest-asset "$USDC" --dest-min 1 \
  --network twin >/dev/null
printf 'USDC received, in units of 0.0000001: '
stellar contract invoke --id "$(stellar contract id asset --asset "$USDC" --network twin)" \
  --source alice --network twin --send=no -- balance --id alice

step "Reading Twin's own ledgers back through the standard RPC"
FORK=$(rpc twin_info | python3 -c 'import json,sys; print(json.load(sys.stdin)["result"]["forkLedger"])')
rpc getTransactions "{\"startLedger\":$((FORK + 1))}" | python3 -c '
import json, sys
r = json.load(sys.stdin)["result"]
for t in r["transactions"]:
    print("ledger %s  %-8s %s" % (t["ledger"], t["status"], t["txHash"]))'
printf '\ncounter events (getEvents): '
rpc getEvents "{\"startLedger\":$((FORK + 1)),\"filters\":[{\"type\":\"contract\",\"contractIds\":[\"$(stellar contract alias show counter --network twin 2>/dev/null)\"]}]}" |
  python3 -c 'import json,sys; print(len(json.load(sys.stdin)["result"]["events"]))'
printf 'Soroban inclusion fees (getFeeStats): '
rpc getFeeStats | python3 -c '
import json, sys
d = json.load(sys.stdin)["result"]["sorobanInclusionFee"]
print("%s transactions over %s ledgers, median %s stroops"
      % (d["transactionCount"], d["ledgerCount"], d["p50"]))'

step "What Twin holds now (twin_info)"
rpc twin_info | python3 -m json.tool

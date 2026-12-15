#!/usr/bin/env bash
# Simulation demo: fork Stellar mainnet, fund an account with Twin's
# friendbot, run mainnet contracts through Twin with the Stellar CLI, then
# compare Twin's simulations with mainnet's own.
#
# Needs: Rust (cargo), the Stellar CLI, python3, curl, and internet access to
# mainnet.sorobanrpc.com. Set TWIN_PORT if port 8000 is taken.
set -euo pipefail

PORT="${TWIN_PORT:-8000}"
URL="http://127.0.0.1:$PORT"
PASSPHRASE="Public Global Stellar Network ; September 2015"
XLM=CAS3J7GYLGXMF6TDJBBYYSE3HQ6BBSMLNUQ34T6TZMYMW2EVH34XOWMA   # native XLM token contract
POOL=CCNXGPE4AQCSNEBZO3XJDKKDI3CRLYMVS6UWBBTVDLALLWMJEXBORQ2A  # a stableswap pool (Wasm)
TOKEN=CAUP7NFABXE5TJRL3FKTPMWRLC7IAXYDCTHQRFSCLR5TMGKHOOQO772J # a Wasm token in that pool
# A long-lived public mainnet account (Circle's USDC issuer), used only as the
# source of simulations. Nothing is signed or sent.
SOURCE=GA5ZSEJYB37JRC5AVCIA5MOP4RHTM335X2KGX3IHOJAPP5RE34K4KZVN

cd "$(dirname "$0")/.."
step() { printf '\n\033[1m== %s\033[0m\n' "$*"; }

step "Building Twin"
cargo build --release --quiet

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
stellar keys generate demo
stellar keys fund demo --network twin

step "Calling mainnet contracts through Twin (stellar contract invoke --send=no)"
invoke() { stellar contract invoke --network twin --send=no "$@"; }
printf 'XLM symbol:            '; invoke --id "$XLM" --source demo -- symbol
printf 'XLM balance of demo:   '; invoke --id "$XLM" --source demo -- balance --id demo
printf 'pool tokens:           '; invoke --id "$POOL" --source demo -- get_tokens
printf 'token name:            '; invoke --id "$TOKEN" --source demo -- name

step "What Twin has copied, and how exact it is (twin_info)"
curl -s "$URL" -H 'content-type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"twin_info"}' | python3 -m json.tool

step "Comparing Twin's simulations with mainnet's, field by field"
python3 scripts/compare-simulation.py --twin "$URL" --source "$SOURCE" \
  "$XLM decimals" \
  "$XLM balance --id $SOURCE" \
  "$XLM transfer --from $SOURCE --to $POOL --amount 10" \
  "$POOL get_tokens" \
  "$POOL a" \
  "$POOL get_reserves" \
  "$TOKEN name" \
  "$TOKEN total_supply"

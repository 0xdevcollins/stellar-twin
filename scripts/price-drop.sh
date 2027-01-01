#!/usr/bin/env bash
# Twin demo: a whale, a 40% XLM price drop, and a Blend liquidation, on
# a writable copy of mainnet. Then the liquidation's trace, and a revert.
# Nothing is sent to mainnet. The steps are in scripts/price_drop.py.
#
# `make demo` runs it on the recorded fork in demo/, without mainnet;
# `make demo-live` runs it on a new fork. `make upgrade-demo` starts Twin the
# same way, for the steps in scripts/bad_upgrade.py, and `make pause-demo` for
# the ones in scripts/pause_pool.py.
#
# Needs: Rust (cargo), the Stellar CLI and python3; a new fork also needs
# internet access to mainnet.sorobanrpc.com. Settings:
#   TWIN_PORT=8010       if port 8000 is taken
#   TWIN_CACHE=<file>    keep the fork in a file, or continue the one in it
#   TWIN_OFFLINE=1       use only what TWIN_CACHE holds
#   TWIN_BUNDLE=<file>   save a bundle of the rehearsal, for a receipt
#   TWIN_BIN=<file>      a twin that is built already
#   TWIN_STEPS=<file>    run another demo, as make upgrade-demo does
#   PAUSE=1              wait before the revert, to look at the trace page
set -euo pipefail

PORT="${TWIN_PORT:-8000}"
export TWIN_URL="http://127.0.0.1:$PORT"
PASSPHRASE="Public Global Stellar Network ; September 2015"

cd "$(dirname "$0")/.."
step() { printf '\n\033[1m== %s\033[0m\n' "$*"; }
OPTIONS=(--port "$PORT" --dev-accounts 2)
if [ -n "${TWIN_CACHE:-}" ]; then OPTIONS+=(--cache "$TWIN_CACHE"); fi
if [ -n "${TWIN_OFFLINE:-}" ]; then OPTIONS+=(--offline); fi

if [ -z "${TWIN_BIN:-}" ]; then
  step "Building Twin"
  cargo build --release --quiet
  export TWIN_BIN=./target/release/twin
fi

# A throwaway Stellar CLI config and Twin home (dev account keys), so your
# own networks, keys and ~/.twin are untouched.
export STELLAR_CONFIG_HOME="$(mktemp -d)"
export TWIN_HOME="$STELLAR_CONFIG_HOME/twin"
LOG="$STELLAR_CONFIG_HOME/twin.log"
if [ -n "${TWIN_OFFLINE:-}" ]; then
  step "Starting Twin offline, on a recorded fork of mainnet"
else
  step "Forking mainnet"
fi
"$TWIN_BIN" fork mainnet "${OPTIONS[@]}" >"$LOG" 2>&1 &
TWIN=$!
disown "$TWIN" # stop the shell reporting the kill below
stop() {
  kill "$TWIN" 2>/dev/null || true
  # It writes TWIN_CACHE once more before it exits.
  while kill -0 "$TWIN" 2>/dev/null; do sleep 0.1; done
  rm -rf "$STELLAR_CONFIG_HOME"
}
trap stop EXIT
until grep -q "serving Stellar RPC" "$LOG"; do
  if ! kill -0 "$TWIN" 2>/dev/null; then cat "$LOG"; exit 1; fi
  sleep 0.5
done
sed 's/\x1b\[[0-9;]*m//g' "$LOG" | grep -v '  ([0-9]*) '
stellar network add twin --rpc-url "$TWIN_URL" --network-passphrase "$PASSPHRASE"

python3 "${TWIN_STEPS:-scripts/price_drop.py}"

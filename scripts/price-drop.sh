#!/usr/bin/env bash
# Twin demo: a whale, a 40% XLM price drop, and a real Blend liquidation, on
# a writable copy of mainnet. Then the liquidation's trace, and a revert.
# Nothing is sent to mainnet. The steps are in scripts/price_drop.py.
#
# Needs: Rust (cargo), the Stellar CLI, python3, and internet access to
# mainnet.sorobanrpc.com. Set TWIN_PORT if port 8000 is taken, and
# TWIN_BUNDLE=<file> to save a bundle of the rehearsal for a receipt.
set -euo pipefail

PORT="${TWIN_PORT:-8000}"
export TWIN_URL="http://127.0.0.1:$PORT"
PASSPHRASE="Public Global Stellar Network ; September 2015"

cd "$(dirname "$0")/.."
printf '\n\033[1m== %s\033[0m\n' "Building Twin and forking mainnet at its latest ledger"
cargo build --release --quiet

# A throwaway Stellar CLI config and Twin home (dev account keys), so your
# own networks, keys and ~/.twin are untouched.
export STELLAR_CONFIG_HOME="$(mktemp -d)"
export TWIN_HOME="$STELLAR_CONFIG_HOME/twin"
LOG="$STELLAR_CONFIG_HOME/twin.log"
./target/release/twin fork mainnet --port "$PORT" --dev-accounts 2 >"$LOG" 2>&1 &
TWIN=$!
disown "$TWIN" # stop the shell reporting the kill below
trap 'kill $TWIN 2>/dev/null || true; rm -rf "$STELLAR_CONFIG_HOME"' EXIT
until grep -q "serving Stellar RPC" "$LOG"; do
  if ! kill -0 "$TWIN" 2>/dev/null; then cat "$LOG"; exit 1; fi
  sleep 0.5
done
sed 's/\x1b\[[0-9;]*m//g' "$LOG" | grep -v '  ([0-9]*) '
stellar network add twin --rpc-url "$TWIN_URL" --network-passphrase "$PASSPHRASE"

python3 scripts/price_drop.py

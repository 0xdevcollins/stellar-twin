#!/usr/bin/env bash
# Records demo/mainnet.json.gz, the fork that `make demo` runs on: forks
# mainnet, lets it move on for a few minutes, then runs the demo on that fork.
# The entries mainnet changed in between are recorded as they were at the
# fork, so the recording has recovered entries as well as exact ones.
#
# Needs what scripts/price-drop.sh needs, and internet access to
# mainnet.sorobanrpc.com. Set MINUTES to wait longer or shorter than 6.
set -euo pipefail

cd "$(dirname "$0")/.."
PORT="${TWIN_PORT:-8000}"
MINUTES="${MINUTES:-6}"
FILE=demo/mainnet.json.gz
WORK="$(mktemp -d)"
trap 'kill "$TWIN" 2>/dev/null || true; rm -rf "$WORK"' EXIT

cargo build --release --quiet
TWIN_HOME="$WORK/twin" ./target/release/twin fork mainnet --port "$PORT" \
  --cache "$WORK/fork.json.gz" --dev-accounts 0 &
TWIN=$!
echo "Letting mainnet move on for $MINUTES minutes."
sleep $((MINUTES * 60))
kill "$TWIN"
wait "$TWIN" || true

TWIN_PORT="$PORT" TWIN_CACHE="$WORK/fork.json.gz" ./scripts/price-drop.sh
mkdir -p demo
mv "$WORK/fork.json.gz" "$FILE"
echo "Recorded $FILE. Run make demo to check it."

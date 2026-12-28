#!/usr/bin/env bash
# Builds Twin's engine for a web page, into target/web-engine/:
#   twin.wasm         the engine
#   twin-engine.mjs   loads it, in a browser or in Node
#   price-drop.mjs    the price drop and liquidation of make demo, on top of it
#
# Needs Rust with the wasm32-unknown-unknown target.
set -euo pipefail

cd "$(dirname "$0")/.."
TARGET=wasm32-unknown-unknown
TARGET_DIR="${CARGO_TARGET_DIR:-target}"
OUT="$TARGET_DIR/web-engine"

# getVersionInfo reports the commit.
export TWIN_COMMIT="${TWIN_COMMIT:-$(git rev-parse HEAD)}"
# The file is public, and panic messages name source files: leave out where
# this computer keeps them. Cargo separates these flags with \x1f.
flags=()
remap() { flags+=("--remap-path-prefix=$1=$2"); }
remap "$PWD" twin
remap "${CARGO_HOME:-$HOME/.cargo}" cargo
remap "$(rustc --print sysroot)/lib/rustlib/src/rust" rust
CARGO_ENCODED_RUSTFLAGS="$(IFS=$'\x1f' && echo "${flags[*]}")"
export CARGO_ENCODED_RUSTFLAGS
cargo build --profile web --locked --package stellar-twin-wasm --target "$TARGET"

mkdir -p "$OUT"
cp "$TARGET_DIR/$TARGET/web/stellar_twin_wasm.wasm" "$OUT/twin.wasm"
cp crates/twin-wasm/js/*.mjs "$OUT/"
size() { wc -c | tr -d ' '; }
echo "$OUT/twin.wasm: $(size <"$OUT/twin.wasm") bytes, $(gzip -9c "$OUT/twin.wasm" | size) with gzip"

#!/usr/bin/env bash
# Builds Twin's web page into target/page/: static files, which any web server
# can serve. Needs what scripts/build-wasm.sh needs, and Node.
set -euo pipefail

cd "$(dirname "$0")/.."
OUT=target/page
MODULES=web/node_modules
[ -d "$MODULES" ] || npm --prefix web ci --ignore-scripts --no-audit --no-fund
./scripts/build-wasm.sh

rm -rf "$OUT"
mkdir -p "$OUT/fonts"
cp -R web/src/. "$OUT"
cp target/web-engine/*.mjs "$OUT"
# Some web servers have the browser unpack a .gz file. Twin reads this one packed.
mv "$OUT/mainnet.json.gz" "$OUT/mainnet.fork"
# Not every web server compresses WebAssembly, so it is served compressed.
gzip -9nc target/web-engine/twin.wasm > "$OUT/twin.wasm.gz"
cp "$MODULES/@stellar/stellar-sdk/dist/stellar-sdk.min.js" "$OUT"
for font in fredoka:latin:fredoka martian-mono:latin:martian-mono martian-mono:extra:martian-mono-extra; do
  IFS=: read -r family part name <<< "$font"
  cp "$MODULES/@fontsource-variable/$family/files/$family-$part-wght-normal.woff2" "$OUT/fonts/$name.woff2"
  cp "$MODULES/@fontsource-variable/$family/LICENSE" "$OUT/fonts/$family-LICENSE.txt"
done
cp "$MODULES/@stellar/stellar-sdk/LICENSE" "$OUT/stellar-sdk-LICENSE.txt"
echo "Built $OUT."

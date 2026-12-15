#!/usr/bin/env bash
# Builds Twin for one platform and packs it for a release, as
# dist/twin-<target>.tar.gz. The release workflow runs it once for each:
#   ./scripts/package.sh aarch64-apple-darwin
#
# Needs Rust with that target installed. The Linux builds use musl, so they run
# on any distribution; those need musl-gcc too (musl-tools on Debian).
set -euo pipefail

TARGET="${1:?usage: scripts/package.sh <target>}"
cd "$(dirname "$0")/.."

# getVersionInfo reports the commit.
export TWIN_COMMIT="${TWIN_COMMIT:-$(git rev-parse HEAD)}"
export CARGO_PROFILE_RELEASE_STRIP=symbols
cargo build --release --locked --target "$TARGET"

NAME="twin-$TARGET"
STAGE="$(mktemp -d)"
trap 'rm -rf "$STAGE"' EXIT
mkdir -p "$STAGE/$NAME" dist
cp "${CARGO_TARGET_DIR:-target}/$TARGET/release/twin" LICENSE "$STAGE/$NAME"
# Without COPYFILE_DISABLE, tar on a Mac adds its own "._" files.
COPYFILE_DISABLE=1 tar -czf "dist/$NAME.tar.gz" -C "$STAGE" "$NAME"
echo "dist/$NAME.tar.gz"

#!/bin/sh
# Installs Twin from its GitHub releases, on a Mac or Linux:
#   curl -fsSL https://raw.githubusercontent.com/0xdevcollins/stellar-twin/main/scripts/install.sh | sh
#
# Settings, given to sh (curl ... | TWIN_VERSION=v0.1.0 sh):
#   TWIN_VERSION=v0.1.0      a release other than the latest
#   TWIN_INSTALL_DIR=<dir>   where to put it, instead of ~/.local/bin
set -eu

fail() {
  echo "error: $*" >&2
  exit 1
}

# Everything is in a function, so a download of this script that stops halfway
# runs nothing.
main() {
  releases="https://github.com/0xdevcollins/stellar-twin/releases"
  dir="${TWIN_INSTALL_DIR:-$HOME/.local/bin}"

  arch="$(uname -m)"
  case "$(uname -s)" in
    Darwin)
      os=apple-darwin
      # A shell running under Rosetta reports x86_64 on an Apple silicon Mac.
      if [ "$(sysctl -n sysctl.proc_translated 2>/dev/null)" = 1 ]; then arch=arm64; fi
      ;;
    Linux) os=unknown-linux-musl ;;
    *) fail "there is no download for $(uname -s); build Twin from source" ;;
  esac
  case "$arch" in
    arm64 | aarch64) arch=aarch64 ;;
    x86_64 | amd64) arch=x86_64 ;;
    *) fail "there is no download for $arch; build Twin from source" ;;
  esac
  name="twin-$arch-$os"

  if [ -n "${TWIN_VERSION:-}" ]; then
    from="$releases/download/$TWIN_VERSION"
  else
    from="$releases/latest/download"
  fi

  tmp="$(mktemp -d)"
  trap 'rm -rf "$tmp"' EXIT
  echo "Downloading $from/$name.tar.gz"
  curl -fsSL -o "$tmp/$name.tar.gz" "$from/$name.tar.gz" || fail "the download failed"
  curl -fsSL -o "$tmp/SHA256SUMS" "$from/SHA256SUMS" || fail "the checksums did not download"

  grep " $name.tar.gz\$" "$tmp/SHA256SUMS" >"$tmp/sum" || fail "SHA256SUMS does not list $name.tar.gz"
  if command -v sha256sum >/dev/null; then check="sha256sum"; else check="shasum -a 256"; fi
  (cd "$tmp" && $check -c sum >/dev/null) || fail "the download does not match its checksum"

  tar -xzf "$tmp/$name.tar.gz" -C "$tmp"
  mkdir -p "$dir"
  # Copy, then rename, so a Twin that is running keeps its old file.
  cp "$tmp/$name/twin" "$dir/.twin.new"
  chmod 755 "$dir/.twin.new"
  mv -f "$dir/.twin.new" "$dir/twin"
  echo "Installed $("$dir/twin" --version) as $dir/twin"

  if [ "$(command -v twin || true)" != "$dir/twin" ]; then
    echo "To run it as \"twin\", put $dir first on your PATH:"
    echo "  export PATH=\"$dir:\$PATH\""
  fi
}

main

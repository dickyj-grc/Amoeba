#!/bin/sh
# Install the Amoeba binaries (amoeba, amoeba-mcp, amoeba-admin) from a GitHub
# release. Linux x86_64/aarch64 (static musl) and macOS aarch64.
#
#   curl -fsSL https://raw.githubusercontent.com/dickyj-grc/Amoeba/main/scripts/install-binaries.sh | sh
#
# Environment:
#   AMOEBA_VERSION      release to install: "latest" (default) or a version
#                       such as 0.1.8 / v0.1.8
#   AMOEBA_INSTALL_DIR  where to put the binaries (default: /usr/local/bin if
#                       writable, otherwise ~/.local/bin)
#   AMOEBA_REPO         GitHub repository (default: dickyj-grc/Amoeba)
#   AMOEBA_DOWNLOAD_URL base URL holding the release assets (overrides
#                       AMOEBA_REPO and AMOEBA_VERSION; for mirrors and testing)
set -eu

REPO="${AMOEBA_REPO:-dickyj-grc/Amoeba}"
VERSION="${AMOEBA_VERSION:-latest}"

say() { printf 'amoeba-install: %s\n' "$*" >&2; }
die() { say "error: $*"; exit 1; }

need() { command -v "$1" > /dev/null 2>&1 || die "'$1' is required"; }
need curl
need tar
need uname

os="$(uname -s)"
arch="$(uname -m)"
case "$os/$arch" in
  Linux/x86_64 | Linux/amd64) target=x86_64-unknown-linux-musl ;;
  Linux/aarch64 | Linux/arm64) target=aarch64-unknown-linux-musl ;;
  Darwin/arm64 | Darwin/aarch64) target=aarch64-apple-darwin ;;
  *) die "no prebuilt binaries for $os/$arch; build from source with 'cargo install --git https://github.com/$REPO'" ;;
esac

case "$VERSION" in
  latest) base="https://github.com/$REPO/releases/latest/download" ;;
  v*) base="https://github.com/$REPO/releases/download/$VERSION" ;;
  *) base="https://github.com/$REPO/releases/download/v$VERSION" ;;
esac
base="${AMOEBA_DOWNLOAD_URL:-$base}"

if [ -n "${AMOEBA_INSTALL_DIR:-}" ]; then
  dir="$AMOEBA_INSTALL_DIR"
elif [ -w /usr/local/bin ]; then
  dir=/usr/local/bin
else
  dir="$HOME/.local/bin"
fi
mkdir -p "$dir"

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT INT TERM

asset="amoeba-$target.tar.gz"
say "downloading $asset ($VERSION)"
curl -fsSL --retry 3 -o "$tmp/$asset" "$base/$asset" \
  || die "download failed: $base/$asset"
curl -fsSL --retry 3 -o "$tmp/$asset.sha256" "$base/$asset.sha256" \
  || die "download failed: $base/$asset.sha256"

expected="$(cut -d ' ' -f 1 < "$tmp/$asset.sha256")"
if command -v sha256sum > /dev/null 2>&1; then
  actual="$(sha256sum "$tmp/$asset" | cut -d ' ' -f 1)"
elif command -v shasum > /dev/null 2>&1; then
  actual="$(shasum -a 256 "$tmp/$asset" | cut -d ' ' -f 1)"
else
  die "need sha256sum or shasum to verify the download"
fi
[ "$expected" = "$actual" ] || die "checksum mismatch for $asset"

tar -xzf "$tmp/$asset" -C "$tmp"
for bin in amoeba amoeba-mcp amoeba-admin; do
  # Replace via a temp file and rename, so a running binary is not overwritten in place.
  cp "$tmp/amoeba-$target/$bin" "$dir/.$bin.new"
  chmod 0755 "$dir/.$bin.new"
  mv -f "$dir/.$bin.new" "$dir/$bin"
done

say "installed amoeba, amoeba-mcp and amoeba-admin to $dir"
case ":$PATH:" in
  *":$dir:"*) ;;
  *) say "note: $dir is not on your PATH" ;;
esac

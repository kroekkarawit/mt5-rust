#!/bin/sh
# Install mt5 from the prebuilt binaries on GitHub Releases:
#
#   curl -fsSL https://raw.githubusercontent.com/kroekkarawit/mt5-rust/main/install.sh | sh
#
# macOS (Apple silicon, Intel) and Linux (x86_64, arm64, armv7: Raspberry Pi included).
# The download is checked against the release's SHA256SUMS before anything is installed.
#
#   MT5_VERSION      tag to install (default: the latest release), e.g. v0.2.0
#   MT5_INSTALL_DIR  where `mt5` goes (default: ~/.local/bin)
set -eu

REPO="kroekkarawit/mt5-rust"
VERSION="${MT5_VERSION:-latest}"
DIR="${MT5_INSTALL_DIR:-$HOME/.local/bin}"

say() { printf '%s\n' "$*"; }
die() { printf 'mt5 install: %s\n' "$*" >&2; exit 1; }
need() { command -v "$1" >/dev/null 2>&1 || die "needs $1"; }

need curl
need tar
need uname

os=$(uname -s)
arch=$(uname -m)
case "$os/$arch" in
  Darwin/arm64) target=aarch64-apple-darwin ;;
  Darwin/x86_64) target=x86_64-apple-darwin ;;
  Linux/x86_64 | Linux/amd64) target=x86_64-unknown-linux-musl ;;
  Linux/aarch64 | Linux/arm64) target=aarch64-unknown-linux-musl ;;
  Linux/armv7l | Linux/armv7*) target=armv7-unknown-linux-musleabihf ;;
  *) die "no prebuilt binary for $os $arch; build it from source: cargo install --git https://github.com/$REPO mt5-cli --locked" ;;
esac

if [ "$VERSION" = latest ]; then
  base="https://github.com/$REPO/releases/latest/download"
else
  base="https://github.com/$REPO/releases/download/$VERSION"
fi
asset="mt5-$target.tar.gz"

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT INT TERM

say "Downloading mt5 ($VERSION, $target)..."
curl -fsSL "$base/$asset" -o "$tmp/$asset" || die "download failed: $base/$asset"
curl -fsSL "$base/SHA256SUMS" -o "$tmp/SHA256SUMS" || die "download failed: $base/SHA256SUMS"

want=$(grep " $asset\$" "$tmp/SHA256SUMS" | cut -d' ' -f1)
[ -n "$want" ] || die "$asset is not listed in SHA256SUMS"
if command -v sha256sum >/dev/null 2>&1; then
  got=$(sha256sum "$tmp/$asset" | cut -d' ' -f1)
else
  got=$(shasum -a 256 "$tmp/$asset" | cut -d' ' -f1)
fi
[ "$got" = "$want" ] || die "checksum mismatch for $asset (expected $want, got $got); nothing was installed"

tar -xzf "$tmp/$asset" -C "$tmp"
mkdir -p "$DIR"
# replace through a rename: a running `mt5` keeps its old file, the next start gets the new one
cp "$tmp/mt5" "$DIR/.mt5.new"
chmod 755 "$DIR/.mt5.new"
mv -f "$DIR/.mt5.new" "$DIR/mt5"

say "Installed $("$DIR/mt5" --version 2>/dev/null || echo mt5) to $DIR/mt5"
case ":$PATH:" in
  *":$DIR:"*) say "Run: mt5" ;;
  *) say "Add $DIR to your PATH, e.g.:  echo 'export PATH=\"$DIR:\$PATH\"' >> ~/.profile   then run: mt5" ;;
esac

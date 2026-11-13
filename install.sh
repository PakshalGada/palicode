#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"

REPO="${PALICODE_REPO:-PakshalGada/palicode}"
VERSION="${PALICODE_VERSION:-latest}"
if [[ "$VERSION" == "latest" ]]; then
  BASE="https://github.com/$REPO/releases/latest/download"
else
  BASE="https://github.com/$REPO/releases/download/$VERSION"
fi

case "$(uname -s)-$(uname -m)" in
  Linux-x86_64) TARGET="x86_64-unknown-linux-gnu" ;;
  Linux-aarch64|Linux-arm64) TARGET="aarch64-unknown-linux-gnu" ;;
  Darwin-x86_64) TARGET="x86_64-apple-darwin" ;;
  Darwin-arm64|Darwin-aarch64) TARGET="aarch64-apple-darwin" ;;
  *) TARGET="" ;;
esac

INSTALL_DIR="${PALICODE_INSTALL_DIR:-$HOME/.local/bin}"
install -d "$INSTALL_DIR"

download_prebuilt() {
  [[ -n "$TARGET" ]] || return 1
  local asset="palicode-$TARGET"
  local tmp
  tmp="$(mktemp -d)"
  trap 'rm -rf "$tmp"' RETURN
  command -v curl >/dev/null 2>&1 || return 1
  echo "Downloading $BASE/$asset"
  curl -fsSL --retry 3 -o "$tmp/$asset" "$BASE/$asset" || return 1
  curl -fsSL --retry 3 -o "$tmp/$asset.sha256" "$BASE/$asset.sha256" || return 1
  local expected actual
  expected="$(awk '{print $1}' "$tmp/$asset.sha256")"
  if command -v sha256sum >/dev/null 2>&1; then
    actual="$(sha256sum "$tmp/$asset" | awk '{print $1}')"
  else
    actual="$(shasum -a 256 "$tmp/$asset" | awk '{print $1}')"
  fi
  if [[ "$expected" != "$actual" ]]; then
    echo "error: checksum mismatch for $asset" >&2
    return 1
  fi
  install -m755 "$tmp/$asset" "$INSTALL_DIR/palicode"
}

if download_prebuilt; then
  echo "Installed: $INSTALL_DIR/palicode"
  echo "Run: palicode   (from any project directory)"
  exit 0
fi

echo "No usable prebuilt release; building from source…"
cargo build --release

TARGET_DIR="$(cargo metadata --format-version 1 --no-deps \
  | sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p')"
BIN="$TARGET_DIR/release/palicode"
if [[ ! -x "$BIN" ]]; then
  echo "error: release binary not found at $BIN" >&2
  exit 1
fi

install -m755 "$BIN" "$INSTALL_DIR/palicode"
echo "Installed: $INSTALL_DIR/palicode"
echo "Run: palicode   (from any project directory)"

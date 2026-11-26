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

verify_checksum() {
  local file="$1" checksum="$2" expected actual
  expected="$(awk '{print $1}' "$checksum")"
  if command -v sha256sum >/dev/null 2>&1; then
    actual="$(sha256sum "$file" | awk '{print $1}')"
  else
    actual="$(shasum -a 256 "$file" | awk '{print $1}')"
  fi
  [[ "$expected" == "$actual" ]]
}

download_asset() {
  local asset="$1" dest="$2"
  command -v curl >/dev/null 2>&1 || return 1
  echo "Downloading $BASE/$asset"
  curl -fsSL --retry 3 -o "$dest/$asset" "$BASE/$asset" || return 1
  curl -fsSL --retry 3 -o "$dest/$asset.sha256" "$BASE/$asset.sha256" || return 1
  verify_checksum "$dest/$asset" "$dest/$asset.sha256" || {
    echo "error: checksum mismatch for $asset" >&2
    return 1
  }
}

download_prebuilt() {
  [[ -n "$TARGET" ]] || return 1
  local asset="palicode-$TARGET"
  local index_asset="palicode-index-$TARGET"
  local tmp
  tmp="$(mktemp -d)"
  trap 'rm -rf "$tmp"' RETURN
  download_asset "$asset" "$tmp" || return 1
  install -m755 "$tmp/$asset" "$INSTALL_DIR/palicode"
  if download_asset "$index_asset" "$tmp"; then
    install -m755 "$tmp/$index_asset" "$INSTALL_DIR/palicode-index"
  else
    echo "warning: palicode-index was not available; repo map commands are disabled until it is installed" >&2
  fi
}

if download_prebuilt; then
  echo "Installed: $INSTALL_DIR/palicode"
  if [[ -x "$INSTALL_DIR/palicode-index" ]]; then
    echo "Installed: $INSTALL_DIR/palicode-index"
  fi
  echo "Run: palicode   (from any project directory)"
  exit 0
fi

echo "No usable prebuilt release; building from source…"
cargo build --release -p palicode -p palicode-index

TARGET_DIR="$(cargo metadata --format-version 1 --no-deps \
  | sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p')"
BIN="$TARGET_DIR/release/palicode"
if [[ ! -x "$BIN" ]]; then
  echo "error: release binary not found at $BIN" >&2
  exit 1
fi

install -m755 "$BIN" "$INSTALL_DIR/palicode"
if [[ -x "$TARGET_DIR/release/palicode-index" ]]; then
  install -m755 "$TARGET_DIR/release/palicode-index" "$INSTALL_DIR/palicode-index"
  echo "Installed: $INSTALL_DIR/palicode-index"
else
  echo "warning: palicode-index was not built; repo map commands are disabled" >&2
fi
echo "Installed: $INSTALL_DIR/palicode"
echo "Run: palicode   (from any project directory)"

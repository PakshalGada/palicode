#!/usr/bin/env bash
# Build the npm tarball for a release and validate its contents.
# Usage: scripts/package-npm.sh [VERSION] [OUT_DIR]
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
VERSION="${1:-$(sed -n 's/^version = "\(.*\)"/\1/p' "$ROOT/Cargo.toml" | head -1)}"
OUT_DIR="${2:-$ROOT/dist}"
VERSION="${VERSION#v}"

if ! command -v npm >/dev/null 2>&1; then
  echo "error: npm is required" >&2
  exit 1
fi

mkdir -p "$OUT_DIR"
cd "$ROOT/npm"
npm pkg set "version=$VERSION" >/dev/null
node --check install.js
node --check bin/palicode.js
node -e '
  const pkg = require("./package.json");
  if (!pkg.name || !pkg.version) throw new Error("invalid package.json");
  if (!pkg.bin || !pkg.bin.palicode) throw new Error("missing bin entry");
  console.log(`npm package: ${pkg.name}@${pkg.version}`);
'

npm pack --pack-destination "$OUT_DIR" >/tmp/palicode-npm-pack.txt
TARBALL="$(tail -1 /tmp/palicode-npm-pack.txt)"
case "$TARBALL" in
  /*) ;;
  *) TARBALL="$OUT_DIR/$TARBALL" ;;
esac
if [[ ! -f "$TARBALL" ]]; then
  echo "error: npm pack did not produce a tarball" >&2
  exit 1
fi

tar -tzf "$TARBALL" | sort
echo "wrote $TARBALL"

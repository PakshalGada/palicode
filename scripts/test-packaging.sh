#!/usr/bin/env bash
# Validate Homebrew formula generation and npm package assembly without
# publishing anything.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

echo "== Homebrew formula =="
mkdir -p "$TMP/assets"
for target in \
  palicode-aarch64-apple-darwin \
  palicode-x86_64-apple-darwin \
  palicode-x86_64-unknown-linux-gnu \
  palicode-aarch64-unknown-linux-gnu
do
  printf 'fixture:%s\n' "$target" > "$TMP/assets/$target"
done
(cd "$TMP/assets" && sha256sum palicode-* > "$TMP/SHA256SUMS")
"$ROOT/scripts/render-homebrew.sh" 9.9.9 "$TMP/SHA256SUMS" "$TMP/palicode.rb"
ruby -c "$TMP/palicode.rb" >/dev/null
if grep -q 'REPLACE_WITH_SHA256' "$TMP/palicode.rb"; then
  echo "error: formula contains a placeholder" >&2
  exit 1
fi
for target in \
  palicode-aarch64-apple-darwin \
  palicode-x86_64-apple-darwin \
  palicode-x86_64-unknown-linux-gnu \
  palicode-aarch64-unknown-linux-gnu
do
  expected="$(awk -v target="$target" '$2 == target { print $1 }' "$TMP/SHA256SUMS")"
  if ! grep -q "$expected" "$TMP/palicode.rb"; then
    echo "error: formula missing checksum for $target" >&2
    exit 1
  fi
done
grep -E 'version "9.9.9"|sha256 "' "$TMP/palicode.rb" | sed -n '1,6p'

echo "== npm package =="
mkdir -p "$TMP/npm"
"$ROOT/scripts/package-npm.sh" 0.6.3 "$TMP/npm"
TARBALL="$(ls "$TMP"/npm/*.tgz | head -1)"
for file in package/install.js package/bin/palicode.js package/bin/palicode-index.js package/README.md package/package.json; do
  if ! tar -tzf "$TARBALL" | grep -qx "$file"; then
    echo "error: npm tarball missing $file" >&2
    exit 1
  fi
done
echo "npm tarball contains install.js, both bin wrappers, README, and package.json"

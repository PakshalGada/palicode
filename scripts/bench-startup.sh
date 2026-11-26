#!/usr/bin/env bash
# Cold/warm startup and frame measurements for `palicode perf`.
#
# Usage: scripts/bench-startup.sh [path-to-palicode] [runs]
# Environment: RUNS, LINES, FRAMES, PALICODE_DB
set -euo pipefail

bin="${1:-target/release/palicode}"
runs="${2:-${RUNS:-5}}"
lines="${LINES:-10000}"
frames="${FRAMES:-20}"

if [[ ! -x "$bin" ]]; then
  echo "building release binary first…" >&2
  cargo build --release >/dev/null
fi

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
export PALICODE_DB="${PALICODE_DB:-$tmp/state.db}"

echo "palicode: $("$bin" --version)"
echo "runs=$runs lines=$lines frames=$frames db=$PALICODE_DB"
echo

for ((i = 1; i <= runs; i++)); do
  label="warm"
  if [[ "$i" -eq 1 ]]; then
    label="cold"
  fi
  output="$("$bin" perf --lines "$lines" --frames "$frames" --json)"
  printf '%-5s %s\n' "$label" "$(printf '%s' "$output" | tr -d '\n' | sed 's/  */ /g')"
done

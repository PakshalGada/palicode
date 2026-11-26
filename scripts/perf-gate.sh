#!/usr/bin/env bash
# Phase 0 performance gate: fails when startup, hydration, or frame budgets
# regress. Run in release mode on a quiet machine (CI perf job).
#
# Environment overrides: STARTUP_BUDGET_MS, HYDRATE_BUDGET_MS, FRAME_BUDGET_MS.
set -euo pipefail

bin="${1:-target/release/palicode}"
startup_budget="${STARTUP_BUDGET_MS:-50}"
hydrate_budget="${HYDRATE_BUDGET_MS:-300}"
frame_budget="${FRAME_BUDGET_MS:-8}"
lines="${PERF_LINES:-10000}"
frames="${PERF_FRAMES:-40}"

if [[ ! -x "$bin" ]]; then
  echo "error: missing $bin (run cargo build --release)" >&2
  exit 2
fi

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
export PALICODE_DB="$tmp/state.db"

report="$("$bin" perf --lines "$lines" --frames "$frames" --json)"

python3 - "$report" "$startup_budget" "$hydrate_budget" "$frame_budget" <<'PY'
import json
import sys

report = json.loads(sys.argv[1])
startup_budget = float(sys.argv[2])
hydrate_budget = float(sys.argv[3])
frame_budget = float(sys.argv[4])

print(
    "perf: first_paint={first_paint_ms:.2}ms hydration={hydration_ms:.2}ms "
    "frame_p50={frame_p50_ms:.2}ms frame_p95={frame_p95_ms:.2}ms "
    "frame_max={frame_max_ms:.2}ms lines={transcript_lines}".format(**report)
)

failures = []
if report["first_paint_ms"] > startup_budget:
    failures.append(f"first paint {report['first_paint_ms']:.2f}ms > {startup_budget:.0f}ms")
if report["hydration_ms"] > hydrate_budget:
    failures.append(f"hydration {report['hydration_ms']:.2f}ms > {hydrate_budget:.0f}ms")
if report["frame_p95_ms"] > frame_budget:
    failures.append(f"frame p95 {report['frame_p95_ms']:.2f}ms > {frame_budget:.0f}ms")

if failures:
    for failure in failures:
        print(f"PERF REGRESSION: {failure}", file=sys.stderr)
    sys.exit(1)
PY

# Repo map: cold and warm build budgets (main + index binaries are built by CI).
index_bin="$(dirname "$bin")/palicode-index"
if [[ -x "$index_bin" ]]; then
  root="$(cd "$(dirname "$0")/.." && pwd)"
  tree="$tmp/repo-map-tree"
  mkdir -p "$tree"
  for copy in 1 2 3 4 5; do
    cp -r "$root/src" "$tree/src$copy"
  done
  cold="$("$index_bin" build --root "$tree" --json)"
  warm="$("$index_bin" build --root "$tree" --json)"
  python3 - "$cold" "$warm" <<'PY'
import json
import sys

cold = json.loads(sys.argv[1])
warm = json.loads(sys.argv[2])
print(
    "repo-map: files={files} cold={cold}ms warm={warm}ms reused={reused}".format(
        files=cold.get("files", 0),
        cold=cold.get("elapsed_ms", -1),
        warm=warm.get("elapsed_ms", -1),
        reused=warm.get("reused", 0),
    )
)
if cold.get("elapsed_ms", 10**9) > 2000:
    print("PERF REGRESSION: repo map cold build > 2000ms", file=sys.stderr)
    sys.exit(1)
if warm.get("elapsed_ms", 10**9) > 200:
    print("PERF REGRESSION: repo map warm build > 200ms", file=sys.stderr)
    sys.exit(1)
PY
else
  echo "repo-map: palicode-index not found next to $bin; skipping"
fi

---
version: 2
description: Measure a hot path before and after a change.
when_to_use: a change affects rendering, parsing, IO, or the agent loop
triggers: [performance, slow, profile, latency, benchmark]
success_criteria: [A baseline number is recorded, The measured path is named, The regression threshold is explicit]
artifacts: [perf-report.md]
allowed-tools: [read_file, grep, glob, run_shell, repo_map]
context: inline
---

## Performance workflow

1. Identify the hot path and the metric that matters (latency, p95, memory, tokens).
2. Record a baseline with a repeatable command; keep the machine and flags in the report.
3. Make one change at a time and re-measure.
4. Report the baseline, the result, and the measurement method.
5. Do not claim an improvement without a number.

---
version: 2
description: Review a change for correctness, tests, and regressions.
when_to_use: reviewing a diff before commit or pull request
triggers: [review, diff, pr, commit]
success_criteria: [Concrete issues cite file paths and lines, Test gaps are called out explicitly, No style-only noise]
artifacts: [review.md]
allowed-tools: [read_file, grep, glob, git_diff, git_status, repo_map]
context: inline
---

## Review workflow

1. Read the diff and the surrounding code, not just the changed lines.
2. Check correctness first: edge cases, error paths, concurrency, and resource cleanup.
3. Check tests: does a test cover the new behavior and the failure path?
4. Check regressions: callers, public APIs, migrations, and configuration defaults.
5. Report only actionable findings, each with `path:line` and a concrete fix.
6. If there are no findings, say so and list what you verified.

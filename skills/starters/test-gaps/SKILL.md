---
version: 2
description: Find untested behavior and propose the smallest useful tests.
when_to_use: before shipping a change or after a bug fix
triggers: [test, coverage, gap, untested]
success_criteria: [Gaps map to user-visible behavior, Proposed tests are runnable, Existing tests are not duplicated]
artifacts: [test-gaps.md]
allowed-tools: [read_file, grep, glob, repo_map, test_runner]
context: inline
---

## Test-gap workflow

1. Read the change and list its observable behaviors and failure modes.
2. Search existing tests for each behavior; note what is missing.
3. Prefer one focused test per gap, covering the failure path as well.
4. Use the project test layout and naming conventions.
5. Run the new tests and report the command and result.

---
version: 2
description: Restructure code without changing behavior.
when_to_use: reducing duplication or improving names and boundaries
triggers: [refactor, cleanup, rename, extract]
success_criteria: [Behavior is unchanged, Tests pass before and after, The diff is mechanical and reviewable]
artifacts: []
allowed-tools: [read_file, edit_file, multi_edit, grep, glob, replace_symbol, test_runner]
context: inline
---

## Refactor workflow

1. Establish a green baseline with the relevant tests.
2. Make one mechanical change at a time; keep behavior identical.
3. Prefer symbol-aware edits (`replace_symbol`) over re-typing large blocks.
4. Run tests after each step; revert if behavior changes.
5. Summarize the structural change and the verification.

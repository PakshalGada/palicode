---
version: 2
description: Write the failing test first, then the smallest implementation.
when_to_use: adding behavior or fixing a bug with a clear reproduction
triggers: [tdd, test-first, red-green, bugfix]
success_criteria: [A failing test exists before the fix, The test fails for the right reason, The final suite passes]
artifacts: []
allowed-tools: [read_file, write_file, edit_file, grep, glob, test_runner]
context: inline
---

## TDD workflow

1. Write the smallest test that expresses the desired behavior.
2. Run it and confirm it fails for the expected reason.
3. Implement the minimum needed to pass.
4. Run the focused test, then the relevant suite.
5. Refactor only with tests green.

---
version: 2
description: Reproduce a CI failure locally, fix it, and verify.
when_to_use: a CI job or test suite is red
triggers: [ci, failing, build, pipeline, red]
success_criteria: [The failing command is reproduced, The smallest fix is applied, The previously failing command passes]
artifacts: []
allowed-tools: [read_file, grep, glob, run_shell, test_runner, edit_file]
context: fork
---

## CI fix workflow

1. Extract the failing command and the first error from the CI log.
2. Reproduce it locally with the same flags and environment.
3. Fix the root cause, not the symptom; avoid disabling checks.
4. Re-run the failing command, then the surrounding suite.
5. Report the command, the cause, and the verification.

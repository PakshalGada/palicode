---
version: 2
description: Write a pull request description with context, changes, and test plan.
when_to_use: opening or updating a pull request
triggers: [pr, pull request, describe, summary]
success_criteria: [Summary states the why, Test plan lists commands and results, Risks and follow-ups are explicit]
artifacts: [pr-description.md]
allowed-tools: [git_diff, git_log, read_file, grep]
context: inline
---

## PR description workflow

1. Summarize the problem and why the change is needed.
2. List the behavioral changes, not the file-by-file diff.
3. Add a test plan with exact commands and observed results.
4. Call out risks, migrations, and follow-ups.
5. Keep it short enough to review in one screen.

---
version: 2
description: Turn reviewed changes into a focused commit.
when_to_use: the worktree is reviewed and ready to commit
triggers: [commit, stage, git]
success_criteria: [Only intended files are staged, The message follows project style, The commit is verified with git status]
artifacts: []
allowed-tools: [run_shell, git_status, git_diff, git_log]
context: inline
---

## Commit workflow

1. Inspect `git status` and `git diff` to confirm the intended files.
2. Stage only those files; never sweep in unrelated changes.
3. Write a short imperative or `type: summary` message following repo history.
4. Commit and verify the result with `git status` and `git log -1`.
5. Do not push unless explicitly asked.

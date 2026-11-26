---
version: 2
description: Explain the repository, build, tests, and where to start.
when_to_use: joining a repository or orienting a new teammate
triggers: [onboard, explain, architecture, setup, start]
success_criteria: [Build and test commands are verified, Key directories are named, One concrete first task is suggested]
artifacts: [onboarding.md]
allowed-tools: [read_file, grep, glob, repo_map, list_dir, run_shell]
context: inline
---

## Onboarding workflow

1. Read the README, manifests, and CI configuration.
2. Identify the build, run, and test commands; verify them if possible.
3. Map the main directories and entry points using the repo map.
4. Summarize the architecture in a few paragraphs with file paths.
5. Suggest one small, concrete first task and where to start.

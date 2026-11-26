---
version: 2
description: Upgrade dependencies safely and verify the build.
when_to_use: bumping a package, lockfile, or toolchain version
triggers: [upgrade, dependency, bump, lockfile]
success_criteria: [Lockfile is updated consistently, Build and tests pass, Breaking changes are called out]
artifacts: []
allowed-tools: [read_file, edit_file, run_shell, test_runner, grep]
context: inline
---

## Dependency upgrade workflow

1. Find the current version and the target version.
2. Read the release notes or changelog for breaking changes.
3. Update the manifest and lockfile together.
4. Build, then run the test suite.
5. Report the old/new versions and any code changes required.

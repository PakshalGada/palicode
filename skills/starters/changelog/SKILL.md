---
version: 2
description: Turn commits into user-facing release notes.
when_to_use: preparing a release or changelog entry
triggers: [changelog, release, notes]
success_criteria: [Entries are grouped by user impact, Breaking changes are first, No internal-only noise]
artifacts: [CHANGELOG.md]
allowed-tools: [git_log, git_diff, read_file, write_file]
context: inline
---

## Changelog workflow

1. Read the commits since the last release.
2. Group entries by user impact: added, changed, fixed, removed, security.
3. Put breaking changes and migrations first.
4. Write in the user's terms; omit internal refactors with no visible effect.
5. Preserve the existing changelog format.

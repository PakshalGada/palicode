# GitHub Actions

palicode can run in CI without a terminal. The CLI prints plain text and exits
non-zero on failure, so each flow can be a workflow step.

## PR review

```yaml
name: palicode review
on:
  pull_request:

jobs:
  review:
    runs-on: ubuntu-latest
    permissions:
      contents: read
      pull-requests: write
    steps:
      - uses: actions/checkout@v4
      - uses: dtolnay/rust-toolchain@stable
      - run: cargo build --release
      - name: Review
        env:
          GITHUB_TOKEN: ${{ secrets.GITHUB_TOKEN }}
          OPENAI_API_KEY: ${{ secrets.OPENAI_API_KEY }}
        run: |
          ./target/release/palicode review --pr "${{ github.event.pull_request.number }}" --comment --yes
```

`--comment` requires `--pr`; without `--yes` (or an interactive terminal) a
review is printed but not posted.

## Implement an issue

```yaml
name: palicode issue
on:
  issues:
    types: [labeled]

jobs:
  implement:
    if: github.event.label.name == 'palicode'
    runs-on: ubuntu-latest
    permissions:
      contents: write
      pull-requests: write
      issues: read
    steps:
      - uses: actions/checkout@v4
        with: { fetch-depth: 0 }
      - run: cargo build --release
      - env:
          GITHUB_TOKEN: ${{ secrets.GITHUB_TOKEN }}
          OPENAI_API_KEY: ${{ secrets.OPENAI_API_KEY }}
        run: ./target/release/palicode issue "${{ github.event.issue.number }}" --yes
```

The flow checks for a clean worktree, creates an `issue-<n>-<slug>` branch, runs
the agent, verifies, commits, pushes, and opens a PR with `gh`.

## CI failure fixer

```yaml
name: palicode ci fix
on:
  workflow_run:
    workflows: ["ci"]
    types: [completed]

jobs:
  fix:
    if: github.event.workflow_run.conclusion == 'failure'
    runs-on: ubuntu-latest
    permissions:
      contents: write
      actions: read
    steps:
      - uses: actions/checkout@v4
      - run: cargo build --release
      - env:
          GITHUB_TOKEN: ${{ secrets.GITHUB_TOKEN }}
          OPENAI_API_KEY: ${{ secrets.OPENAI_API_KEY }}
        run: ./target/release/palicode ci fix --run "${{ github.event.workflow_run.id }}" --yes
```

## Requirements

- `gh` must be installed and authenticated (the workflow job's `GITHUB_TOKEN` is
  enough when `GH_TOKEN` is exported).
- Provider credentials must be present in the environment.
- Nothing is pushed, commented on, or opened without `--yes` or an interactive
  confirmation.

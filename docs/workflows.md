# Workflows

A workflow is a TOML DAG run with subagents.

```toml
name = "release-check"
description = "Inspect, fix, verify"
agent_budget = 16
max_parallel = 2

[[steps]]
name = "inspect"
phase = "explore"
prompt = "Inspect the working tree."

[[steps]]
name = "fix"
phase = "build"
prompt = "Fix the issues from inspect."
depends_on = ["inspect"]

[[steps]]
name = "verify"
phase = "verify"
prompt = "Verify the fix."
depends_on = ["fix"]
```

## Budgets and parallelism

- `agent_budget` caps the number of delegated agents started. Remaining steps
  are marked skipped with `agent budget exhausted`.
- `max_parallel` caps concurrent steps (1–32).
- `phase` groups steps. Phases run in first-appearance order; ready steps from a
  later phase wait until the current phase's ready set is empty.
- Failed steps skip their dependents; independent branches continue.
- A workflow exits non-zero unless every step completed.

## Controls

Active runs are registered in a process-local registry. `pause` stops launching
new steps at the next boundary, `resume` continues, and `stop` marks remaining
steps skipped with `workflow stopped`. The TUI `/tasks` pane exposes these as
`p` and `x`; the persisted run status reflects `paused`, `stopped`, or
`completed`.

## Run state

Each run is stored in `workflow_runs` with status, agents started/budget, phase
summary, and the full JSON report. The CLI prints the report; `--json` emits the
machine-readable form.

## TUI view

In the TUI, `/workflows` (or `/runs`) opens the run list. `j`/`k` select, Enter
opens the pretty JSON report, `q` closes. The list refreshes from SQLite, so CLI
runs appear in the TUI.

```bash
palicode workflow release.toml
palicode workflow release.toml --check
palicode workflow release.toml --json
```

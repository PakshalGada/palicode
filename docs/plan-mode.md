# Plan review

palicode's plan agent researches and writes a plan without changing project
files. It may only write `.palicode/PLAN.md`.

## Flow

1. Switch to Plan with `Shift+Tab`, `Ctrl+P`, `/mode plan`, or `--agent plan`.
2. Ask for a plan. The agent writes `.palicode/PLAN.md`.
3. The agent calls `submit_plan`. The turn stops and the review overlay opens.
4. Press `a` to approve or `r` to request changes. Press `c` to add a line
   comment before requesting changes. `↑`/`↓` scroll, `q` closes.
5. Approval switches to the build agent, keeps the conversation, and adds an
   implementation instruction to the next turn.

## Persistence

Plan state (`inactive`, `planning`, `review`, `approved`), the plan path, and
the revision are stored in SQLite. Resuming a session restores the state, and
compaction pins the plan path plus a short excerpt.

## Headless

`palicode run --agent plan "..."` returns the submitted plan as a
`plan_submitted` event. `palicode run --mode plan ...` is read-only; use
`--agent plan` when the plan file should be written.

## Limits

- The plan agent cannot edit any other file, including configuration.
- `submit_plan` only reads an existing non-empty plan file.
- Approval is per session; starting a new plan increments the revision.

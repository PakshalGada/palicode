# Subagents

`task` delegates a self-contained job. Anonymous tasks are read-only research
by default. Named agents from `.palicode/agents/*.md` can carry their own
tools, capability, model, and edit policy.

## Lifecycle

- `background = true` starts a child in the background.
- The parent receives a report when the child finishes.
- `continue_from` resumes a persisted sidechain.

## Steering

| Tool | Purpose |
|---|---|
| `list_subagents` | ids, status, model, worktree |
| `send_subagent_message` | `steer`, `queue`, or `interject` |
| `wait_subagent` | wait for a final report |
| `kill_subagent` | stop a child, preserving its partial transcript |

`steer` delivers at the next safe point, `queue` waits for the current turn,
and `interject` interrupts the active turn before delivering.

## Capability

Agent frontmatter or `[agents.<name>]` config:

```toml
capability = "read-only"   # read-only | read-write | execute | all
max_depth = 2
max_steps = 32
background = false
```

Capabilities map to tool subsets; `tools`, `deny`, and `deny_edits` still apply.

## Worktrees

`task` with `worktree = true` runs the child in a kept git worktree. Inspect,
apply, or remove it with:

```bash
palicode worktree list
palicode worktree apply <path>
palicode worktree remove <path>
```

Applying first checks that the main tree has no tracked changes, then runs
`git apply --3way`.

## TUI

The agents rail shows live status. `Enter` opens the child transcript, `m`
composes a message, `x` stops the child, and `a` applies a worktree diff.

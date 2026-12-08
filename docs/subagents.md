# Subagents

`task` delegates a self-contained job. Anonymous tasks are read-only research
by default. Two built-in subagents are always available:

- `explore` — read-only investigation; reports `path:line` findings. Prefer
  this for research so the primary context stays small.
- `general` — full toolset (`tools: ["*"]`); implements a self-contained task
  end-to-end and verifies it. Delegating it is a mutating action: the
  permission engine asks (or denies in plan mode) exactly like a direct edit.

Named agents from `.palicode/agents/*.md` can carry their own tools,
capability, model, and edit policy.

## Lifecycle

- `background = true` starts a child in the background.
- While a child runs, its tool calls and results stream to the parent bus as
  `SubagentActivity` events; the agents rail shows the current activity line.
- When the parent finishes a turn with unread background results, those
  results are injected into the turn and the model continues without waiting
  for a new prompt.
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
max_depth = 2              # recursion limit for this agent's own delegations
max_steps = 32             # step cap for this agent's runs (overrides the global)
background = false
```

Both `max_depth` and `max_steps` are enforced. `max_depth` defaults to the
global limit (2) and may tighten it; `max_steps` overrides
`general.max_subagent_steps` (default 32) and is not clamped to it.
Capabilities map to tool subsets; `tools`, `deny`, and `deny_edits` still
apply.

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

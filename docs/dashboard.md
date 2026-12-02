# Dashboard and session actions

`palicode dashboard` is a live multi-session view. Local and remote
(`dashboard --server ...`) backends share the same keyboard model.

## Keys

| Key | Action |
|---|---|
| `j`/`k` | select |
| `Enter`/`i` | queue a prompt |
| `g` | start a goal |
| `z` | pause the goal |
| `u` | resume the goal |
| `s` | stop the goal |
| `c` | clear the goal |
| `p` | pin/unpin |
| `r` | rename (prefilled; Enter saves) |
| `a` | archive/unarchive |
| `v` | show/hide archived sessions |
| `t` | toggle the task/detail pane |
| `R` | refresh |
| `n` | new session |
| `x` | interrupt |
| `d` | remove |
| `q` | quit |

Pinned sessions sort first. Archived sessions are hidden unless `v` is active.
The task pane shows the selected session's agent, model, queue, turns, goal,
last turn steps/tool calls/cost, and cwd.

## TUI tasks pane

`/tasks` opens the grouped task pane: subagents, background processes/monitors,
and active workflows. `p` pauses/resumes a workflow, `x` stops a workflow or
background process, `j`/`k` select, and `q` closes. Active workflow controls are
also available through the workflow registry API.

## Persistence

`sessions.title` stores renames. The `session_flags` table stores `pinned` and
`archived`, so both survive restarts. The HTTP API exposes:

```text
POST /v1/sessions/:id/pin       {"pinned": true}
POST /v1/sessions/:id/archive   {"archived": true}
POST /v1/sessions/:id/rename    {"title": "New title"}
```

`palicode serve` snapshots include `pinned` and `archived`, so the browser and
remote dashboard see the same state.

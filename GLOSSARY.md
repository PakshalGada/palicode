# Glossary

Domain language for palicode. Implementation-free by design.

- **TUI** — the alternate-screen terminal client launched by `palicode` and
  resumed with `palicode resume`. Distinct from the **dashboard**, the separate
  multi-session screen.
- **Dashboard** — the multi-session overview screen, local or remote.
- **Focus layout** — the default single-column layout: header, transcript,
  composer, footer.
- **Panes layout** — the optional multi-column layout with a **sidebar**,
  transcript, and **rail**.
- **Transcript** — the scrollable conversation: user prompts, assistant turns,
  tool cards, info, and errors.
- **Turn** — one user prompt and everything produced in response to it.
- **Composer** — the text input where the next prompt is typed.
- **Thinking card** — the view of a model's reasoning for a turn.
- **Tool card** — the transcript entry for one tool call, with status, summary,
  and expandable output.
- **Overlay** — a modal surface above the layout (help, pickers, approvals,
  plan review).
- **Rail** — the right-hand pane group (Agents, Todos, Diff, Tools) in Panes.
- **Sidebar** — the session list pane in Panes.
- **Queue** — prompts accepted while a turn is running, dispatched when it ends.
- **Stash** — drafts parked and restored later in the same session.
- **Steer** — interrupting the running turn to dispatch a queued prompt
  immediately.
- **Checkpoint** — a restorable point covering conversation and/or files.
- **Theme** — a named palette and glyph set.
- **Theme token** — one semantic color in a theme.
- **Density** — how much of a tool card's output is shown when collapsed.
- **Follow** — whether the transcript auto-scrolls to new content.

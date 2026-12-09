# 0001 — TUI layout and reference products

## Status

Accepted (2026-12-09).

## Context

Three mature terminal coding agents define user expectations: Claude Code,
OpenCode, and Grok Build. They disagree on fundamentals: Claude Code defaults to
native terminal scrollback, OpenCode to a full-screen multi-pane TUI, Grok Build
to a full-screen TUI with panes and dashboards. palicode already ships an
alternate-screen ratatui client with a Focus layout by default and an opt-in
Panes layout.

Cloning one product would discard what palicode already does well and would
diverge from the other two references. Making a three-column Panes layout the
default would hurt narrow terminals and break existing muscle memory.

## Decision

- **Focus remains the default layout.** Panes is opt-in and first-class at
  ≥100 columns.
- Reference products are assigned per dimension: **Claude Code** for the
  transcript, thinking cards, navigation, and checkpoints; **Grok Build** for
  the composer, queue, stash, panes, and task views; **OpenCode** for the diff
  reviewer, approvals, and theming.
- **Native-scrollback "classic" mode is deferred.** It may arrive later as a
  separately gated mode.
- Key bindings are additive; mouse copy and bracketed paste must not regress.

## Alternatives considered

1. **Clone Claude Code.** Rejected: loses diff review, task panes, and mouse UX
   that depend on the alternate screen.
2. **Make three-column Panes the default.** Rejected: narrow terminals and
   existing Focus habits; Panes needs responsive work first.
3. **Native scrollback first.** Rejected: removes the strongest existing
   surfaces and makes in-TUI diff review much harder.

## Consequences

- The alternate-screen trade-offs (no terminal-native search, no
  `Cmd+F`) are mitigated by an in-transcript search overlay, `/export`, and a
  possible later classic mode.
- Mixing references requires a parity map so the result stays coherent rather
  than a patchwork.
- Panes carries additional responsive, resize, and persistence work.
- Panes users get a richer layout; Focus users see only additive changes.

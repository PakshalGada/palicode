# Memory v2

Durable memory is plain Markdown under a global or workspace root.

```text
<root>/topics/*.md
<root>/observations/_inbox/*.md
<root>/observations/_archive/*.md
<root>/MEMORY.md
```

- Global root: the platform data directory (`.../palicode/memory/global`).
- Workspace root: `.palicode/memory` in the repository.

## Commands

```bash
palicode memory remember "Release with cargo run -- release"
palicode memory remember --global "Prefer small commits"
palicode memory observations
palicode memory dream
palicode memory flush
```

TUI/REPL: `/remember <note>`, `/dream`, `/flush`.

`/dream` merges inbox observations into `topics/observations.md`, deduplicates
by appending only new notes, archives the source files, and rebuilds
`MEMORY.md`. The system prompt includes up to 8 KB per scope from the index plus
recent inbox notes; topic files are read on demand with `read_file`.

No network calls are made and no memory is written outside the two roots.

# palicode roadmap: parity with Claude Code and OpenCode

Status baseline (verified 2026-11-10): 411 unit tests + HTTP/catalog/import/remote-attach integration tests
pass, `cargo fmt --check` clean,
`cargo clippy --all-targets -- -D warnings` clean, release binary 24 MB,
30 ms startup, 9.2 MB RSS.

## Implemented so far

- Native Anthropic Messages API provider: streaming text/thinking/tool calls,
  images, tool results, retries (`src/provider/anthropic.rs`).
- Embedded model catalog (`assets/models.json`): context limits, max output,
  tools/vision/reasoning flags, and input/output/cache pricing, used by context
  accounting and `/cost`; config rates override the catalog. `palicode models
  --refresh` fetches models.dev, normalizes the same fields, atomically caches
  them, and falls back to the last good cache or embedded catalog offline. 1M-context models
  (Claude 4.5/5.5, Gemini, GPT-4.1/5.1/5.2, Qwen3.5) are recognized, and
  `general.context_window` forces an explicit window.
- Cache-token accounting for OpenAI `cached_tokens` and Anthropic
  `cache_read_input_tokens` / `cache_creation_input_tokens`.
- `palicode auth set|list|remove` with 0600 credentials.
- MCP tools and prompts: `list_mcp_tools`, `call_mcp_tool`,
  `list_mcp_prompts`, `get_mcp_prompt` (plus existing resources), over stdio,
  streamable HTTP (JSON/SSE responses, `Mcp-Session-Id`), or legacy
  GET-endpoint SSE with endpoint discovery and response correlation.
- MCP OAuth/access tokens stored in `credentials.toml` via
  `palicode auth mcp-set|mcp-list|mcp-remove`; `oauth=true` sends a bearer token
  and refreshes it via `oauth_token_url` on expiry or HTTP 401, preserving or
  rotating the refresh token.
- `todo_write` / `todo_read` with one-in-progress enforcement, a TUI pane,
  and SQLite persistence across `resume`/session switches.
- `git_commit` / `git_branch` / `git_pr` safe mutation tools.
- `[tools.formatters]` run after file edits, with `{file}` substitution and
  timeout/failure reporting.
- Persistent LSP client with per-language servers, `initialize`/`didOpen`/
  `didChange`, diagnostics, definition, references, document/workspace symbols,
  and rename (with optional `apply=true` workspace edits).
- Multi-step `/undo [n]` and `/redo` on top of the existing file history.
- `palicode search <query>` across stored sessions (`--json`, `--limit`).
- JSON-RPC plugins from `.palicode/plugins/*.toml`: manifest-declared tools,
  commands, skills, agents, inline/file hooks, `plugin__<name>__<tool>`
  registration, permission/timeout integration, `palicode plugin
  list|install|update|remove|search`, marketplace indexes, install records, and
  mock-plugin tests.
- Auto-memory candidates from `#` notes and durable user instructions, stored
  per project in SQLite with deduplication; `/memory merge|dismiss`,
  `palicode memory list|merge|dismiss`, and merge into `PALICODE.md`.
- Session import (`palicode import --from claude|opencode|codex`) converts
  JSONL transcripts and OpenCode V2 SQLite into native checkpoints.
- Multi-session dashboard (`palicode dashboard`) with background sessions,
  ordered prompt queues, interrupt/remove, goal loops with completion markers
  and round caps, plus dependency-aware subagent workflows (`palicode workflow`).
- Session fork (`/fork`, `palicode sessions fork`) copies messages, plan, and
  todos; share exports Markdown/JSON (`/share`, `palicode sessions share`) with
  secret redaction.
- MIT license + Cargo release metadata; tag-triggered GitHub Release publishing
  with per-asset checksums/`SHA256SUMS`; `palicode update [--check]` with
  download verification and atomic replacement.
- Shared HTTP service (`palicode serve`) backed by the background
  `SessionManager`: queued turns, goals, interrupt/delete, SSE snapshots, and a
  browser dashboard (`palicode pair`) with bearer auth; remote attach via
  `palicode tui --server` / `palicode dashboard --server`.
- ACP stdio adapter (`palicode acp`): `initialize`, `session/new`,
  `session/prompt`, `session/cancel`, and streamed `session/update` events for
  editors such as Zed.
- VS Code extension (`editors/vscode`): launches/connects to `palicode serve`,
  chat webview, selection prompt, and `vscode.diff` review of changed files;
  Node tests cover the HTTP/SSE client and diff parser. `vsce`/`ovsx` packaging
  scripts and a `vscode-v*` publish workflow produce the VSIX.
- Windows support: PowerShell/cmd script generation, Windows Job Object child
  containment for timeouts/background stops, drive/home path handling, CRLF
  preservation tests, `install.ps1`, `scripts/verify-windows.ps1`, and a
  Linux/macOS/Windows CI matrix.
  Windows file/network isolation is explicitly out of scope (Job Objects contain
  process trees; use WSL for bubblewrap semantics).
- Rust SDK (`palicode::sdk`) plus TypeScript/Python clients in `sdk/`; an
  integration test drives one turn over HTTP and asserts auth + SSE.
- `/cost`, `/usage`, `/todos`, `/theme` commands in TUI and REPL.
- TUI responsive layout: 60x16 minimum, adaptive side panes, `Ctrl+B` sidebar,
  `Ctrl+E` rail, Unicode display-width truncation/marquee.
- TUI prompt composer expands vertically with wrapped text; typing `/` opens a
  filtered built-in/custom-command/skill picker, and `@` opens the file picker.
- TUI thinking cards with `z` toggle; expanded theme registry (tokyo-night,
  catppuccin, gruvbox, dracula, solarized, high-contrast).
- OSC 9 + BEL notifications for approvals, questions, errors, and turn end.

## Positioning

palicode should not try to match every surface. Win on:

- one fast Rust binary (no Node/Bun runtime, 30 ms startup);
- local-first privacy (Ollama, no telemetry by default);
- strong sandbox + granular permissions;
- the best terminal diff-review workflow (accept/reject per hunk);
- deterministic headless output and JSON-schema validation;
- built-in verify/test loop.

Match Claude Code and OpenCode on the daily-driver terminal features below.

## Gap matrix

| Capability | palicode today | Claude Code | OpenCode | Priority |
|---|---|---|---|---|
| Native Anthropic Messages API | native streaming, images, thinking, prompt caching | native | via SDK | Done |
| OAuth / `auth login` | browser PKCE + device flow + refresh for `xai`; reusable OAuth framework; API keys for others | subscription/OAuth | `/connect`, OAuth | P1 |
| Provider presets | 10 built-in OpenAI-compatible/Anthropic presets + config blocks | custom models | models.dev catalog | P1 |
| Model catalog, context, pricing | embedded catalog + `models --refresh` models.dev cache with offline fallback | yes | models.dev | Done |
| MCP tools + prompts | resources only (`src/tools/mcp.rs:3`) | yes | yes | P0 |
| Todo/task list tool | plan steps only | `TodoWrite` | yes | P0 |
| `/cost`, usage, cache tokens | status line + budget only | yes | yes | P0 |
| Desktop/terminal notifications | no | yes | yes | P0 |
| Plugins / custom tools | tools, commands, skills, agents, hooks, install/update/remove, marketplace indexes | marketplace | plugins + custom tools | Done |
| Local server + SDK + ACP | shared manager, queued turns, goals, SSE, browser dashboard, remote TUI/dashboard attach, SDK/ACP | Agent SDK | server, SDK, ACP | Done |
| IDE integration | no | VS Code/JetBrains | IDE extension | P1 |
| Git commit/branch/PR tools | read-only git | yes | yes | P1 |
| Formatters / lint on edit | hooks only | yes | formatters | P1 |
| Multi-step undo/redo | last-turn file rewind only | checkpoints | undo/redo | P1 |
| Full LSP (nav, diagnostics, rename) | one-command diagnostics | IDE/LSP | multi-server LSP | P1 |
| Session search/fork/share/import | list/resume/search, fork/share, Claude/Codex/OpenCode import | yes | share/fork | Done |
| Multi-session dashboard | background sessions, queued prompts, goals, workflows | yes | dashboard + subagents | Done |
| Auto-memory | manual `# note` | learns across sessions | no | P1 |
| OpenTelemetry | no | yes | yes | P2 |
| Windows native | Unix-first sandbox | yes | WSL/Windows | P2 |
| Release/update/license | MIT license, GitHub Releases, checksums, `palicode update`, Homebrew tap rendering, npm package | yes | winget/AUR | Done |
| Scheduled/remote sessions | no | yes | no | skip |

Already ahead: binary startup and memory, built-in test runner, permission
deny/ask/allow engine, bubblewrap/sandbox-exec isolation, hunk-level diff
review, headless `--json-schema`, file rewind, disposable worktrees, secret
redaction.

## Tier 0 — compete on day one (about 2 weeks)

### 1. Provider layer v2
- `src/provider/anthropic.rs`: Messages API, `x-api-key` + `anthropic-version`,
  SSE `text_delta` / `thinking_delta` / `input_json_delta`, `tool_use` and
  `tool_result` mapping, prompt caching, `count_tokens`.
- `src/provider/catalog.rs`: embedded `assets/models.json` with context,
  max output, tools/vision/reasoning flags, input/output/cache pricing;
  refresh from models.dev via `palicode models --refresh`.
- Extend `ProviderConfig` with `headers`, `fallback`, `reasoning`, `timeout`,
  `max_retries`.
- `palicode auth login|list|logout <provider>` with OAuth PKCE, stored through
  `src/credentials.rs`.
- Acceptance: mock-SSE tests; fallback on 429; `palicode models --refresh`.

### 2. Full MCP
- Extend `src/tools/mcp.rs`: `tools/list`, `tools/call`, `prompts/list`,
  `prompts/get`, HTTP/SSE transports, OAuth, dynamic
  `mcp__<server>__<tool>` registration.
- Permission rules per MCP tool; honor `readOnlyHint`.
- Acceptance: mock server exposes one tool and one prompt; registration,
  permission gate, and call are tested.

### 3. `todo_write`
- `src/tools/todo.rs`, state migration v2 with `todos` table, TUI sidebar
  section, `/todos` command.
- Exactly one `in_progress` item; survives `resume`.
- Acceptance: three-item list survives restart and renders live status.

### 4. Cost, usage, notifications
- `/cost` and `/usage` from catalog pricing plus cache tokens; budget warnings.
- `src/notify.rs`: OSC 9/777, `notify-send`/`osascript`, bell, terminal-title
  progress; `general.notify = "auto|always|never"`.

### 5. Docs
- Copy this file to `ROADMAP.md`.
- Add the README comparison section from `README-comparison.md`.

## TUI 3.0 — make the terminal UI a reason to choose palicode

Current state (verified in `src/ui/`):
- Fixed 5-column layout (18/62/18) with a hard 100x22 minimum; below that it
  only prints "Terminal too small" (`app.rs:3039`).
- Right rail is Plan + Agents only; no Tasks/Todo/Diff tabs.
- One crowded status line with hardcoded hints (`app.rs:3521`).
- Only `mono-dark` / `mono-light` (`theme.rs`); no custom palettes or 256-color
  fallback.
- Width math uses `chars().count()` rather than display width, so CJK/emoji
  misalign (`util.rs`, `truncate_chars`, `marquee_text`).
- `ReasoningDelta` only sets `status_text = "thinking"`; the reasoning text is
  discarded (`app.rs:2842`).
- Tool output is plain text with a 4-line preview; expansion is only through
  the separate `t` overlay.
- No queued messages while busy, no turn-to-turn jump, no search highlighting.
- Sidebar has no search/filter/pin/rename/status badges.
- Mouse cannot resize panes, expand tool cards, or open links.
- Notification is BEL only; no OSC 9/777 or terminal-title progress (`app.rs:2670`).

### TUI batch 1 — responsive layout and panes (P0)
- Layout by size: >=140 cols three columns; 100-139 columns hide the right
  rail behind `Ctrl+B`; 70-99 columns single column with a tab bar; minimum
  60x18.
- Right rail tabs: Plan, Tasks, Agents, Diff, Tools (`Alt+1..5`, `[`/`]`).
- Collapsible sidebar (`Ctrl+B`) and rail (`Ctrl+R`), persisted in `[tui]`.
- Mouse-drag separators; double-click resets widths.
- Status bar with priority truncation and segments: mode, model, git branch +
  dirty, jobs, context bar, cost, clock. Move hints to a contextual footer.

### TUI batch 2 — composer and input (P0)
- Inline slash-command autocomplete with descriptions and argument hints.
- Incremental `Ctrl+R` history search; per-session draft persistence.
- Queue a follow-up message while the agent is busy, with a queued chip.
- Attachment tray for pasted images/files with remove/open.
- Vim motions in normal mode (`w/b/e`, `0/$`, `dd`, `yy`, `p`, `u`) and
  visual-selection copy.
- Multi-line indicator and Enter-vs-Ctrl+J hint.

### TUI batch 3 — transcript and streaming (P0)
- Collapsible "Thinking" card backed by `ReasoningDelta`, toggle `z`.
- Tool cards: inline header with icon/name/duration/exit code, click or Enter
  to expand, syntax-highlighted output, diff preview for edits, spill-file link.
- Turn navigation `[` / `]`; search hits with highlight and `n`/`N`.
- Message actions: `y` copy, `Y` copy code block, `o` open file/URL, `q` quote
  into composer.
- Error cards with retry (`r`), copy, switch-model action, and rate-limit
  countdown.
- Live tokens/s, elapsed, estimated cost, and cancel hint while streaming.

### TUI batch 4 — diff review (P1)
- File tree inside the diff pane with status icons and counts.
- Split view by default on wide terminals, unified on narrow; syntax
  highlighting and line numbers for changed lines.
- Inline comments on hunks, then send all comments to the model (`c`).
- Accept/reject all with confirmation; show verify/test result after accept and
  link failures back to lines.

### TUI batch 5 — themes and accessibility (P1)
- Theme registry: mono, tokyo-night, catppuccin, gruvbox, solarized, dracula,
  high-contrast; `[ui] theme`, `palicode theme list|set`, live F2 preview.
- 24-bit -> 256 -> 16-color fallback from `COLORTERM`; honor `NO_COLOR` and
  `TERM=dumb`; `--no-color`.
- Use `unicode-width` for all truncation, wrapping, and marquee; grapheme-aware
  cursor.
- Reduced motion (no spinner/marquee/blink) and colorblind-safe diff palette.
- Responsive popups and scrollbars.

### TUI batch 6 — sessions and navigation (P1)
- Sidebar search/filter (`/`), pin, rename (`r`), archive, status badges
  (active/interrupted/done), branch/worktree, model.
- Group by project/date; collapse state persisted.
- Session preview on hover/Space; fork from a message.
- Command palette: fuzzy scoring, recents, keybinding display, categories.

### TUI batch 7 — feedback and onboarding (P1)
- First-run wizard: provider -> auth -> model -> trust -> sample prompt.
- Terminal title `palicode · <project> · <state>`; OSC 9/777 notifications for
  turn completion and approvals; configurable.
- Background-job chip with count; `/processes` overlay.
- Colored context meter with 70/85/95% warnings and one-key `/compact`.
- Opt-in update check on startup.

### TUI batch 8 — performance and testing (P0/P1)
- Benchmark 10k/100k-line transcripts; target <16 ms/frame in release.
- `TestBackend` snapshot tests at 80x24, 100x30, 140x40, 200x50.
- Interaction tests for palette, queue, todo, and diff accept.
- Fuzz long lines, wide characters, and ANSI escapes.
- `PALICODE_TUI_DEBUG=1` frame-timing overlay.

Acceptance: works at 80x24 / 100x30 / 140x40 without panic; every pane
reachable by keyboard; CJK/emoji alignment test; 10k-line render under 16 ms;
`cargo test`, `cargo fmt --check`, and `cargo clippy --all-targets` clean.

## Tier 1 — daily-driver parity (about 4 weeks)

6. Git write tools: `git_stage`, `git_commit`, `git_branch`, `git_pr` (`gh`),
   approval rules, no force-push, run `verify_command` before commit.
7. Formatters: `[formatters.<glob>]` config, run on changed files after edits,
   feed diagnostics back, `--no-format`, mtime dedupe.
8. Undo/redo: bounded per-turn snapshot ring in `src/tools/file_history.rs`
   plus state; `/undo [n]`, `/redo`, `/checkpoints`.
9. Full LSP client: `src/lsp/mod.rs` initialize/didOpen/didChange, diagnostics
   cache, definition/references/symbols/rename, per-language config.
10. Session UX: auto titles, SQLite FTS5 search (`/search`), `/fork`, `/share`,
    `--add-dir` multi-root sandbox.
11. Auto-memory: propose `PALICODE.md` diffs from corrections for approval.
12. Accurate context: tiktoken and Anthropic `count_tokens`, microcompact,
    prompt caching.

## Tier 2 — ecosystem (about 6-8 weeks)

13. `palicode serve`: HTTP + SSE/WebSocket sessions/events, OpenAPI, token auth;
    generated TS/Python SDKs.
14. ACP adapter for Zed/Neovim.
15. Plugins/custom tools: `.palicode/plugins/*.toml`, JSON-RPC tool servers,
    manifest permissions, git install.
16. VS Code extension over `serve` (inline diffs, @-mentions, plan review).
17. OpenTelemetry traces/metrics and `/stats`.
18. Windows: PowerShell shell, Job Object sandbox, CI matrix.

## Tier 3 — differentiators

- Benchmark suite vs opencode/claude: cold start, turn latency, large repo,
  memory; CI regression gate.
- Sandbox depth: Landlock/seccomp, per-tool network policy.
- Auto test -> fix -> format -> lint loop with coverage delta.
- Public eval harness (terminal-bench/SWE-bench subset) tracking pass rate,
  cost, latency, turns.
- Make hunk-level diff review the headline feature.

## First sprint (commit order)

1. `catalog.rs` + pricing/capability model.
2. `anthropic.rs` + wire tests.
3. `auth login` + credential storage.
4. MCP tools/prompts/transports + tests.
5. `todo_write` + TUI pane + migration.
6. `/cost`, `/usage`, notifications.
7. `ROADMAP.md` + README comparison section.

Every commit: `cargo test`, `cargo fmt --check`,
`cargo clippy --all-targets -- -D warnings`, plus a mock-provider or mock-MCP
integration test. Target after Tier 0: 340+ tests and a working
`palicode models --refresh` demo.

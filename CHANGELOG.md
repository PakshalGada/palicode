# Changelog

## Unreleased

- **TUI 3.0:** the transcript now supports turn focus (`[`/`]`), copy/quote
  actions (`y`/`Y`/`Q`), per-turn tool toggles (`o`), click-to-expand tool
  cards, compact/normal/verbose density (`/density`), syntax-highlighted
  expanded output, thinking-card durations, and an incremental transcript
  search overlay (`Ctrl+F`, `n`/`N`). The composer gains a five-slot stash
  (`Ctrl+S`), incremental history search (`Ctrl+R`), an external-editor
  hand-off (`Alt+G`), steer (`Ctrl+Enter` while busy), `@file#line-range`
  expansion, and persisted drafts/queues/stashes. Panes gets responsive
  breakpoints, four rail tabs (`Alt+1..4`), drag-to-resize separators, and
  configurable widths. Themes gain a live picker (`/theme`), `palicode theme
  list|set`, and colorblind-safe diff colors (`[tui] colorblind_diff`).
- **OpenCode Go routing:** the Console→Go retry now recognises the newer
  “not your Go subscription / balance is empty” 402 body, and a successful
  retry makes later requests use the Go gateway directly. Built-in presets with
  usable credentials (including `opencode-go`) appear in the provider palette,
  and `/provider <name>` switches to them.
- **Select-to-copy:** drag with the left mouse button across the transcript,
  diff, or agents pane to highlight text; releasing copies it through
  `wl-copy`/`xclip`/`xsel`/`pbcopy`/`clip`, falling back to OSC 52. `/copy` and
  the last-error copy use the same path.
- **Agent prompts rebuilt:** the `build` and `plan` system prompts are real
  role documents (embedded Markdown in `src/agents/prompts/`) covering
  approach, verification discipline, parallel tool calls, delegation
  strategy, and reporting. The default subagent prompt moved to Markdown too,
  and the base prompt gains the date and a parallel-call rule.
- **Built-in subagents:** `explore` (read-only research, cannot delegate) and
  `general` (full toolset, `tools: ["*"]`) ship with the binary and appear in
  the delegation index, so `task(agent="explore")` works out of the box.
- **Subagent enforcement:** per-agent `max_depth` (tightens the recursion
  limit) and `max_steps` (overrides `general.max_subagent_steps`, unclamped)
  from agent frontmatter are now enforced; previously they were parsed and
  ignored.
- **Delegation approval:** delegating a subagent whose resolved toolset can
  mutate the workspace is no longer auto-approved by the read-only `task`
  flag — it asks like a direct edit (and is denied in plan mode). The tool
  resolution behind the check is shared with the runner, so the gate and the
  child always agree.
- **Live subagent activity:** child tool calls, results, and status stream to
  the parent bus as `SubagentActivity` events; the agents rail shows the
  current line instead of waiting for the final transcript.
- **Background results wake the parent:** when a turn would end with unread
  background-subagent results, they are injected and the turn continues
  (bounded at two continuations) instead of waiting for the next prompt.
- **Proactive compaction:** `maybe_compact` now runs in the turn loop
  (bounded at two compactions per turn) so long turns free context before a
  provider overflow error; the reactive recovery path is unchanged.
- **Plan→build handoff:** approving a plan points the build agent at the
  approved plan file as its first instruction.
- **Plan review:** `submit_plan` stops the turn and opens a review overlay;
  approve to switch to Build or request changes. Plan state/path/revision
  persist in SQLite and survive compaction/resume.
- **Permissions v2:** ordered `[[permissions.policy]]` rules
  (`action`/`resource`/`effect`), per-agent capability and policy, external
  directories, saved project grants, a heuristic `auto` mode, and deny/ask-only
  managed policy. Legacy rules keep working; built-in denies and
  `.git`/`.palicode` protection still win.
- **Subagents v2:** addressable handles, `list_subagents`,
  `send_subagent_message` (`steer`/`queue`/`interject`), `wait_subagent`,
  `kill_subagent`, live status, and per-agent capabilities.
- **Local analytics:** `usage_events`, `tool_events`, `permission_events`, and
  `plan_events`; `palicode stats` reports cost, tokens, cache, per-model usage,
  and tool error rate/p50. Status-line commands receive a stable JSON payload.
- **Compatibility:** trusted projects load `.claude`, `.grok`, `.agents`, and
  `.cursor` skills, commands, and agents. Nested commands are supported.
- **Hooks v2:** command and HTTP hooks, `PostToolUseFailure`,
  `PermissionDenied`, `PostCompact`, worktree/file events, `updated_input`,
  `additional_context`, `replace_output`, and `fail_closed`.
- **Enterprise managed policy:** OS-standard managed TOML discovery, deny/ask-only
  enforcement, bypass and persistent-approval locks, and `palicode policy check`
  plus `doctor` reporting.
- **Code Mode (feature-gated):** `--features code-mode` adds a Rhai `execute`
  tool with read-only host functions, sandboxed paths, 200k operation/5s/64 KB
  limits, and no default-build dependency cost.
- **OpenTelemetry:** opt-in OTLP/HTTP JSON metrics and logs with
  session/model/tool/permission attributes and content gates for user prompts,
  tool details, and tool output. Disabled by default; collector failures never
  block a turn.
- **Workflow/goal controls and tasks pane:** pause/resume/stop active workflows,
  dashboard goal pause/resume/stop, and a `/tasks` pane grouping subagents,
  background processes/monitors, and workflows.
- **Workflows:** `agent_budget`, `max_parallel`, phase-ordered steps, budget
  exhaustion handling, persisted `workflow_runs`, phase summaries, non-zero
  exit on incomplete runs, and a TUI `/workflows` run report view.
- **Dashboard/session UX:** pin, rename, archive, archived filter, persisted
  session flags, task/detail pane, and remote HTTP endpoints for all three
  actions.
- **Plugin API v2:** `api_version = 2` manifests with version/engines/
  permissions, checksum and enabled state in install records,
  `plugin validate|test|enable|disable`, and a bidirectional host dispatcher for
  fs/http/process/store/session methods.
- **Batch reads:** `batch` runs up to 20 read-only tool calls in one turn.
- **Memory v2:** inspectable Markdown observations/topics under global and
  workspace roots; `/remember`, `/dream`, `/flush`, and
  `palicode memory remember|dream|observations`.
- **Formatter presets:** built-in rustfmt/gofmt/ruff/prettier/biome/shfmt/
  clang-format/etc. with first-success behavior.
- **OpenCode-style Plan/Build agents:** `PLAN` and `BUILD` are now plain
  primary agents. The plan agent keeps the full toolset (including shell) and
  only denies file edits, except for `.palicode/PLAN.md`; other tools follow the
  session permission rules. The structured planner, Plan panel, `/plan`
  command, plan executor, and `palicode plan` / `run --plan` entry points were
  removed. Switch with `Tab`, `Shift+Tab`, `Ctrl+P`, `/mode plan|build`, or
  `/agent plan|build`.
- **Unlimited agent loop:** `general.max_steps = 0` (the new default) removes the
  32-step ceiling. The loop ends when the model stops calling tools, like Claude
  Code/OpenCode. Headless `--max-turns` still sets an explicit cap.
- **No-progress guard:** exact repeated read-only calls are short-circuited,
  repeated output is detected, and the loop warns after 4 unproductive calls and
  stops after 8 (`no_progress_warn` / `no_progress_stop`).
- **Guaranteed final answer:** every turn ends with a tool-free final-answer
  phase when the model returns empty content, only reasoning, a truncated
  response, or hits a no-progress/safety limit. `/continue` resumes a partial
  turn. Truncated reasoning is no longer shown as the answer, and output tokens
  are bounded from the model catalog.
- **Better answers:** answer-first system prompt for questions, model-aware
  capability profiles (`flash`/`mini`/`small`/`free` ids get the compact tool
  set) and optional `critic_model` overrides.
- **Config:** split `max_subagent_steps` from the agent loop; added
  `max_output_tokens`, `max_tool_calls`, `max_tool_result_chars`,
  `research_reminder_calls`, and the no-progress knobs. Removed
  `max_plan_steps`, `planner_model`, and the `focus_plan` keybinding.

- TUI polish: consistent geometric glyph set (no emoji) with an ASCII fallback
  (`[tui] icons = "ascii"`), a true colorless theme for `NO_COLOR` and
  `color = "never"`, quieter defaults (`motion = "reduced"`, dots spinner), a
  percentage context meter instead of bar glyphs, and real stage labels in the
  header instead of random spinner verbs.
- Keyboard: `Ctrl+C` interrupts then quits on a second press, `q` confirms while
  a turn is running, `Esc` in normal mode returns to insert without clearing
  the draft, `Shift+Enter` inserts a newline on terminals with keyboard-protocol
  support (otherwise `Ctrl+J`), and the composer gains `Ctrl+A`, `Ctrl+W`,
  `Ctrl+U`, `Alt+Left/Right`, and multi-line Up/Down movement.
- **Command palette:** `Ctrl+K` now finds builtin slash commands (`/help`,
  `/rename`, …) instead of showing "no matches" for a slash query, falls back
  to commands when no app action matches, keeps insert mode after inserting a
  command, and replaces other pickers instead of being swallowed by them.
- Mouse wheel now scrolls pickers and overlays (previously unreachable), and
  scrolls approval/question modals.

- MCP server: `palicode mcp serve` exposes read-only tools over stdio JSON-RPC;
  `--full` adds mutating tools. `initialize`, `ping`, `tools/list`, and
  `tools/call` are implemented with the standard MCP protocol version.
- Slack/Discord notifications: opt-in webhook messages for approvals, errors,
  and turn completions, with redaction and non-blocking delivery.
- Integrations: GitLab issue/MR flows via `glab` (alongside GitHub `gh`), MCP
  setup examples for Playwright visual checks and Sentry/Grafana/Jira-style
  servers, and OpenAPI/Terraform/Kubernetes review starter skills.
- New docs: `docs/mcp-server.md`, `docs/notifications.md`,
  `docs/integrations.md`.

- Product flows: `palicode review --diff|--pr` (read-only review, optional PR
  comment), `palicode issue <ref>` (clean-worktree check, branch, implement,
  verify, commit, push, PR), and `palicode ci fix --run|--log` for failing CI.
  GitHub operations require `gh`; nothing is pushed or commented without
  `--yes` or confirmation. GitHub Actions examples are in
  `docs/github-actions.md`.
- `palicode health` scores format, lint, tests, dependency audits, docs, and CI
  configuration with a fix list, JSON output, and a local score history.
- `palicode architecture` renders a Mermaid graph from the symbol/import graph;
  `palicode explain [path] --diff` describes files, symbols, imports, and calls.
- `palicode release` bumps the version, groups commits into a changelog, and
  commits/tags/pushes behind `--yes`; dry-run by default.
- Architecture decision records: `palicode adr new|list|show|search`, stored in
  `.palicode/adr/` with the commit id and injected into agent prompts.
- `palicode init --template rust-cli|next-app|python-api|go-service` scaffolds a
  project and writes project config (verify command, formatter), conventions,
  and a starter review skill.
- Dashboard shows last-turn cost and a needs-attention count alongside goals,
  queues, and background sessions.

- Retrieval: opt-in local semantic index (Ollama embeddings, content-hashed
  symbol/window chunks, incremental SQLite cache) with a strict local-only
  default and no off-box calls unless `[semantic] allow_remote = true`.
- Hybrid retrieval merges vector neighbors with keyword hits, dedupes and
  budgets snippets, exposes a `retrieve` tool, and can auto-inject a small
  `<retrieved_context>` section for Core/Local turns.
- Repo map now records file-level calls; `palicode-index graph <symbol>` shows
  callers and the defining file's callees, and test-impact analysis uses call
  edges in addition to imports.
- Compaction pins the active plan, todos, changed files, and last verification
  result so long sessions keep intent; context reports already break down
  system/memory/tools/conversation usage.
- Search: `palicode search --kind session|symbol|code|all` across history, the
  repo map, and source text.

- Skills schema v2: typed inputs, required skills, success criteria, artifacts,
  triggers, background execution, and per-skill tests in `tests.toml`. Legacy
  SKILL.md files keep loading; invalid v2 skills are rejected with a clear error
  and `palicode skill lint` reports them.
- Skill platform commands: `skill list|lint|test|install|remove|health`, plus
  `skill pack list|install` for the 12 embedded starter skills (review,
  security-audit, test-gaps, perf-profile, tdd, refactor, upgrade-deps, ci-fix,
  commit, pr-describe, changelog, onboard). Installs record a version/checksum
  manifest (`skills.lock.json`), support starter names, local directories, and
  git URLs.
- Skill composition and discovery: required skills are rendered into the
  prompt, trigger/when-to-use matches are suggested to the model, fork skills
  can run in the background, and local per-model success/failure stats power a
  flaky-skill health report.
- `palicode record` turns a finished session into a reviewable v2 SKILL.md plus
  a transcript fixture and smoke test.
- `palicode conventions --refresh` detects stack, test layout, naming, and
  commit style, writes `.palicode/conventions.md`, injects it into prompts and
  the self-review pass, and can be edited by the user.

- Best-of-N: headless text runs can generate up to five diff-only candidates in
  isolated workspace copies (default three for local profiles), rank them
  statically (applies cleanly, no conflict markers, no test deletions, smaller
  diffs), then apply the winner and run verification. Failed candidates are
  reverted before the next one; token and USD budgets cap the run.
- Self-review: small-model turns review their own diff before finishing; concrete
  issues are fed back as a bounded continuation. Config `general.self_critique`.
- Verification: automatic post-edit verification is configurable for every
  profile (`general.auto_verify`) and can narrow `cargo test`/`pytest` to impacted
  test files from the repo map (`general.verify_impacted`).
- Symbol editing: `replace_symbol` and `insert_after_symbol` edit exact line
  ranges from the repo-map cache and refuse stale ranges. The indexer gains
  `codemod rename-symbol` (identifier-only, deterministic) and `palicode codemod`
  forwards to it.
- Guards: per-turn time/token budgets, a plan-step scope guard for out-of-scope
  edits, and `/rewind [turns]` for restoring up to ten turns of file changes.

- Phase 2 agents: built-in `build` and `plan` primaries, primary/subagent modes,
  `deny`, per-agent approval modes, exact-path `write_allow` for the read-only
  plan agent, and custom primaries from `.palicode/agents/*.md`. Switching agents
  preserves the conversation, updates tools/prompt/mode/model, and persists the
  choice per session across restarts.
- Tab switches primary agents in normal mode (Ctrl+Tab moves panes/views);
  `/agent`, `/agent <name>`, and `/agent next|prev` work in the TUI; `--agent`
  works for `run`, `repl`, `plan`, and the TUI. `palicode agents [--json]` lists
  all definitions. ACP (`session/agents`, `session/set_agent`) and the HTTP
  SDK (`POST /v1/sessions/:id/agent`, `Client::set_agent`) expose the same.
- TUI productivity: agent/model/context/cost/git-branch in the status line,
  activity text while working, a turn summary card (files, diff stat, tools,
  duration), tool-card fix hints, diff pending-hunk navigation (`n`/`N`), a
  review-complete commit gate (`C`), agent actions in the command palette,
  refreshed help, welcome onboarding with detected verify command, session
  rename (`/rename`), and `PALICODE_PLAIN` for a monochrome, no-motion mode.

- Deterministic recovery: per-tool failure playbooks, a loop guard that blocks
  an identical failing call after it has failed twice (and stops the turn after
  three detections), a shared `run_verify()` used by plan execution and the turn
  loop, automatic post-edit verification for Core/Local profiles, and bounded
  continuations when todos remain or verification failed.
- Repo map: a separate `palicode-index` binary (`build`, `watch`, `query`) using
  tree-sitter for Rust, TypeScript/TSX, JavaScript, Python, and Go. The cache is
  `.palicode/cache/repo-map.json`, incremental by path+mtime+size, with
  centrality-ranked, token-budgeted rendering. Core/Local prompts inject
  `<repo_map>`; a `repo_map` tool reads the cache. `palicode index …` forwards
  to the sibling binary. Installers and release assets now ship both binaries.
- Eval skeleton: `palicode bench --suite smoke` with 20 tasks (8 Rust, 6
  JS, 6 Python), temp-dir isolation, pinned model, table/JSON output, plus
  model-free `--check`/`--list` modes used in CI. Baselines live in
  `bench/BASELINE.md`.
- Context calibration: model-aware token ratios (local SentencePiece models and
  CJK text are denser), cached per-message estimates, and smaller default
  compaction thresholds for small context windows and local profiles.
- Capability profiles (`general.model_profile = auto|full|core|local`). `auto`
  gives frontier providers the full tool set, Ollama/LM Studio/llama.cpp a
  10-tool set with tighter read/output limits, and unknown or self-hosted
  gateways a 12-tool core set. The profile is recomputed when the provider or
  model changes mid-session.
- Tool-call repair for small/local models: names are resolved through aliases
  and Levenshtein matching, arguments are recovered from code fences, prose, or
  tags, JSON-ish syntax is normalized (single quotes, bare keys/values, Python
  literals, trailing commas, smart quotes), and values are coerced to the
  tool's schema (aliases, types, defaults). Repaired calls carry an
  `[args repaired]` note; failures return a compact schema hint and the three
  closest tool names.
- OpenAI-compatible runtimes that put tool calls in the text channel are
  recovered (`<tool_call>`, `<function_call>`, `<|python_tag|>`,
  `<function=name>`, fenced/bare JSON envelopes) without mistaking ordinary
  JSON answers for actions.
- Phase 0 foundations: measured and instrumented performance. Release builds
  use fat LTO, one codegen unit, and stripped symbols (18 MB binary).
  `PALICODE_TRACE=1` emits startup/database/provider timings, and **F12** opens
  an in-app HUD with frame p95, lines, cache hit rate, DB ms, and provider ms.
- Incremental checkpoints: sessions store `last_seq`, new messages are written
  as a tail instead of rewriting the whole conversation, and a coalescing
  `CheckpointWriter` thread keeps SQLite work off the UI. Turn boundaries flush
  with `synchronous=FULL`; intermediate writes use `NORMAL`.
- Startup no longer blocks on the network or repository walks. Providers
  resolve locally first, session history hydrates in the background, the model
  catalog is probed after first paint, and the `@` file index is cached in
  `.palicode/cache/mentions.json` (git head + mtime keyed). The footer shows
  `connecting…` / `restoring session…` while those settle.
- Faster transcript rendering: the completed transcript is cached as
  `Arc<Vec<Line>>` and only the visible slice is cloned and decorated per
  frame; streaming redraws are capped at 30 fps. Diff and syntax highlighting
  use bounded LRU caches.
- Message search uses FTS5 with a `LIKE` fallback when FTS5 is not compiled
  in. The index denormalizes the session cwd/title so a project-scoped query
  never joins the message table. Ranking is applied to a bounded window of the
  most recent matches (bm25 over every match turns a common term into a
  full-corpus sort); it stays under 50 ms at 100k messages.
- `palicode perf [--lines N] [--frames N] [--json]`, `scripts/bench-startup.sh`,
  `scripts/perf-gate.sh`, criterion benchmarks, and release-mode perf gates in
  CI. Baselines are recorded in `docs/performance.md`.
- TUI refresh: content-first `focus` layout (panes stay available via
  `[tui] layout = "panes"`), header/footer with a context meter, themed
  syntax colors, intent-labelled tool cards with live output tails and inline
  expansion, a prompt queue while a turn is running, inline error hints with
  retry, and Unicode 2D LaTeX rendering for `$…$`, `$$…$$`, `\(…\)`, `\[…\]`,
  and math fences.
- OpenCode Go support: requests to `opencode.ai` now send the required
  `x-opencode-session` header, a new `opencode-go` preset targets the Go
  gateway, and Console endpoints automatically retry against Go when they
  reject a Go key with HTTP 402. Fixes "provider 'opencode' request failed" in
  the TUI for Go subscribers.
- Automatic models.dev catalog refresh (24-hour TTL, background, offline-safe)
  and provider-aware model matching, so context windows, pricing, and
  capabilities match models.dev for bare and provider-prefixed model ids.
  `palicode models` now prints each model's context window.
- Shared background session service behind `palicode serve`, with queued turns,
  goals, SSE snapshots, and the `palicode pair` browser dashboard.
- Multi-session dashboard, goal loops, and dependency-aware workflows.
- OAuth login for xAI with browser/device flows and automatic refresh.
- models.dev catalog refresh with offline fallback.
- Plugin lifecycle and marketplace support.
- Session import from Claude Code, Codex, and OpenCode V2.
- `palicode update --check` / `palicode update` with SHA-256 verification.
- MIT license, Cargo release metadata, and GitHub Release publishing.

## 0.6.3

- Initial public baseline.

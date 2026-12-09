# palicode

Minimal, shortcut-driven terminal coding agent in Rust. Provider-agnostic
(OpenCode Console, Anthropic, OpenAI, xAI, Google, OpenRouter, Groq, Mistral,
DeepSeek, Ollama, and local OpenAI-compatible runtimes), tool-driven, single
binary.

## Highlights in 0.7

- **Plan review**: the plan agent writes `.palicode/PLAN.md`, calls `submit_plan`,
  and opens a review overlay. Approve to switch to Build, or request changes.
- **Policy v2**: ordered `[[permissions.policy]]` rules with `action`,
  `resource`, and `effect`; per-agent capability/policy; external directories;
  saved project grants; and an `auto` mode with read-only shell heuristics.
- **Addressable subagents**: `list_subagents`, `send_subagent_message`
  (`steer`/`queue`/`interject`), `wait_subagent`, and `kill_subagent`.
- **Local analytics**: `palicode stats` reports cost, tokens, cache, per-model
  usage, and per-tool error rate/p50 from SQLite.
- **Compatibility**: trusted projects also load `.claude`, `.grok`, `.agents`,
  and `.cursor` skills, commands, and agents.
- **Structured status line**: a stable JSON payload on stdin, plus built-in
  segments.
- **Batch reads**: the `batch` tool runs up to 20 read-only tool calls in one
  turn.
- **HTTP hooks**: command and HTTP hooks with `updated_input`,
  `additional_context`, `replace_output`, and `fail_closed`.
- **Durable memory**: `/remember`, `/dream`, and `palicode memory remember|dream`
  write inspectable Markdown under the global or workspace memory root.
- **Formatter and LSP presets**: `[tools.formatters] enabled = true` runs
  rustfmt/gofmt/ruff/prettier/biome/shfmt/clang-format and more;
  `[lsp] enabled = true` starts rust-analyzer, pyright, typescript-language-server,
  gopls, clangd, jdtls, ruby-lsp, intelephense, lua-language-server,
  bash-language-server, yaml-language-server, or vscode-json-language-server.
- **Worktree apply**: kept subagent worktrees can be inspected, applied with
  `git apply --3way`, or removed from the CLI.
- **Enterprise managed policy**: deny/ask-only config discovery on Linux, macOS,
  and Windows; `disable_bypass_permissions` / `disable_always_approve` locks;
  `palicode policy check` and `doctor` reporting.
- **Optional Code Mode**: `cargo build --features code-mode` adds a bounded Rhai
  `execute` tool with read-only host functions (`read_file`, `list_dir`, `grep`,
  `git_status`, `git_diff`); 200k operations, 5s, and 64 KB limits.
- **Optional OTel**: opt-in OTLP/HTTP metrics and logs with
  session/model/tool attributes and off-by-default content gates.
- **Workflow controls and tasks pane**: pause/resume/stop active workflows,
  dashboard goal pause/resume/stop, and a `/tasks` pane grouping subagents,
  background processes, monitors, and workflows.
- **Workflow budgets/phases**: `agent_budget`, `max_parallel`, per-step
  `phase`; phase-ordered execution, budget enforcement, persisted run reports,
  and a TUI `/workflows` run view.
- **Dashboard actions**: pin (`p`), rename (`r`), archive (`a`), show archived
  (`v`), and a task/detail pane (`t`); state persists in SQLite and is exposed
  through the HTTP API for remote dashboards.
- **Plugin API v2**: manifests carry `api_version`, `version`, `engines`, and
  capability permissions; install records track checksums and enabled state;
  `plugin validate/test/enable/disable` are available; sidecars can call host
  `fs`, `http`, `process`, `store`, and `session` methods over bidirectional
  JSON-RPC.

## Install

```bash
# Clone the repository
git clone <repo-url>
cd palicode

# Build in release mode and install to ~/.local/bin
./install.sh   # re-run after updating palicode

# Windows PowerShell
.\install.ps1

# Or run the repo binary directly
./target/release/palicode --help
```

Windows uses PowerShell by default (`tools.shell` can be `pwsh`, `powershell`,
or `cmd`). Child processes are assigned to a Job Object so timeouts and
`process_stop` kill the whole tree. File/network isolation on Windows is
explicitly out of scope: Job Objects isolate process trees, not filesystem or
network access; use WSL when you need bubblewrap-equivalent isolation. UTF-16,
UTF-8 BOM, and CRLF line endings are preserved by file edits. The CI workflow
runs the suite on Linux, macOS, and Windows; `scripts/verify-windows.ps1` is the
same gate for a local Windows host.

Requirements: a Rust toolchain (`cargo`). Optional: a local
[Ollama](https://ollama.com) instance, or an OpenCode Console API key for
paid cloud models (`OPENCODE_API_KEY`).

## Usage

From any project directory:

```bash
cd ~/projects/my-app
palicode                       # open the TUI
palicode dashboard             # multi-session dashboard, background queues, goals
palicode tui --server http://127.0.0.1:8787 --token "$TOKEN"
palicode dashboard --server http://127.0.0.1:8787 --token "$TOKEN" --session <id>
palicode workflow review.toml  # dependency-aware subagent workflow

# Pin provider/model and approval mode
palicode tui --provider ollama --model qwen3.5:9b --mode suggest

# Headless / scriptable
palicode run "Find where the config is loaded and explain it"
echo "Run the tests and fix failures" | palicode run
palicode run --agent plan "Add a permissions smoke test"

# Durable sessions
palicode sessions              # list persisted sessions
palicode sessions fork <id>    # copy a session's history into a new session
palicode sessions share <id> --format markdown --output share.md
palicode import --from claude <transcript.jsonl>
palicode import --from opencode <opencode.db>
palicode import --from codex <rollout.jsonl>
palicode search "needle"       # search messages across this project's sessions
palicode serve --port 8787     # local HTTP API + SSE for editors and SDKs
palicode pair --port 8787      # open the browser dashboard with a paired token
palicode acp                   # Agent Client Protocol over stdio (Zed, Neovim)
# VS Code: open editors/vscode, press F5, then "palicode: Chat"
palicode resume                # resume latest interrupted/idle session
palicode resume <session-id>   # resume a specific durable session

# Discovery & configuration
palicode models                # all provider models
palicode models --refresh      # sync context/pricing from models.dev (cached)
palicode agents                # primary and subagent definitions
palicode stats                 # local cost, tokens, and tool reliability
palicode stats --all --full    # every project, models and tools
palicode memory remember "Use cargo test before committing"
palicode memory dream          # consolidate notes into topics
palicode worktree list         # kept subagent worktrees
palicode worktree apply <path> # apply a child diff to the main tree
palicode --agent plan          # start with the plan agent (edits limited to .palicode/PLAN.md)
palicode index build           # build .palicode/cache/repo-map.json (palicode-index)
palicode index query <text>    # query files/symbols from the repo map
palicode codemod rename-symbol old_name new_name  # identifier-only rename
palicode skill list            # loaded skills (version, tests, inputs)
palicode skill pack install --user  # install the 12 starter skills
palicode skill test --all      # run skill tests (CI gate)
palicode skill install review  # starter, local dir, or git URL
palicode mcp serve           # expose tools to MCP clients (--full for writes)
palicode review --diff <file> # review a diff (or --pr <number>)
palicode issue <number|url>   # implement an issue on a branch and open a PR
palicode ci fix --run <id>    # diagnose and fix a failing GitHub Actions run
palicode health               # lint/test/docs/security score + fixes
palicode architecture         # Mermaid graph from the symbol map
palicode explain src/agent    # symbols, imports, and calls for a module
palicode release --dry-run    # version/changelog/tag plan
palicode adr new "Title"      # architecture decision record
palicode init --template rust-cli --dir ./app
palicode semantic index       # opt-in local embeddings (Ollama)
palicode semantic search "where is auth checked"
palicode search --kind code|symbol|session|all <query>
palicode conventions --refresh # detect and save project conventions
palicode record                # turn the last session into a SKILL.md
palicode bench --suite smoke --check  # validate the eval suite without a model
palicode update --check        # compare with the latest GitHub Release
palicode update                # download, checksum-verify, and replace this binary
palicode auth list             # stored provider keys/OAuth tokens (masked)
palicode auth set anthropic    # store a key (or set ANTHROPIC_API_KEY)
palicode auth login xai        # browser OAuth; add --device for SSH/containers
palicode auth logout xai       # remove a stored key or OAuth token
palicode plugin list           # plugins, contributions, and install sources
palicode plugin search browser # configured marketplace indexes
palicode plugin install kit    # marketplace name, manifest, directory, or git URL
palicode plugin update [name]  # reinstall one plugin or all managed installs
palicode plugin remove kit
palicode memory list           # pending auto-memory candidates
palicode memory merge all      # merge into PALICODE.md
palicode tools                 # available tools
palicode permissions           # effective mode + rules
palicode trust                 # trust this workspace's .palicode/ config
palicode config                # effective config
palicode config --init         # write a commented example config
palicode theme list            # built-in themes and the current choice
palicode theme set dracula     # update [general] theme in the config

# REPL with slash commands, memory, and automation
palicode repl                  # then: /init, /memory, /compact, /commands, …
palicode run "/deploy staging" # runs .palicode/commands/deploy.md
```

### Importing external sessions

`palicode import --from claude|codex <path>` reads JSONL transcripts (a single
file or a directory tree). `--from opencode <path>` reads an OpenCode V2
`opencode.db` (latest session by default, or `--session <id>`) or a JSON export
containing a `messages` array. Imported sessions get a native checkpoint and
appear in `palicode sessions`; use `palicode resume <id>` to continue them.
`--title` overrides the title and `--json` prints import metadata.

### Multi-session dashboard, goals, and workflows

`palicode dashboard` opens a live session table. Each session runs in its own
background task; prompts sent while it is busy are queued and executed in order.
`palicode dashboard --server <url> --token <token>` attaches the same dashboard
to a remote `palicode serve` instance; `palicode tui --server <url>` opens that
remote session dashboard as well. `--session <id>` selects a session on attach.
Keys: `j/k` select, `Enter`/`i` prompt, `g` start an 8-round goal, `c` clear the
goal, `n` new session, `x` interrupt/pause, `d` remove, `q` quit. A goal keeps
issuing verified continuation rounds until the model replies `GOAL_COMPLETE` or
the round cap is reached.

`palicode workflow <file.toml>` runs dependency-aware subagent steps. Ready
steps execute concurrently; dependency summaries are passed into downstream
prompts; a failed step skips its dependents while independent branches continue.
Use `--json` for the full report and `--check` to validate a workflow without
calling a model.

### Project memory, policy, and tools

`PALICODE.md` > `AGENTS.md` > `CLAUDE.md` (plus `*.local.md`) are loaded from the
workspace root to the current directory. `.palicode/rules/*.md` can declare
`paths:` and load lazily when matching files are touched. `@import` supports
depth limits, fences, exclusions, and trust-gated external files.

`/init`, `/memory`, `/context`, `/compact [focus]`, `/cost`, `/todos`, and
`# note` manage memory, cost, tasks, and context. Auto-memory captures `#`
notes and durable instructions from successful turns into SQLite candidates;
`/memory merge [id|all]` merges them into `PALICODE.md`, `/memory dismiss`
discards them, and `palicode memory list|merge|dismiss` does the same headlessly.
Provider "context too long" errors trigger reactive compaction.
`/permissions` shows the deny → ask → allow policy; the advanced approval modes
are `suggest`, `auto-edit`, `full-auto`, `plan`, `dont-ask`, and
`bypass-permissions`. The TUI exposes this as the simpler Plan/Build pair.

Tooling includes `web_fetch` (HTML→text, cache, domain rules), optional
`web_search` (DuckDuckGo by default; SearXNG, Tavily, Brave, Exa, or custom
JSON backends), background shell jobs (`process_output` / `process_stop` /
`/processes`, plus `env`, `stdin`, and `description` for one-off commands),
persistent cwd and shell snapshots, read-before-edit with stale checks, tolerant
`edit_file` matching (trailing whitespace and typographic quotes/dashes fold;
failures show the closest match), `multi_edit`, mutation-safe atomic writes,
`/undo [n]` to restore files changed in the last n turns (plus `/redo`), `apply_patch` with renames,
chmod (`new file mode`), and `dry_run`, UTF-8/UTF-16/CRLF preservation, `grep`
with context/modes/type/exclude/multiline, `git_status`/`git_diff`/`git_log`/
`git_show`/`git_blame`, `test_runner` (Cargo, pytest, Jest, Vitest, Go with
parsed failures), `ask_user` for structured clarification, `git_commit`/
`git_branch`/`git_pr`, `todo_write`/`todo_read`, `skill`/`task`/`task_dag`, MCP
resources, tools, and prompts (`list_mcp_resources` / `read_mcp_resource` /
`list_mcp_tools` / `call_mcp_tool` / `list_mcp_prompts` / `get_mcp_prompt` over stdio, streamable HTTP, or legacy
GET-endpoint SSE servers, with OAuth/access tokens and automatic
refresh-token rotation in `palicode auth mcp-set`), output spilling to
`~/.local/share/palicode/tool-results/`
with structured per-result metadata (`exit_code`, `bytes`, `truncated`,
`spill_path`, `duration_ms`), `read_media` (images, PDFs, notebooks), and
optional LSP navigation (`lsp_diagnostics`, `lsp_definition`, `lsp_references`,
`lsp_document_symbols`, `lsp_workspace_symbols`, `lsp_rename`) with per-language
servers under `[lsp.servers.<name>]`. Safe read-only tools run concurrently, and
`[tools.overrides.<name>]` can disable a tool or bound its output/runtime.
`run --output-format json|stream-json` includes the tool results and their
metadata. Optional `[tools.formatters]` rules run after file edits and report
formatter failures in the tool result.

### Hooks, commands, skills, and agents

Hooks run shell commands on lifecycle events (`PreToolUse`, `Stop`, `PreCompact`,
etc.); exit code 2 blocks, and timeouts kill hung hooks. Custom slash commands
live in `.palicode/commands/*.md` with `$ARGUMENTS`, `$1`–`$9`, `` !`shell` ``,
`@file`, and `allowed-tools`.

Skills live in `.palicode/skills/<name>/SKILL.md` with `description`,
`when_to_use`, `allowed-tools`, `model`, and `context: fork`, and are available
through the `skill` tool or `/<name>`. Built-in subagents `explore`
(read-only research) and `general` (full toolset) are always available to
`task(agent="...")`, next to custom agents in `.palicode/agents/*.md` with
`tools`, `model`, and a prompt body. Agent frontmatter also accepts
`max_depth` and `max_steps`, both enforced. Delegating a subagent whose
tools can mutate the workspace asks for approval exactly like a direct edit
(and is denied in plan mode). Agents support background execution with live
activity streaming, continuation, persisted transcripts, and disposable git
worktrees; finished background agents inject their results into the parent
turn instead of waiting for the next prompt. The agent pane expands a
selected transcript with Enter/Space. Use `/hooks`, `/commands`, `/skills`,
`/agents`, and `/reload` to inspect or refresh.

Plugins are declared in `.palicode/plugins/*.toml` (or `<name>/plugin.toml`)
and can contribute tools, commands, skills, agents, and hooks. Each
`[[plugin.tools]]` entry becomes `plugin__<plugin>__<tool>` with its own
schema, read-only flag, timeout, and normal permission rules.
`commands`/`skills`/`agents` point at directories or files relative to the
plugin, and hooks can be inline (`[[plugin.hooks]]`) or in `hook_files`.
Project contributions override plugin ones, which override user-level ones.

`palicode plugin list` shows contributions; `palicode plugin install
<name|manifest|dir|git-url>` installs; `palicode plugin update [name]`,
`palicode plugin remove <name>`, and `palicode plugin search <query>` manage
installs and configured marketplace indexes. Marketplace indexes live at
`~/.config/palicode/marketplace.toml`, `.palicode/marketplace.toml`, or
`$PALICODE_MARKETPLACE` and use `[[plugins]]` entries with `name`,
`description`, `version`, and `source`. See `assets/plugin.example.toml` for
the manifest format.

Project config, rules, commands, skills, agents, and plugins are inert until
`palicode trust` records the workspace.

### Local server and SDK

`palicode serve` exposes the shared background session manager over HTTP for
editors, scripts, and custom UIs. Every `/v1` route requires a bearer token;
the token is printed on startup or set with `--token` /
`PALICODE_SERVER_TOKEN`. `palicode pair` starts the same server and opens the
browser dashboard with a paired token in the URL.

```bash
palicode pair --port 8787
# opens http://127.0.0.1:8787/?token=pc_...

palicode serve --port 8787
curl -s localhost:8787/health
curl -s -H "Authorization: Bearer $TOKEN" \
  -H 'content-type: application/json' \
  -d '{}' localhost:8787/v1/sessions
# Enqueue without blocking:
curl -s -H "Authorization: Bearer $TOKEN" \
  -H 'content-type: application/json' \
  -d '{"message":"run the tests","wait":false}' \
  localhost:8787/v1/sessions/<id>/messages
# Goals and live snapshots:
curl -s -H "Authorization: Bearer $TOKEN" \
  -H 'content-type: application/json' \
  -d '{"objective":"fix the failing tests","max_rounds":8}' \
  localhost:8787/v1/sessions/<id>/goal
curl -N -H "Authorization: Bearer $TOKEN" localhost:8787/v1/events
```

Endpoints: `GET /health`, `GET /` (browser dashboard), `GET|POST
/v1/sessions`, `GET|DELETE /v1/sessions/<id>`, `POST
/v1/sessions/<id>/messages` (`wait: true` preserves synchronous SDK behavior),
`POST /v1/sessions/<id>/interrupt`, `POST|DELETE /v1/sessions/<id>/goal`,
`GET /v1/sessions/<id>/events`, and `GET /v1/events` (SSE snapshots with
status, queue depth, turns, and goal state).
Remote terminals can attach with `palicode tui --server http://host:8787
--token "$TOKEN"` (the remote session dashboard) or
`palicode dashboard --server <url> --token "$TOKEN" --session <id>`.
The Rust SDK lives in `palicode::sdk`; minimal TypeScript and Python clients are
in `sdk/`.

### ACP (editors)

`palicode acp` speaks newline-delimited JSON-RPC 2.0 over stdio for editors that
support the Agent Client Protocol. It implements `initialize`, `session/new`,
`session/prompt`, `session/cancel`, and streams `session/update`
notifications (`agent_message_chunk`, `agent_thought_chunk`, `tool_call`,
`tool_call_update`).

### VS Code extension

The extension in `editors/vscode/` launches or connects to `palicode serve`,
adds a chat panel, and opens changed files in VS Code's diff editor for review.
See `editors/vscode/README.md` for F5/`--extensionDevelopmentPath` setup and the
smoke check.

### Headless automation

`palicode run` supports `--output-format text|json|stream-json` (NDJSON),
`--input-format stream-json` for multi-turn stdin driving,
`--include-partial-messages`, `--allowed-tools`, `--disallowed-tools`,
`--tools`, `--system-prompt`, `--append-system-prompt`, `--max-turns`,
`--max-budget-usd`, and `--json-schema`.

JSON results contain `{result, cost, turns, session_id, is_error}` (plus
`error`/`validation_errors` when relevant). Exit codes are deterministic:
`0` success, `1` runtime error, `2` usage/config error, `3` max turns, `4`
budget cap, and `5` schema validation failure.

`palicode completions <shell>` prints bash/zsh/fish/PowerShell completions;
`palicode man` prints a man page. The embedded library target allows embedding
the agent in Rust tools. See `.github/actions/palicode` and
`.github/workflows/palicode.yml` for a PR automation template.

### Updates and releases

`palicode update --check` compares the running version with the latest GitHub
Release. `palicode update` downloads the matching platform asset, verifies its
SHA-256 checksum against the release's `.sha256` file, and atomically replaces
the current executable on Unix. On Windows the verified binary is written as
`palicode.new` because a running executable cannot be replaced in place.

Release tags (`v*`) run the release workflow, which builds Linux/macOS/Windows
binaries, verifies the tag matches `Cargo.toml`, writes per-asset checksums plus
a combined `SHA256SUMS`, and publishes a GitHub Release. Each release ships both
`palicode` and `palicode-index`; `install.sh` downloads both and falls back to a
source build.

Package channels:

```bash
brew install PakshalGada/tap/palicode
npm install -g @pakshal/palicode
```

The Homebrew tap workflow renders the formula from real release checksums after
each published release. The npm package installs both matching release binaries
through `install.js`, verifies their SHA-256 checksums, and exposes the
`palicode` and `palicode-index` commands.

palicode is licensed under the MIT License; see [LICENSE](LICENSE).

### Hardening

- `[sandbox]` wraps shell commands with bubblewrap on Linux or `sandbox-exec`
  on macOS, with optional network isolation.
- Common API keys/tokens/passwords are redacted before transcripts are stored
  or tool arguments are logged.
- `palicode purge` deletes local state/caches/transcripts/spill files;
  `palicode cleanup` applies the retention window.
- `palicode doctor` checks config, workspace trust, state DB, shell, sandbox,
  hooks, and provider reachability.
- Optional debug logs (`retention.log_file`), targeted tracing categories, and
  crash files under `~/.local/share/palicode/crash-*.log`.
- Lazy syntax loading, cached transcripts, bounded file indexes, and output
  spill keep startup and large repos manageable.
- Release workflow builds Linux/macOS/Windows artifacts with checksums;
  Homebrew formula generation is in `scripts/render-homebrew.sh` and
  `.github/workflows/homebrew.yml`; the npm package lives in `npm/`.

### TUI 2.0

The default layout is **focus**: a content-first transcript with a single
header line (mode, project, session, state, model, context meter, cost) and a
contextual footer. The project sidebar and the agents/todos rail are overlays
(`Ctrl+B` and `Ctrl+E`), so the reading column gets the full terminal width.
Set `[tui] layout = "panes"` for the classic three-column layout.

#### Plan and Build agents

`PLAN` and `BUILD` are two primary agents, matching OpenCode's model. `BUILD`
is the default and can edit the workspace freely. `PLAN` keeps the same
toolset — including shell — but its edit actions are denied except for
`.palicode/PLAN.md`, where it can save a plan when asked. Other permissions
follow the session approval mode. Toggle between them from anywhere with `Tab`,
`Shift+Tab`, or `Ctrl+P`, or type `/mode plan|build`; `/agent plan|build` also
switches. Both roles run from embedded, diffable prompt documents
(`src/agents/prompts/`): build covers approach, verification discipline,
parallel calls, and delegation; plan fans research out to `explore` subagents
via `task_dag`, writes a structured plan (goal, current state with
`file:line` facts, verifiable steps, risks, out-of-scope), and calls
`submit_plan`. Approving the plan switches to Build with the approved plan
file as its first instruction.

The agent loop has no fixed step ceiling: it ends when the model stops calling
tools. Repeated calls and repeated output are short-circuited, the loop nudges
the model after four unproductive calls and stops after eight, and a tool-free
final-answer pass guarantees a visible answer. `/continue` resumes a turn that
stopped early. `general.max_steps = 0` means unlimited; `--max-turns` still sets
an explicit headless cap. Subagents have their own cap
(`max_subagent_steps`).

Tool calls render as intent-labelled cards (`Read(path)`, `Bash(command)`,
`Edit(path)`) with a status gutter, a one-line result, live output tails while
running, and inline expansion (`Ctrl+O` toggles all, `o` toggles the latest).
Submitting while a turn is running queues the prompt instead of rejecting it
(`Ctrl+X` cancels the last queued prompt).

Assistant answers render LaTeX with a Unicode 2D layout engine: fractions,
roots, scripts, limits, matrices, cases, and aligned environments are laid out
on a common baseline and stay copyable. Inline math degrades to a compact
linear form; `[tui] math = "raw"` disables rendering. Code fences gain line
numbers, palette-matched syntax colors, and display-width-safe wrapping.

The transcript renders headings, lists, tables, and syntect-highlighted code
fences, with a cached transcript and append-only Markdown re-rendering while
streaming. `Ctrl+K` opens a fuzzy command menu with usage hints (type `/` to list slash commands), and typing `@`
opens a gitignore-aware file picker for mentions.

Input supports multiple lines (`Shift+Enter` on terminals with keyboard-protocol
support, otherwise `Ctrl+J` or `Ctrl+Enter`), vertical expansion as text wraps,
readline-style editing (`Ctrl+A`, `Ctrl+W`, `Ctrl+U`, `Alt+Left/Right`,
`Home`/`End`), large paste placeholders, `Ctrl+R` prompt history, and `Ctrl+V`
image paste through `wl-paste`/`xclip` (saved to `.palicode/inbox/`). Typing `/`
opens a filtered command/skill picker; `@` opens the file picker. Prefix a line
with `!` to run a
local shell command without the model. `Esc` interrupts a running turn at any
stream phase.

Chrome uses a small geometric glyph set with no emoji. Set
`[tui] icons = "ascii"` for terminals without Unicode, `color = "never"` (or
`NO_COLOR=1`) for a colorless theme, and `motion = "reduced"` (the default) to
keep only the spinner. Named themes remain available under `theme`.

`/export [path]`, `/copy` (system clipboard, OSC 52 fallback), `/share [markdown|json] [path]`, `/fork`, and
`/search <text>` cover transcript export, session sharing, forking, and search.
`/provider <name>` switches providers (including built-in presets such as
`opencode-go`); `/provider` alone lists them.
`/effort [low|medium|high|xhigh|max|default]` changes reasoning effort for the
session. The status line includes elapsed time,
tokens, context percentage, optional cost (configure
`input_cost_per_mtok`/`output_cost_per_mtok`), and `output.status_line_command`.
Theme `auto` follows `COLORFGBG`; keybindings are configurable under
`[keybindings]`.

### TUI basics

The TUI starts in **insert mode** so you can type immediately. Press `Esc` for
**normal mode**, where single-key shortcuts work: `i` or `Enter` returns to
insert without clearing the draft, `Shift+Tab` toggles Plan/Build anywhere (in
normal mode `Tab` also toggles, and `Ctrl+P` works from anywhere), `Ctrl+Tab`
switches between chat and diff (cycles panes in `layout = "panes"`), `Ctrl+K`
opens the command palette from anywhere, `m` switches model, `t` shows the tool
log, `Ctrl+O` expands or collapses tool cards, `d` shows the diff of model
changes (`c` returns to chat), `Ctrl+B` opens the session switcher, `Ctrl+E`
opens the agents/todos rail, and `?` or `F1` opens help. `r` retries the last
prompt after an error and `y` copies the last error. `Ctrl+F` searches the
transcript (`n`/`N` jump between matches), `[`/`]` focus the previous/next turn,
`y`/`Y` copy the focused turn or its last code block, `Q` quotes it into the
composer, and `o` toggles the focused turn's tool cards. Click a tool card to
expand it; `/density` cycles compact/normal/verbose tool output.
In insert mode, `Ctrl+S` stashes or cycles drafts, `Ctrl+R` opens incremental
history search, `Alt+G` edits the draft in `$VISUAL`/`$EDITOR`, and `Ctrl+Enter`
with an empty composer while a turn is running steers the queued prompt.
Drag across the transcript,
diff, or agents pane with the left mouse button to select text; releasing the
button copies the selection to the system clipboard automatically. `q` quits from normal mode; while a turn is running it asks for a
second press. `Ctrl+C` interrupts first and quits on a second press. Mouse wheel
scrolling works in pickers and overlays.

### Providers

| Provider | Base URL | Credential |
|---|---|---|
| OpenCode Console (pay-as-you-go) | `https://opencode.ai/inference/openai/v1` | `OPENCODE_API_KEY` |
| OpenCode Go (subscription) | `https://opencode.ai/inference/go/openai/v1` | `OPENCODE_API_KEY` |
| Anthropic | `https://api.anthropic.com` | `ANTHROPIC_API_KEY` |
| Ollama | `http://localhost:11434/v1` | none |

`opencode` and `opencode-go` share one API key, stored with
`palicode auth set opencode`. If a Console endpoint rejects a Go key with
HTTP 402 (including the newer “not your Go subscription” message), palicode
automatically retries the same request against the Go gateway and remembers to
use it for later requests. Requests to `opencode.ai` also send the
`x-opencode-session` header that the Go gateway requires. Switch explicitly with
`/provider opencode-go` or the `Ctrl+K` palette.

Built-in presets also work without a `[[providers.list]]` block:
`anthropic`, `openai`, `opencode-go`, `xai`, `google`, `openrouter`, `groq`,
`mistral`, `deepseek`, `lmstudio`, and `vllm`. Store a key with
`palicode auth set <name>` or set the preset's environment variable, then use
`palicode --provider <name>`. For example:

```bash
palicode auth login xai       # browser OAuth; --device for SSH/containers
palicode auth set openai      # or paste an API key instead
palicode tui --provider xai --model grok-4.7 --effort high
```

OAuth is implemented for the `xai` preset, with PKCE browser authorization and
RFC 8628 device authorization. Tokens are refreshed automatically before a
provider request. Other presets use `auth set` or their environment variable.
Set `OPENCODE_API_KEY`, `ANTHROPIC_API_KEY`, or run
`palicode auth set <provider>`
(or save a key via `F2` in the TUI) to use cloud models; `OLLAMA_HOST` selects a
local Ollama server. `--effort low|medium|high|xhigh|max` (or
`general.reasoning_effort`) is forwarded to providers that support reasoning
effort. Anthropic prompt caching is enabled by default
(`general.prompt_cache = true`). Model context limits, capabilities, and reference prices
come from the embedded `assets/models.json` plus a models.dev cache that is
refreshed in the background at startup when missing or older than 24 hours
(`palicode models --refresh` forces it); lookup is provider-aware, so bare ids
such as `claude-sonnet-5-5` resolve to the active provider's entry. The cache is
used for context meters and `/cost`, and a missing or malformed cache falls back
to the embedded catalog. `palicode models` prints each model's context window.
Override rates with
`general.input_cost_per_mtok` / `general.output_cost_per_mtok`, or force a
window with `general.context_window`.
`PALICODE_PROVIDER` and `PALICODE_MODEL` set defaults; `-v` / `-vv` or
`PALICODE_LOG` control logging.

## How palicode compares

palicode is a single Rust binary with fast startup, local-first defaults, and a
hunk-level diff review loop. It already covers the terminal-agent basics:
tools, permissions and sandboxing, `PALICODE.md`/`AGENTS.md`/`CLAUDE.md`
memory, hooks, skills, custom agents, MCP resources, sessions, rewind, and
headless JSON/stream-JSON output.

The remaining gaps against Claude Code and OpenCode are tracked in
[ROADMAP.md](ROADMAP.md). The short version:

| Area | Status | Next step |
|---|---|---|
| Providers | OpenAI-compatible, Ollama, Anthropic, model catalog + pricing, key auth | OAuth login, cache-control tuning |
| MCP | Resources, tools, prompts over stdio, streamable HTTP, and legacy SSE; OAuth refresh | Resource subscriptions and subscriptions/prompts pagination |
| Planning | Plan/Build agents with OpenCode-style edit permissions, `.palicode/PLAN.md`, `todo_write` list | Planner subagent presets |
| Memory | PALICODE/AGENTS/CLAUDE, rules, reviewable auto-memory | Semantic extraction and consolidation |
| Cost | `/cost`, cache tokens, catalog pricing, budget cap | Per-turn breakdown and export |
| Git | Inspect, commit, branch, PR via `gh` | Merge/rebase helpers |
| Sessions | list/resume/search, fork, Markdown/JSON share | Interactive session picker previews |
| Editing | Read/edit/patch, `/undo`/`/redo`, formatters | More formatter presets, richer apply_patch previews |
| Code intelligence | Per-language LSP: diagnostics, definition, references, symbols, rename | LSP workspace edits preview, signature help |
| Ecosystem | Local server, SDKs, ACP, JSON-RPC plugins, VS Code extension | Marketplace/Open VSX publishing |
| Platforms | Linux/macOS sandbox, Windows PowerShell + Job Objects, CI matrix | Windows file/network isolation |

Where palicode already leads: 30 ms startup and 9.2 MB RSS in the release
build, bubblewrap/`sandbox-exec` isolation, deny → ask → allow permission
rules, built-in test-to-fix verification, disposable git worktrees, secret
redaction before transcripts are stored, and per-hunk accept/reject in the TUI.

## License

palicode is released under the [MIT License](LICENSE).

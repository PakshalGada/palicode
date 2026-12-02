# Code Mode (Rhai)

`execute` is an optional, feature-gated Rhai tool for batching read-only work in
one model turn.

```bash
cargo build --release --features code-mode
```

The default build does not include Rhai. The tool is registered as `execute`
when the feature is enabled.

## Example

```rhai
let status = git_status();
let files = grep("TODO", "src");
print(status);
files
```

## Host functions

| Function | Purpose |
|---|---|
| `read_file(path)` | read a workspace file (64 KB cap) |
| `list_dir(path)` | list a directory |
| `grep(pattern, path)` | regex search, max 200 matches |
| `git_status()` | `git status --short` |
| `git_diff()` | `git diff --stat` |

There are no write, shell, network, environment, or model host functions.

## Limits

- 200,000 Rhai operations
- 32 call levels
- 64 expression depth
- 64 KB script input and output
- 5 second wall-clock limit via `on_progress`, plus a 10 second outer task
  timeout
- Paths are resolved through the normal sandbox root

The tool is marked read-only, so it works in plan mode. Normal permission rules
still apply to the `execute` tool itself; nested host functions are read-only.

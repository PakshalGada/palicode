# Permissions v2

The original rules remain supported:

```toml
[[permissions.rules]]
tool = "run_shell"
pattern = "git push *"
action = "deny"
```

New ordered policy rules add explicit actions and resources:

```toml
[[permissions.policy]]
action = "shell"
resource = "cargo *"
effect = "allow"

[[permissions.policy]]
action = "shell"
resource = "git push *"
effect = "deny"

[[permissions.policy]]
action = "external_directory"
resource = "*"
effect = "ask"
```

Actions: `shell`, `read`, `edit`, `webfetch`, `mcp`, `subagent`, `skill`,
`external_directory`, `process`, `plugin`, and `*`.

## Evaluation

1. Built-in safety denies (catastrophic shell, `.git`/`.palicode` writes).
2. Plan-mode read-only gate.
3. Legacy deny rules.
4. Ordered v2 policy (deny wins; otherwise the last matching allow/ask wins).
5. Legacy ask/allow rules, session approvals, and saved grants.
6. Mode defaults.

For compound operations (multi-segment shell, multi-path edits), any deny wins;
otherwise any ask wins; otherwise every resource must be allowed.

## Per-agent policy

```toml
[agents.reviewer]
capability = "read-only"     # read-only | read-write | execute | all

[[agents.reviewer.policy]]
action = "shell"
resource = "*"
effect = "deny"
```

Agent policy is appended after project policy. Existing `tools`, `deny`, and
`deny_edits` still apply.

## External directories

```toml
[permissions]
additional_directories = ["../shared-lib"]
```

Paths under an extra root are resolved, then checked against
`external_directory` policy. If no rule matches, the path asks for approval.
Non-agent entry points (for example the MCP server) keep the hard sandbox.

## Saved grants

In the approval dialog:

- `a` allows for the session.
- `g` saves a project grant in SQLite.
- `p` writes an allow rule to `.palicode/config.toml`.
- `d`/`n` denies.

Saved grants are allow-only and are stored in `permission_grants`. A configured
deny still wins.

## Managed policy

`/etc/palicode/managed.toml` (or `%ProgramData%\palicode\managed.toml`, or
`PALICODE_MANAGED_CONFIG`) is loaded last. Only `deny`/`ask` policy and deny
rules are honored; managed configuration can never grant access. Set
`deny_instead_of_prompting = true` to make headless runs fail closed.

## Auto mode

`--mode auto` allows routine file edits and read-only shell commands, and asks
for risky commands. `permissions.auto_review.enabled = false` disables the
heuristics. In headless runs, `deny_instead_of_prompting = true` turns every
would-be prompt into a denial.

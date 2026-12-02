# Enterprise managed policy

Managed configuration is loaded after user and project config. It can only
tighten access: allow rules are ignored, and deny/ask rules cannot be
overridden by user, project, agent, or saved-grant policy.

## Discovery paths

| OS | Paths |
|---|---|
| Linux | `/etc/palicode/managed.toml`, `/etc/xdg/palicode/managed.toml` |
| macOS | `/Library/Application Support/palicode/managed.toml`, `/Library/Preferences/palicode/managed.toml` |
| Windows | `%ProgramData%\palicode\managed.toml`, `%ProgramFiles%\palicode\managed.toml` |

`PALICODE_MANAGED_CONFIG=/path/to/managed.toml` overrides discovery for testing
and custom deployments.

## Example

See `assets/managed.example.toml`.

```toml
disable_bypass_permissions = true
disable_always_approve = true

[permissions]
deny = ["Bash(git push *)", "Bash(curl *)"]
deny_instead_of_prompting = true

[[permissions.policy]]
action = "shell"
resource = "git push *"
effect = "deny"
```

## Locks

- `disable_bypass_permissions` rejects `--mode bypass-permissions`, the settings
  screen, and runtime switches to bypass mode.
- `disable_always_approve` turns `AllowAlways`, `AllowProject`, and saved grants
  into one-time approvals. The approval dialog still works, but no durable
  grant is written.

## Inspection

```bash
palicode policy check
palicode policy check --json
palicode doctor
```

`policy check` prints the managed path, active locks, deny/ask counts, and
current approval mode. `doctor` reports the same status and fails if a managed
file is invalid.

## MDM packaging

Ship the TOML file with your MDM profile:

- **Jamf / macOS**: a payload-free package or Fileset that writes
  `/Library/Application Support/palicode/managed.toml`, owned by root and mode
  `0644`.
- **Intune / Windows**: a Win32 app or PowerShell script that writes
  `%ProgramData%\palicode\managed.toml`.
- **Linux**: a configuration-management file or package that writes
  `/etc/palicode/managed.toml` with root ownership.

Validate the deployed file with `palicode policy check`; a malformed file is
reported by `doctor` and treated as no managed policy for access decisions.

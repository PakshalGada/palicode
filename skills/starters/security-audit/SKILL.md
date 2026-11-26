---
version: 2
description: Audit a change for injection, auth, secrets, and unsafe data flow.
when_to_use: handling auth, user input, files, shell commands, or secrets
triggers: [security, auth, injection, secret, audit]
success_criteria: [Every finding names the attack path, Severity is stated, Secrets are never echoed]
artifacts: [security-audit.md]
allowed-tools: [read_file, grep, glob, git_diff, repo_map]
context: inline
---

## Security audit workflow

1. Trace untrusted input from entry points to sinks (shell, filesystem, SQL, HTML, network).
2. Check authorization on every new path; look for missing ownership checks.
3. Check secrets handling: no keys in logs, errors, fixtures, or commits.
4. Check path traversal, symlinks, and command injection in shell/file tools.
5. Report severity, attack path, and a minimal remediation for each finding.
6. Never print a discovered secret; refer to it by location.

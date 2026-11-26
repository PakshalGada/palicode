---
version: 2
description: Review Terraform for destructive changes, state, and security drift.
when_to_use: changing Terraform modules, variables, or providers
triggers: [terraform, iac, plan, infrastructure]
success_criteria: [Destructive changes are explicit, Secrets are not committed, State and provider impacts are named]
artifacts: [infra-review.md]
allowed-tools: [read_file, grep, glob, run_shell]
context: inline
---

## Terraform review workflow

1. Read the plan output or generate one in a read-only environment.
2. Flag replacements and destroys, especially on stateful resources.
3. Check IAM, public exposure, encryption, and secret handling.
4. Check provider and module version constraints.
5. Report risks with resource addresses and a safer alternative.

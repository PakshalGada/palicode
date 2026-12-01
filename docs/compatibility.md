# Claude / Grok / Cursor compatibility

Project compatibility content is loaded only after `palicode trust`. User-level
content is always available.

| Scope | Paths |
|---|---|
| User | `~/.config/palicode/{skills,commands,agents}` |
| User compat | `~/.claude`, `~/.grok`, `~/.agents`, `~/.cursor` |
| Project | `.palicode/{skills,commands,agents}` |
| Project compat | `.claude`, `.grok`, `.agents`, `.cursor` |

Precedence: project native > project compat > plugin > user native > user
compat. Native palicode content wins at the same scope.

## Skills

`<root>/skills/<name>/SKILL.md` works as-is. Frontmatter supports description,
when_to_use, allowed-tools, model, context (inline/fork), background, inputs,
requires, success_criteria, artifacts, and triggers.

## Commands

`<root>/commands/**/*.md` loads recursively. `team/review.md` becomes
`/team/review`. Frontmatter supports description, argument-hint, allowed-tools,
agent, model, and subagent.

## Agents

`<root>/agents/*.md` loads with description, tools, deny, model, approval,
deny_edits, write_allow, capability, max_depth, max_steps, and background.

Project compatibility files are inert until the workspace is trusted; this
prevents a cloned repository from executing hooks or commands before review.

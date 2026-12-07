# Writing and Maintaining Rules

> **Primary directive:** rules are short, domain-scoped and true of this codebase today. One fact
> lives in one file; `rule-loading.md` routes to it.

## How the system is laid out

- `AGENTS.md` is the entry point every agent tool reads; `CLAUDE.md` is a symlink to it. It stays
  high-level: purpose, repo overview, commands, guardrails, and the map of `ai-rules/`.
- `ai-rules/rule-loading.md` is the router and the only index of rule files.
- Each other file owns one domain, named after collie's own areas (`daemon.md`, `tui.md`,
  `ecosystems.md`, …) or a workflow (`building.md`, `testing.md`, `commits.md`, …).

## Core Rules

- One fact in one file; others point to it by filename. A rule that fits no file is a sign it may
  need its own, and a new file needs a trigger in `rule-loading.md`.
- Every path, symbol and command must be checkable against the repo. Verify before writing.
- Imperative and concrete: a trigger, the rule, a real example from this repo.
- When a rule came from a failure, keep a one-line "Why:" so nobody simplifies it away.
- Only project-specific guidance; nothing a capable agent already assumes.
- Keep the user's agreed wording where it exists (the "Where code goes" bullets in
  `structure.md`); refine around it rather than rewording it.
- Update a rule in the same change as the code it describes; a stale rule is worse than none.

## Skeleton

```markdown
# Title

> **Primary directive:** the one thing to keep if nothing else survives.

## Core Rules

- Short rules with concrete triggers and examples.

## Quality Gates

- Checks someone can run before calling the work done.

## Anti-Patterns

- The specific wrong things people do here.
```

Domain sections (Shape, Errors, …) replace "Core Rules" where they read better. No inline HTML:
markdownlint forbids it (`docs.md`).

## Feeding the rules

- The `session-review` skill (a Claude Code skill; in other tools, follow the steps below by hand)
  harvests corrections from a working session into these files. Each harvested lesson goes into
  the file that owns its domain, not into `general.md` by default.
- For a lesson: name the symptom (what went wrong, where, under what condition), find the
  heuristic behind it, write one rule with a trigger and an example, and add a "Why:".
- When a user correction reveals a repeated project convention, add or refine the rule in the same
  change as the fix.

## Quality Gates

- Adding, renaming or removing a rule file updates `rule-loading.md` and the map in `AGENTS.md` in
  the same change.
- No rule contradicts another file; reconcile before adding.
- The Markdown passes the checks in `docs.md`.

## Anti-Patterns

- The same guidance in two files.
- A rule describing what the code should do rather than what it does: change the code, or write
  the rule the code supports.

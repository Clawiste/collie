# Commits

> **Primary directive:** commit or push only when the user asks, each time. A commit is
> `type(scope): summary` with a body of `-` bullets that say why.

## Consent

- Commit or push only when the user asks; each commit, push or PR is a separate ask, even an
  obvious follow-up. Editing, building and testing need no ask.
- Pushed history is append-only: fixes go on as new commits; no amend, rebase, squash or
  force-push of a pushed branch unless the user asks.
- The pre-commit hook runs `fmt` and `lint` on the working tree; never skip it with `--no-verify`.
  Set it up once per clone with `git config core.hooksPath .githooks` (README, Development).
- Before a commit: the full suite through collie (`testing.md`), then `collie run fmt` and
  `collie run lint`.

## Format

- Conventional Commits: `feat|fix|refactor|chore|docs|test(scope): summary`.
- Scope is the area or feature when one fits: `tui`, `dibs`, `remote`, `builds`, `progress`,
  `lint`, `deps`. Leave it out when the change spans areas (`refactor: split leases.rs …`).
- Summary: lowercase, no trailing period, says what changed for the user or the code.
- Body: why, as `-` bullets wrapped at about 72 columns; a one-line paragraph is fine for a small
  change. Name what didn't change when a reader would wonder (`Output unchanged.`,
  `Renames and imports only; no JSON key, CLI flag or help text changes.`).
- A move-only split says so in the body and lists what went where (`structure.md`).

```text
fix(dibs): keep a port handed over as a --wait times out

- a --wait dib that timed out just as a port freed up was handed that
  port anyway, which stayed held for nobody for the 2 h TTL; the waiter
  now leaves the queue under the lock first, then takes any lease that
  arrived meanwhile
- preferred 0, above 65535 or not a number is refused with bad_request
  instead of being ignored (or leasing port 0)
```

## Quality Gates

- The user asked for this commit.
- Subject matches `type(scope): summary`; the body says why, not which files.
- One concern per commit: a split, a lint sweep or a rename is not mixed into a feature.
- The hook ran and passed.

## Anti-Patterns

- Committing "so the work isn't lost".
- Amending a commit that is already pushed.

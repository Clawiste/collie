# Rule Loading Guide

> **Primary directive:** read this file first, load the minimum set of rules the task needs, and
> drop them when the task changes.

## Always load

- `general.md`: the working agreement for a shared checkout and daemon, and honest reporting.
- `mcp-tools-usage.md`: collie as the only loop, context hygiene, git and LSP use.
- `rule-loading.md`: this file.

## Load whenever you write Rust

- `structure.md`: where code goes, so any code change lands in the right home.
- `rust-style.md`: the lints and the code they force.

Everything else is trigger-loaded.

## Triggers

| File | Load when | Keywords |
| --- | --- | --- |
| `structure.md` | writing any Rust (above); also reviewing placement or splitting a file | mod, area, topic, visibility, pub(crate), split, move-only, 1000 lines, helper |
| `rust-style.md` | writing any Rust (above); also a clippy or rustc lint fails, or a rename | clippy, lint, allow, expect, threshold, too_many_lines, shadow, absolute_paths, At, drop, rename, comment |
| `building.md` | building, running, checking, trying a dev build, measuring | collie run, exec, wait, fmt, lint, format, release, daemon stop, .tmp, scratch daemon, pty, CPU |
| `testing.md` | writing or running tests; a flaky or timing test; SUN_LEN | test, mod tests, testkit, harness, fixture, tests/cli, flaky, timeout, suite, SUN_LEN, worktree |
| `daemon.md` | anything in `src/daemon*`: socket methods, errors, state, locking, shutdown, saved state, remote | methods.rs, call, coded, lock, changed, AsyncMutex, leases, dibs, shutdown, sims.json, remote, mirror, offload |
| `cli.md` | adding or changing a verb, flag, help text, output or exit code | clap, main.rs, cmd_, print, --json, exit 124, holder, help |
| `tui.md` | anything in `src/tui*`: views, keys, focus, redraws, pane CPU | ratatui, App, draw, KEYS, key, focus, tab, redraw, frame, pane |
| `ecosystems.md` | anything in `src/eco*`: ecosystems, platforms, simulators, Xcode/iOS, launch scripts | Ecosystem, ECOSYSTEMS, classify, diagnostics, Platform, Sim, template, slim, xcode_launch.sh, devicectl |
| `docs.md` | a behaviour change; editing README, `src/skill.md`, `KEYS` or any Markdown | skill.md, README, KEYS, markdownlint, typos, docs |
| `commits.md` | writing a commit message, committing, pushing | commit, push, conventional, hook, --no-verify |
| `code-review.md` | reviewing a diff or an implementer's work | review, PASS, FAIL, punch-list, diff |
| `rules.md` | adding or changing a rule file; harvesting session lessons | rule, AGENTS.md, ai-rules, session-review |

## Quick Reference

Each line adds to the always-loaded files, and to `structure.md` and `rust-style.md` when Rust
changes.

- New socket method: `daemon.md`, `cli.md`, `testing.md`, `docs.md`.
- Pane change: `tui.md`, `building.md`, `docs.md`.
- New or changed ecosystem: `ecosystems.md`, `testing.md`.
- Bug fix: the domain file, `testing.md`.
- Lint sweep or rename: `commits.md`.
- Splitting a file: `commits.md`, `code-review.md`.
- Tests only: `testing.md`, `building.md`.
- Review: `code-review.md`, plus the domain files the diff touches.
- Commit: `commits.md`, `testing.md` (the full suite runs first).

## Rule Combinations

- Feature: domain file → `structure.md` → `rust-style.md` → `testing.md` → `docs.md`.
- Refactor: `structure.md` → `rust-style.md` → `commits.md`.
- Trying a change by hand: `building.md` → the domain file.

## Loading Strategy

1. Load the always-loaded files.
2. Writing Rust: add `structure.md` and `rust-style.md`.
3. Add the domain file of each area the change touches, then the workflow files the step needs.
4. Refresh when the task moves on; say which rules you applied in the report.

## Quality Gates

- Every file in `ai-rules/` is in the trigger table or under Always load.
- Adding or renaming a rule file updates this table and the map in `AGENTS.md` in the same change
  (`rules.md`).

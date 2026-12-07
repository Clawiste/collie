# Code Review

> **Primary directive:** review the uncommitted work against what was asked, read the whole diff
> first, and return PASS or FAIL with a punch-list the implementer can act on without asking.

## The workflow

- An implementer makes the change and stops with it uncommitted; an independent reviewer reads it
  and returns PASS or FAIL. Nothing is committed before a PASS and the user's go (`commits.md`).
- The reviewer changes nothing. Fixes go back to the implementer as the punch-list.
- Scope: `git status --short` and `git diff` for the working tree; for a branch,
  `git diff main...HEAD`. Leave files other agents are editing out of the verdict, and say so.

## Punch-list format

One item per problem: `file:line`, one plain sentence, a concrete example of the fix. An invented
verdict, to show the shape:

```text
FAIL
1. src/daemon/dibs.rs:183: the rename left `find(|lease| lease.id == lease.id)`, which is
  always true; compare with the outer `id`: `find(|lease| lease.id == id)`.
2. src/tui/input.rs:11: `x` is handled in key_logs but has no row in KEYS, so `?` doesn't list
  it; add ("logs", "x", "…").
```

## What to check

- **Captures and shadows after a rename:** a closure or inner scope comparing a binding with itself,
  a `json!` key or struct literal the rename missed (`rust-style.md`, renames).
- **Lock and side-effect order in extracted helpers:** a helper split off for `too_many_lines`
  still takes and drops `daemon.lock()` where the original did, calls `changed()` after the guard
  is gone, and keeps its sends, writes and spawns in the original order (`daemon.md`).
- **serde and clap names:** a renamed field or flag that reaches a JSON key, a saved-state field,
  a CLI flag or help text (`cli.md`).
- **Docs in step** (`docs.md`).
- **Placement:** every new item is where `structure.md` says; a new kind of home updated
  `structure.md`.
- **Move-only is move-only:** the commit matches "Splitting a file" in `structure.md`. Compare a
  moved block with `git diff --color-moved=dimmed-zebra`.
- **Lints:** no `#[allow]`/`#[expect]`, no new `[lints]` exception or raised threshold
  (`rust-style.md`).
- **Tests:** the new behaviour has a test; timing-based ones have wide margins (`testing.md`).
- **No back-compat:** no fallback for an old format, flag or daemon (`daemon.md`).
- **Claims:** "verified" in the report matches something that was observed (`general.md`).

## Quality Gates

- The whole diff was read before the first finding.
- Every finding has a location, a sentence and an example fix.
- PASS means nothing on the list blocks a commit.

## Anti-Patterns

- Fixing the code instead of reporting it.

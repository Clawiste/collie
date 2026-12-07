# General

> **Primary directive:** collie is shared infrastructure that the user and other agents run on while
> you change it: the same checkout, the same daemon, the same pane. Do the literal ask, keep the
> surface small, and claim only what you observed.

## Core Rules

- Do what was asked: no renames, reformatting, reorders or neighbouring fixes outside it. List
  those as suggestions in the report.
- Check `git status` and `git diff` before editing, and again before reporting. Another agent may be
  editing other files in this checkout at the same time (one pane fix and one docs change ran side
  by side); leave files you weren't asked to touch alone, and keep their changes out of your
  report.
- Keep the surface small (`structure.md`, smallest surface).
- An agreed design (a flag name, a JSON shape, a call site) is built as agreed. When it turns out
  not to work, stop and say what blocked it before building something else.
- No backward compatibility with older collie versions (`daemon.md`).
- collie runs on macOS and Linux (`herdr-plugin.toml` `platforms`). macOS-only syscalls sit behind
  `cfg(target_os = "macos")`; the Xcode and iOS paths refuse elsewhere at runtime with `no_xcode`
  when `xcrun` fails.

## Reporting honestly

- Say "fixed" or "verified" only for behaviour you observed: a test that failed before and passes
  now, a screen you read, a number you measured.
- Otherwise say `builds; unverified — check X`, and name what you couldn't observe. The domain
  files list the paths a sandbox usually can't reach.
- Performance claims come with a measurement before and after (`building.md`).
- Say which checks ran, through which command, and their exit codes; say when the full suite has
  not run.

## Quality Gates

- The diff holds only what the ask needs.
- The checks in `building.md` passed.
- Every "verified" in the report names what was observed.

## Anti-Patterns

- Reverting or reformatting another agent's in-progress edits.

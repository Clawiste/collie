# Developing collie

For anyone changing collie, human or agent. `CLAUDE.md` is a symlink to this file, so every agent
tool reads the same text. Setup (mise, the pre-commit hook) is in the README's Development section.

## Purpose

- collie is a Rust CLI, daemon and ratatui pane that runs, watches, builds and tests project
  processes for a human and their coding agents, and hands out dibs on ports, simulators and
  devices.
- This file and `ai-rules/` are about working *on* collie. How to *use* collie is `src/skill.md`
  and its topics in `src/skill/` (printed by `collie skill [topic]`), which are product docs: don't
  put development rules there.

## Rule Loading

- Read `ai-rules/rule-loading.md` first; it says which rule files to load for the task, plus
  `structure.md` and `rust-style.md` whenever you write Rust.

## Repository Overview

- `src/main.rs`: `main`, the clap definitions, the dispatch and the daemon client; `src/cli/`:
  each command's text output.
- `src/daemon.rs` and `src/daemon/`: the per-user daemon on a Unix socket that owns every process,
  lease, simulator, build slot and log, including offload to a remote Mac (`remote*.rs`).
- `src/tui.rs` and `src/tui/`: the Collie pane.
- `src/eco.rs` and `src/eco/`: ecosystems (cargo, node, Xcode, `collie.toml` tasks), device
  platforms and the Xcode launch scripts.
- `src/builds.rs` (build slots and pressure), `src/logs.rs` (log records), `build.rs` (stamps the
  commit as `COLLIE_COMMIT`).
- `tests/cli/`: end-to-end tests of the binary through `tests/cli/harness.rs`; `tests/fixtures/`:
  fixture projects and captured tool output.
- `scripts/checks.sh` (fmt, format, lint), `collie.toml` (those as collie tasks),
  `.githooks/pre-commit`, `.mise.toml` (pinned linters), `rust-toolchain.toml`, `Cargo.toml`
  `[lints]`, `clippy.toml`, `deny.toml`.
- `herdr-plugin.toml`: the herdr plugin, which builds `target/release/collie` and runs the pane.

## Build and Verification

- Build, run and test through collie, in debug: `collie run fmt`, `collie run lint`,
  `collie run format`, and `collie exec --name <name> --wait -- cargo test --locked`. Details,
  fallbacks and the scratch daemon are in `ai-rules/building.md`.
- A change counts as done only once the checks in `ai-rules/building.md` pass.
- The full suite (`cargo test --locked --no-fail-fast`) runs before every commit
  (`ai-rules/testing.md`).

## Working Agreements

- Code goes where `ai-rules/structure.md` says; a file nearing ~1000 lines is split in its own
  move-only commit first.
- Lints are never suppressed in code and thresholds never go up (`ai-rules/rust-style.md`).
- The CLI, daemon, wire JSON and saved state change together, with no compatibility for older
  versions (`ai-rules/daemon.md`).
- A behaviour change updates `src/skill.md`, the README and `KEYS` in the same change
  (`ai-rules/docs.md`).
- "Fixed" and "verified" only for observed behaviour (`ai-rules/general.md`).

## ai-rules Map

| File | Covers |
| --- | --- |
| `rule-loading.md` | which rules to load, by trigger |
| `general.md` | working agreement for a shared checkout and daemon; honest reporting |
| `mcp-tools-usage.md` | collie as the only loop; context, git and LSP use |
| `structure.md` | where code goes; splitting files; smallest surface |
| `rust-style.md` | the lint setup and the code it forces; renames; comments |
| `building.md` | collie commands, the live daemon, scratch daemons, measuring |
| `testing.md` | unit and CLI tests, fixtures, timing margins, running the suite |
| `daemon.md` | socket methods, coded errors, locking, shutdown, saved state, remote |
| `cli.md` | verbs, flags, output, exit codes, the holder |
| `tui.md` | the pane: redraws, `KEYS`, focus routing, seeing it |
| `ecosystems.md` | ecosystems, platforms, simulators, Xcode launch scripts |
| `docs.md` | which doc holds what, keeping them in step, Markdown checks |
| `commits.md` | consent, Conventional Commits, the pre-commit hook |
| `code-review.md` | the implementer and reviewer flow, the punch-list, what to check |
| `rules.md` | adding and maintaining rules; feeding them from `session-review` |

## Guardrails

- Commit or push only when the user asks, each time; never `--no-verify`, never rewrite pushed
  history (`ai-rules/commits.md`).
- This checkout's `target/release/collie` runs the user's live daemon and pane: no release builds
  and no `collie daemon stop` unless the user asks (`ai-rules/building.md`).
- Check `collie status` first and never `--take` someone else's process.
- Another agent may be editing this checkout at the same time: touch only the files your task
  needs.
- When a correction reveals a project convention, add it to the owning `ai-rules/` file in the
  same change (`ai-rules/rules.md`).

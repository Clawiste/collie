# CLI

> **Primary directive:** the CLI is an API that agents script against. Its verbs, flags, help text,
> JSON keys and exit codes change only on purpose, and with the docs.

## Shape

- Where CLI code goes is in `structure.md`.
- A command builds its params with `json!` and calls `request(method, params)`; `send_with` adds
  `cwd` and `holder` to every request. The work happens in the daemon (`daemon.md`); the CLI formats
  the answer.
- The holder comes from `holder_from` in `src/main.rs`: `HERDR_PANE_ID`, then `COLLIE_HOLDER`, then
  `CLAUDE_CODE_SESSION_ID` (as `claude:<id>`), then `host:<ppid>`.

## Output and exit codes

- Every verb takes `--json`; streams print NDJSON. Without it, `print` turns the answer into
  `key: value` lines, or a `cmd_*` prints its own text.
- Errors go to stderr: `error: <message>`, or `{"error": {"code", "message"}}` with `--json`, where
  `code` is the daemon's `coded` code. Exit 1.
- `run`/`exec --wait` exits 124 (`STILL_RUNNING_EXIT`) when the process still runs at the deadline:
  a daemon `timeout` error on a waiting command becomes 124.
- When the daemon is older than the client, the CLI warns once per holder per daemon build
  (`STALE`, `stale-warned.json`).

## Changing the surface

- A clap field's `///` doc comment is its `--help` text, which agents read first (`collie skill`
  sends them to `--help`). Keep it accurate and say what a default is.
- A clap flag name, a `json!` key or a serde field name is wire, not internals. Renaming one is a
  behaviour change: update `src/skill.md`, the README and tests in the same change (`docs.md`).
- No aliases or fallbacks for old flags or keys (`daemon.md`, no backward compatibility).

## Quality Gates

- `collie <verb> --help` reads right for every flag you added or changed.
- A CLI test in `tests/cli/` covers the new flag or output, through the harness.
- Both outputs checked: plain and `--json`.

## Anti-Patterns

- Formatting text in the daemon; the daemon answers JSON and the CLI formats it.
- An exit code other than 0, 1 or 124 for a new failure: use a coded error.
- Changing a JSON key because the Rust field was renamed.

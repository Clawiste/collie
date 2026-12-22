# Docs

> **Primary directive:** a behaviour change updates every doc that describes it in the same change.
> Each doc has one reader; write for that reader and don't copy text between them.

## Who reads what

| File | Reader | Holds |
| --- | --- | --- |
| `src/skill.md` | agents using collie (`collie skill`) | everyday use: rules, logs, waits, build slots, exec, and when to read a topic |
| `src/skill/<topic>.md` | the same agents, when needed (`collie skill <topic>`) | tests, iOS, databases, problems |
| `README.md` | people installing and using collie | features, install, usage, configuration, offloading |
| `KEYS` in `tui/input.rs` | people in the pane (`?`) | every key and mouse action |
| `--help` (clap `///` docs) | everyone, agents first | each verb and flag |
| `AGENTS.md`, `ai-rules/*.md` | whoever changes collie | how to work on this repo |

- `src/skill.md` is product docs, compiled into the binary (`include_str!` in `src/main.rs`). It
  is not a place for development rules, and `ai-rules/` doesn't restate it; link instead.
- `src/skill.md` loads whole every time an agent uses collie, so what only some tasks need goes in
  a topic. "`src/skill.md`" in these rules means the topics too.
- `CLAUDE.md` is a symlink to `AGENTS.md`; edit `AGENTS.md`.

## Keeping them in step

- A new flag, error code, JSON key, target kind or default lands in `--help` and `src/skill.md`;
  the README when it changes what a person installs, configures or sees.
- When a workflow for developing collie changes (a check, a script, a placement rule), update the
  `ai-rules/` file that owns it (`rules.md`).
- Read the paragraph you're changing and the ones around it: `src/skill.md` is read top to bottom
  by agents, and one stale sentence there sends them wrong.

## Markdown checks

- `markdownlint-cli2` runs in `fmt` and `lint` on the files in `.markdownlint-cli2.jsonc` `globs`;
  a new Markdown file is added there. Lines are at most 100 characters (MD013, tables exempt; code
  blocks count).
- markdownlint's defaults apply: no inline HTML (so no `<pattern>` tags), one `#` title, unique
  headings, a language on every code fence, one bullet style per file.
- typos runs over the whole tree; a real word it rejects goes into `_typos.toml` with a comment, as
  `udid` did.
- `collie run format` fixes what markdownlint can (`--fix`); the rest is by hand.

## Quality Gates

- Every behaviour change in the diff shows up in `src/skill.md`, the README or `KEYS`, or the
  report says why none applies.
- `collie run fmt` and `collie run lint` are clean for the Markdown, typos and editorconfig parts.

## Anti-Patterns

- Development rules in `src/skill.md`, or user docs pasted into `ai-rules/`.
- A README section that repeats `src/skill.md` word for word.
- Updating the docs in a follow-up commit.

# Tools and Context

> **Primary directive:** collie is the only build, run and test loop here, and the repo is the
> source of truth. Read code before trusting memory or these rules.

## Context

- Which rules to load is in `rule-loading.md`.
- Facts come from the checkout, not recollection: `grep` the symbol, read the file, run
  `collie <verb> --help`. Paths and names in these rules were true when written; if one is gone,
  trust the code and fix the rule (`rules.md`).

## Tools

- **collie** builds, runs and tests everything (`building.md`); never the Xcode MCP's build or test
  actions or terminal `xcodebuild` instead. `collie skill` and `--help` say how the CLI behaves.
- **rust-analyzer** (LSP) for definitions and references, with the rename caveat in
  `rust-style.md`: confirm a rename with `grep`.
- **git** read-only until the user says commit (`commits.md`). `git status --short` and
  `git diff --stat` for a diffstat; never `git add`, `reset`, `stash` or `restore --staged` before
  the go, since the user may stage files as their review checklist.

## Quality Gates

- No git index command ran before the go.

# Contributing and testing

How to work on collie (where code goes, lints, tests, commits) is in [AGENTS.md](AGENTS.md).

## Setup

Once per clone: the linters and formatters are pinned in `.mise.toml`, and the pre-commit hook
runs them.

```sh
mise trust && mise install
git config core.hooksPath .githooks
```

```sh
cargo build
cargo test          # integration tests in tests/cli.rs use fixtures in tests/fixtures
collie run fmt      # format checks; `collie run format` applies them
collie run lint     # clippy, rustdoc, cargo-deny, typos, cspell, shellcheck, actionlint, taplo,
                    # markdownlint
```

Without collie installed, `scripts/checks.sh fmt`, `format` and `lint` run the same checks.

The tests also need `git`, `rsync`, `zsh`, `python3`, `lsof` and `mkfifo`, and fail without them.
`$USER` must be set too; a container may not set it.

Run your dev build against an isolated daemon so it doesn't disturb the one you're using:

```sh
COLLIE_STATE_DIR=.tmp/state cargo run -- status
COLLIE_STATE_DIR=.tmp/state cargo run -- daemon stop    # when you're done
```

## Tests

| Layer | Proves | Run with |
| --- | --- | --- |
| Unit | parsing, build slots, dibs, log records, key routing, on captured tool output | `cargo test --bin collie` |
| Screens | every screen's text and layout, wide and narrow, as snapshots | `cargo test --bin collie screens` |
| CLI | the built binary against its own scratch daemons and fixture projects | `cargo test --test cli` |
| Terminal | the pane in a real pseudo-terminal: draws, takes keys, runs and stops a target, quits | `cargo test --test cli tui` |

`cargo test` runs them all. None touches the daemon you use, a simulator, a device or another Mac,
so check those by hand and say what you couldn't check.

When you change a screen on purpose, its snapshot test fails. [Screens](AGENTS.md#screens) says how
to write the new snapshots and review them.

## Sending a change

1. Search the open and closed issues first, and ask in one before changing a flag, a JSON key or
   anything else [people script against](AGENTS.md#contracts).
2. Work on a branch, in a fork without write access. Branch names, commit messages and pull requests
   follow [these rules](AGENTS.md#branches-commits-and-pull-requests).
3. Add a test, update the docs, and add an entry to [CHANGELOG.md](CHANGELOG.md) when users can see
   the change.
4. Run `fmt`, `lint` and `cargo test`, and open the pull request against `main`. CI runs the same on
   macOS and Linux.

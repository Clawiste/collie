# Testing

> **Primary directive:** a behaviour change comes with a test of that behaviour, in the file it
> changes or in `tests/cli/`, and the full suite passes before every commit.

## Where tests go

- Where tests go is in `structure.md`.
- CLI tests drive the built binary through `Daemon` in `tests/cli/harness.rs`. Each `Daemon::new`
  gets its own state dir under `CARGO_TARGET_TMPDIR`, no herdr, and a lock so one runs at a time;
  it stops on drop.
- Tool output is tested from captured fixtures in `tests/fixtures/` (`xcodebuild-test-fail.txt`,
  `simctl-runtimes.json`, `devicectl-devices.json`, …), kept byte-exact to what the tool printed
  (editorconfig-checker skips the dir).

## Writing tests

- Name a test for the behaviour, as a sentence, with no `test_` prefix (`redundant_test_prefix` is
  denied): `a_port_handed_over_as_the_wait_times_out_is_granted_not_leaked`.
- Logic that otherwise needs a daemon, a terminal or a device gets a pure fn and a unit test
  (`leaves_problems` in `tui/act.rs`, `holder_from` in `src/main.rs`).
- Tests may `unwrap`, `expect`, `panic` and index (`clippy.toml` allows them in tests); the other
  lints in `rust-style.md` still apply.
- Give an `assert!` a message that says what should hold (`"'a' while python still sleeps"`).
- Skip, don't fail, when an external tool is missing: `a_python_child_output_arrives_before_it_ends`
  returns early with `eprintln!("skipped: no python3")`.

## Timing

- Timing-based tests get wide margins: a loaded machine (a parallel build, the user's own work)
  stretches every delay. Why: the python-output test in `tests/cli/logs.rs` needed its sleep raised
  from 5 s to 20 s, and the dib race test in `daemon/dibs.rs` its timeout from 100 ms to 300 ms with
  a 1 s hold.
- Poll for a condition with a deadline (`until` in `tests/cli/harness.rs`, 20 s); never a fixed
  `sleep` followed by an assertion.

## Running

- Through collie, as `building.md` lists: one test with a filter while working, then the full
  suite, `cargo test --locked --no-fail-fast`, before every commit.
- In a deep worktree (`.claude/worktrees/agent-…`), every CLI test that starts a daemon fails with
  "path must be shorter than SUN_LEN". The harness puts each socket at
  `<CARGO_TARGET_TMPDIR>/<test>/collie.sock`, here 130-odd bytes, past macOS's 104-byte limit.
  Point `CARGO_TARGET_DIR` at a short symlink, named by a hash of the checkout's path, to its
  `target/` and touch
  `tests/cli.rs`, since `CARGO_TARGET_TMPDIR` is fixed when the test crate compiles. `/tmp` is
  fine here: it holds only the short link, and the build stays in the worktree's `target/`. Spell
  the path out in each command (a shell doesn't keep variables between an agent's calls), and
  remove the link afterwards:

```sh
ln -sfn "$PWD/target" "/tmp/cl-$(printf %s "$PWD" | shasum | cut -c1-8)" && touch tests/cli.rs
collie exec --name suite --wait -- \
  env CARGO_TARGET_DIR="/tmp/cl-$(printf %s "$PWD" | shasum | cut -c1-8)" \
  cargo test --locked --no-fail-fast
rm "/tmp/cl-$(printf %s "$PWD" | shasum | cut -c1-8)"
```

## Quality Gates

- A new or changed behaviour has a test that fails without the change.
- The touched tests ran green through collie; the full suite ran before the commit.
- No test depends on the user's state dir, herdr or a real simulator or device.

## Anti-Patterns

- A test that passes only on an idle machine.
- Leaving a scratch daemon running after a manual test (`building.md`).

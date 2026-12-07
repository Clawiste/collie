# Building, Running and Checking

> **Primary directive:** build, run and test this repo through collie itself, in debug, without
> touching the user's live daemon. The release binary in this checkout *is* the live daemon.

## The live daemon

- `~/.local/bin/collie` usually links to this checkout's `target/release/collie`, and the herdr
  plugin (`herdr-plugin.toml`) builds and starts that same binary. The installed collie, the
  daemon it talks to and the Collie pane all run from this checkout's release build.
- Build debug. Never `cargo build --release` in the main checkout unless the user asks: it replaces
  the binary under the running daemon and the pane.
- `collie daemon stop` on the real daemon is the user's call: it stops every process it runs, for
  every holder. After a release rebuild, the user restarts the daemon; until then the CLI warns that
  the daemon is older than the client (`STALE` in `src/main.rs`).

## Build, run and test through collie

- Use the installed collie for this repo's own work: `collie run fmt --wait`,
  `collie run lint --wait`, `collie run format --wait`, and
  `collie exec --name <name> --wait -- cargo test --locked`. Check `collie status` first and never
  `--take` someone else's process.
- `--wait` waits and prints a verdict: exit 0 ok, 1 failed, 124 still running (run the
  `continue:` line it prints, in the next call).
- An installed collie can be older than the checkout and lack newer flags such as `run --wait`.
  Then fall back to `exec`/`run` without it, then `collie wait --until exited --timeout 540000
  <name>` and `collie logs <name>`. `wait` exits 0 for any end; the process's own exit is the
  `code:` line it prints (`.githooks/pre-commit` reads it the same way).
- Give every `exec` a name of your own. Agents of one session share one holder, so a second
  `collie run lint` or `collie run "cargo test"` restarts a teammate's run instead of failing.
  When `collie status` shows `lint` running, `collie wait lint` rather than start another.
- How to use the CLI itself (logs, waits, dibs) is in `collie skill`; don't restate it here.

| Task | Command |
| --- | --- |
| Debug build | `collie exec --name build --local --wait -- cargo build --locked` |
| Full suite | `collie exec --name suite --wait -- cargo test --locked --no-fail-fast` |
| One test | `collie exec --name t --wait -- cargo test --locked <filter>` |
| Format check | `collie run fmt --wait` |
| Apply formatting | `collie run format --wait` |
| All linters | `collie run lint --wait` |
| Read a failure | `collie logs <name> --level error` |

- `--local` keeps a build on this Mac: a run offloaded to the `[remote]` Mac mirrors logs and exit
  back, not `target/`.
- `scripts/checks.sh` holds what `fmt`, `format` and `lint` run (`collie.toml` declares the tasks):
  `fmt` is rustfmt, taplo, markdownlint, shfmt and editorconfig-checker; `lint` is clippy, rustdoc,
  cargo-deny, typos, shellcheck, taplo lint and markdownlint. The non-cargo tools are pinned in
  `.mise.toml`; the toolchain in `rust-toolchain.toml`.
- A shell script added to the repo (or one `include_str!`'d from `src/eco/`) goes into `shells` in
  `scripts/checks.sh`, so shfmt and shellcheck cover it.

## Trying a dev build

Run the debug binary against a scratch daemon of its own, never the live one. Each command carries
the whole environment, since an agent's shell doesn't keep exports between calls:

```sh
env -u HERDR_PANE_ID COLLIE_STATE_DIR="$PWD/.tmp/state" \
  HERDR_SOCKET_PATH="$PWD/.tmp/no-herdr.sock" COLLIE_HOLDER=probe target/debug/collie status
# … the same prefix for every command that tries the change, then:
env -u HERDR_PANE_ID COLLIE_STATE_DIR="$PWD/.tmp/state" \
  HERDR_SOCKET_PATH="$PWD/.tmp/no-herdr.sock" COLLIE_HOLDER=probe target/debug/collie daemon stop
rm -rf .tmp/state
```

- `COLLIE_STATE_DIR` isolates the socket, state and logs; the missing `HERDR_SOCKET_PATH` keeps it
  away from the user's herdr; unsetting `HERDR_PANE_ID` and setting `COLLIE_HOLDER` gives it a
  holder of its own. `tests/cli/harness.rs` isolates its daemons the same way.
- Stop the scratch daemon with the same `COLLIE_STATE_DIR`, or it keeps running.
- In a deep worktree (`.claude/worktrees/agent-…`), `<state dir>/collie.sock` passes macOS's
  socket path limit too (`testing.md`, SUN_LEN). There, use a short state dir such as
  `COLLIE_STATE_DIR="/tmp/cs-$(printf %s "$PWD" | shasum | cut -c1-8)"` (and `HERDR_SOCKET_PATH`
  inside it), and `rm -rf` that
  dir after stopping the daemon.
- `.tmp/` is the scratch dir (gitignored, excluded from typos and editorconfig-checker). Delete it
  when done.
- To see the TUI, drive the debug pane in a pty of fixed size against the scratch daemon: BSD
  `script` with `stty rows 40 cols 120` before `collie tui`, or a terminal emulator installed under
  `.tmp/`. Read the rendered screen before saying anything about how it looks.
- Measure performance claims. CPU: `ps -o pcpu= -p <pid>` sampled over 10 s; hot stacks:
  `sample <pid> 5`. "Should be faster" is not a result.

## Quality Gates

- `collie run fmt` and `collie run lint` must be clean before any change counts as done
  (`collie run format` applies the formatting).
- The tests your change touches ran through collie; the full suite runs before a commit
  (`testing.md`).
- Nothing in `target/release` was rebuilt, and no daemon but your scratch one was stopped.
- `.tmp/` and any scratch daemon are gone.

## Anti-Patterns

- `cargo build`, `cargo test` or `cargo clippy` straight in your shell: the user can't see it in the
  Collie pane, and it fights collie's build slots.
- `--take`, or restarting a `fmt`/`lint`/`suite` run someone else started.
- Pointing a dev build at the real state dir "just to check something".
- Waiting in the background and ending the turn; wait in the foreground, 540000 ms at most per call.

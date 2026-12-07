# Daemon

> **Primary directive:** the daemon is one process per user that owns every process, lease and log,
> and other people's work runs on it. Keep its state consistent under the lock, its errors coded,
> and its wire format in step with the CLI.

## Shape

- Where daemon code goes is in `structure.md`.
- The socket is `collie.sock` in the state dir (`state_dir()`: `COLLIE_STATE_DIR`, else
  `~/.local/state/collie`). A request is one NDJSON line, `{"id", "method", "params"}`; the answer
  carries `result` or `error: {code, message}`. `subscribe` streams `{"event": …}` lines from
  `daemon.tx`.
- In a socket method, the arm in `call` parses `params`; the fn does the work.

## Errors

- A caller-facing error is `coded("<code>", msg)`, usually `bail!(coded(…))`. The code reaches the
  CLI's `--json` error and agents branch on it (`src/skill.md` names several).
- Reuse an existing code before adding one; list them with
  `grep -rho 'coded("[a-z_]*"' src | sort | uniq -c`. A new code is a behaviour change (`docs.md`).
- Daemon-side logging is `elog!`, which stamps the line into `daemon.log`. Not inside the panic
  hook: see the comment in `daemon/serve.rs`.

## State and locking

- `daemon.lock()` is a std `Mutex` (poison recovered). Take it, change `State`, drop the guard,
  then call `daemon.changed()`. Why: `changed` locks again to build the snapshot it broadcasts, so
  calling it with the guard held deadlocks.
- Never hold the std guard across an `.await`. A lock that must span awaits is a separate
  `AsyncMutex`: `TEMPLATES` in `daemon/sim_templates.rs` is held while simctl runs. One that
  doesn't await stays std (`SIMS` in `daemon/sims.rs`).
- Race-prone hand-offs: leave the queue under the lock, then drain the channel once more. Example:
  a `--wait` dib that times out removes its waiter under the lock, then `rx.try_recv()` takes a
  lease handed over meanwhile (`acquire` in `daemon/dibs.rs`; commit `e48d17f`). Without the
  drain, that lease stayed held by nobody for its 2 h TTL.
- Shutdown is `rt.shutdown_background()`, with the `daemon.lock` file leaked until the process
  exits, so a new daemon can't start while a `spawn_blocking` closure may still write the state
  dir (`daemon/serve.rs`). Don't "fix" either into a graceful join.

## No backward compatibility

- No compatibility with older collie versions: the CLI, the daemon, wire JSON and saved state
  (`tui.json`, `sims.json`, …) change together, so don't keep old formats or old-daemon fallbacks.
  Picking up a new daemon is the user's restart.
- Saved state lives in the state dir: `leases.json`, `devices.json`, `sims.json`, `history.jsonl`,
  `prepared.json`, `stale-warned.json`, and the pane's `tui.json`. Change a shape there and in its
  readers in the same commit, with no `#[serde(default)]` added only for files written by an older
  build.
- Two such reads predate this rule: `Sim.slim` and `Sim.platform` in `eco/platform.rs`.
  `platform`'s default also serves its current `skip_serializing_if = "is_ios"` (iOS devices are
  written without the field), so it isn't purely back-compat. Don't add more.

## Remote (offload and mirror)

- `daemon/remote.rs` decides what may go to the `[remote]` Mac and forwards it,
  `remote_copy.rs` syncs the worktree with rsync, `remote_mirror.rs` mirrors the remote process
  here, `remote_watch.rs` watches the remote's slots and moves queued work to it.
- A remote takes work only from a daemon at the same commit: `VERSION` is `COLLIE_COMMIT`, which
  `build.rs` stamps. A dirty build still carries its `HEAD`.
- Its processes are held by `<holder>@<host>`.
- `tests/cli/remote.rs` pairs two local daemons, one as the other's `[remote]` over its socket
  directly. That covers the logic, not ssh, rsync or a second Mac: report those paths as
  unverified.

## Quality Gates

- Every changed state path calls `changed()` once, after the guard is gone.
- New errors reuse a code, or the new code is documented (`docs.md`).
- A wire or saved-state change updates every reader and writer in the same change, with no
  fallback for the old shape.
- A hand-off between tasks was checked for the timeout-meets-grant race.

## Anti-Patterns

- `anyhow!("…")` for an error a caller must tell apart; give it a code.
- Calling `changed()`, `snapshot()` or anything else that locks while holding `daemon.lock()`.
- Reading an old field name "just in case" an older daemon sent it.
- Stopping the user's daemon to test a daemon change; use a scratch one (`building.md`).

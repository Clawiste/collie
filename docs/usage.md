# Usage

## Logs without re-reading

```sh
cursor=$(collie logs --mark api)     # before a step
# … make a request, run a test …
collie logs --since "$cursor" --json # after it: new records, then the next cursor
collie logs --all --level warn api   # the whole latest run
collie logs --grep '(?i)timeout' api # matching records, from the whole run
collie logs --since 10m --tail 50 api
collie history api                   # ended runs; read one with `collie logs <id>`
```

A stopped target's `logs` read its last run, with a note saying so.

A Swift compiler diagnostic is a single record with its source excerpt and notes. In the output of
node scripts, tasks, `exec`, and Xcode builds and simulator runs (not cargo targets or physical
devices), a code frame (numbered source lines like `> 1 | …` and `5| …`, an indented `| ^` gutter, a
caret line) joins the record of the line above it, as under a Next.js, Vite (rolldown) or Vitest
error.
Failed-test lines from cargo, node:test, pytest and go test are `error` records.

## Waiting

```sh
# alternatives: one per call, each within 540000 ms, under the 600 s cap of an agent's Bash call
collie wait --until built     --timeout 300000 api
collie wait --until port-open --timeout 60000  api
collie wait --timeout 540000 test lint              # until each ends
collie run --wait test                              # start, wait, print a verdict
```

`wait --timeout` only stops *waiting*; `run/exec --timeout` is a kill limit on the process itself.
`run/exec --wait[=MS]` exits 0 when the process is ok, ready or launched, 1 when it failed, was
stopped or ended before it was ready, and 124 when it still runs after MS (default 540000). It also
exits 124 when a waiting [update](#updating) held it for that long: then it says that it did not
start, and it never will, so run it again.

## Tests

```sh
collie run "cargo test" -- -p alpha             # args reach cargo test
collie tests "cargo test"                       # newest result per test
collie run "cargo test" --only tests::parses    # one test, or a group (`tests::dates::`)
collie run ListCoreTests --runtime 26.5 --device "iPhone 17 Pro Max"
```

## Pins

```sh
collie pin api       # `collie targets` now says pinned=true on api
collie pin api --rm  # unpin it
```

In `collie tui`, `1` or a click on the target's name in the header opens the list of targets, pinned
ones first. Type to filter it; enter shows the target and starts nothing. A click on a star pins or
unpins that target, and `P` the one on show.

All worktrees of the repo share the pin. A pin belongs to the target's folder, so same-named
binaries in one cargo workspace, which has one folder for all of them, share a pin.

## Updating

```sh
cargo install --git https://github.com/Clawiste/collie --locked collie
collie daemon update    # moves the running daemon to the build you just installed
```

Servers and apps run on, with the same pid, port, dibs and logs. What can't move with them is waited
for: builds, tests, `exec` commands, `collie.toml` tasks, runs queued for a device, and collie's own
short work, such as deleting a simulator or stopping a run on the other Mac. A server you started as
a task or with `exec` never ends by itself, so stop it first. The command says what it waits for, a
line each time that changes, and so does the last line of `collie status`:

```text
waiting for test-1798450000000 (claude:4f2); new runs are held, Ctrl-C cancels
waiting for APP-7, queued for iPhone (held by w1:p2); new runs start as normal, Ctrl-C cancels
```

- Held runs (`run`, `exec`, and dibs on a simulator or a database) start when the update is
  cancelled. If it goes ahead instead, they fail with `unavailable` and started nothing: run them
  again. So do a `wait`, `logs --follow` or queued dib that is open at that moment. The time limit
  of `run/exec --wait` counts while a run is held; one whose limit runs out never starts.
- A job may start runs and take dibs of its own while an update waits for it: a test script that
  calls `collie exec` goes on as soon as a build slot is free, and the update then waits for that
  run too. With a single slot, an `exec` that waits for another `exec` waits forever, with or
  without an update. collie knows such calls by the `COLLIE_RUN` it sets in every build, server,
  task, command and `[prepare]` it starts, so a script that clears the environment has to pass it
  on.
- `collie daemon update` from inside a job that it would wait for, as in
  `collie exec -- sh -c 'cargo build && collie daemon update'`, is refused with `bad_request`.
- While any run is queued for a device, new runs start as normal, since a device can stay taken for
  hours.
- There is no time limit. `Ctrl-C` cancels and changes nothing; `collie stop` on what is in the way
  lets the update through.
- The new build is tried out first. When it fails, or can't be run, the update ends with
  `unavailable` and says why; everything runs on under the old build, and you can update again.
  macOS refuses to run a downloaded build that it has quarantined: approve it in macOS first.
- A new build that can't read what this daemon hands over needs a full restart instead, and the
  error says so: `collie daemon stop` stops every process it runs, and the next command starts the
  new build.
- A new build that passes that check but dies while loading loses the running processes. The next
  `collie` command starts a new daemon, which stops what is left of them; `daemon.log` in the state
  dir says what happened.
- The daemon keeps the environment it was started with, such as its `PATH`. Changing that takes a
  restart.
- A daemon from before this command (0.2.0 or older) needs one full restart first:
  `collie daemon stop` stops every process it runs, and the next command starts the new build.

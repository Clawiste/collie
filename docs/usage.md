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
stopped or ended before it was ready, and 124 when it still runs after MS (default 540000).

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

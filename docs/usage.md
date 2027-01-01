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
  cancelled, and once on the new build if it goes ahead. The time limit of `run/exec --wait` counts
  while a run is held; one whose limit runs out while the update waits never starts, and neither
  does one whose command you stopped.
- A command that waits when the update goes ahead carries on by itself: `wait`, `run/exec --wait`,
  `logs --follow`, `events` and a queued dib. The follow misses and repeats no line, a time limit
  goes on counting, and a queued dib may lose its place in the queue. When the new build dies or
  hangs, the command fails within about 30 s with `unavailable`: "the daemon did not come back from
  moving to another build". That can be up to 30 s past a `--timeout` of its own. A held run then
  started nothing; `daemon.log` says what went wrong.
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
- A command that is still reading its answer, such as a long `logs --all`, gets all of it first. One
  that reads nothing for 5 s, because it is suspended for example, no longer holds the update up. If
  its answer was too long to leave behind for it, it prints none of it and fails with "the daemon's
  answer was cut off"; run it again. A program that has its answer and only keeps its connection open
  doesn't hold the update up either.
- The new build is tried out first. When it fails, or can't be run, the update ends with
  `unavailable` and says why; everything runs on under the old build, and you can update again.
  macOS refuses to run a downloaded build that it has quarantined: approve it in macOS first.
- A new build that can't read what this daemon hands over needs a full restart instead, and the
  error says so: `collie daemon stop` stops every process it runs, and the next command starts the
  new build.
- A new build that passes that check but dies while loading loses the running processes, and the
  commands that waited fail as described above, without starting a daemon. The next `collie` command
  starts a new one, which stops what is left of the processes; `daemon.log` in the state dir says
  what happened.
- The daemon keeps the environment it was started with, such as its `PATH`. Changing that takes a
  restart.
- A daemon from before this command (0.2.0 or older) needs one full restart first:
  `collie daemon stop` stops every process it runs, and the next command starts the new build.

## When the daemon hangs

A command that hears nothing for 10 s asks the daemon for a sign of life, and again until one comes.
While the daemon answers, the command waits on, however long the work takes. After 30 s without an
answer it fails with `unavailable`. What you asked for may still happen if the daemon wakes up: after
a failed `collie run web`, `web` can still start.

A daemon that hangs can't stop itself, so `collie daemon stop` prints the command that ends it, a
`kill -9` of the process that holds `daemon.lock`. Paste it into a shell as it is: the path in it is
quoted. The next command starts a new daemon, which stops every process the old one ran. Nothing is
killed unless you run that command yourself. If the daemon wakes up by itself after all, it still
carries out the stop: it stops every process and ends.

`collie tui` loads logs, test results and recent runs in the background: you can go on moving,
scrolling and quitting, and it says "loading…" until they are there. After 30 s the pane shows
"daemon gone". It goes on by itself once the daemon answers.

What a key asks for, such as a stop, a release or a pin, is sent in the background too, and the
bottom line says "stopping web…" until it is done. What you press meanwhile follows in that order,
except that after 30 s without an answer the next one goes ahead. A second stop, release or pin of
the same thing changes nothing while the first is on its way, and a stop ends only the run it was
pressed for, not a newer one. After 30 s without a sign of life the pane says that it failed; it may
still happen later, if the daemon wakes up. What you press while the pane says "daemon gone" happens
once an update's new build is up.

No key starts a daemon, `r` included: after `collie daemon stop` the pane says that it wasn't sent.
Open the pane again, or run any other `collie` command, such as `collie status`, to start a daemon;
a pane that is still open then goes on with it. Pick a dib again before you release or renew it.

Quit while something wasn't sent yet, and the pane waits up to 6 s for it, then says on the terminal
that it was not sent: do it again. What was sent less than a second ago it gives the rest of that
second, in case an update makes it send that again. The terminal also says what failed, and that
quitting cancels a run that an update still holds.

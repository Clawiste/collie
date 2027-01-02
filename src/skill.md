---
name: collie
description: "Run, watch, test and stop project processes (dev servers, binaries, iOS apps, one-off builds, checks and test commands) shared with a human and other agents, and call dibs on ports, simulators, devices and throwaway Postgres/Redis databases. Use when you need to start a project process or command, read its logs, wait for it to be ready or finished, or hold a port, simulator, device or a database."
---

# collie — project cockpit for a human and coding agents

`collie` runs project processes inside one shared daemon so a human and several agents can
see and use the same running server without starting duplicates or fighting over ports.
In herdr, the human watches everything in the Collie pane.

What it hosts: dev servers, binaries and iOS apps (`collie run <target>`), and one-off
commands such as builds, lints and test runs (`collie exec`, or a task declared in
`collie.toml`; see "Exec and tasks").

## Topics

This guide covers everyday use. The rest is in topics the CLI prints. Read the matching one before
you do any of these, once per session:

| Before you | Read |
| --- | --- |
| run tests (cargo, npm, Xcode), run only some of them or read their results; give a command its own simulator or device | `collie skill tests` |
| run or build an iOS app or framework scheme, tap or screenshot it, or choose, slim or template a simulator, or use a physical device | `collie skill ios` |
| need a throwaway Postgres or Redis | `collie skill databases` |
| look for build warnings, lint or TODOs | `collie skill problems` |

## Rules

- Check `collie status` before `run`; use a running process (logs, port) rather than start another.
- Never pass `--take` unless the user asked: it stops another holder's process, or releases or renews
  their dib.
- Build, run and test only through collie (`collie run <target>`, `collie exec`), not in your shell.
- Always pass `--name` to `exec`, and always name the target on `stop`.
- For a one-shot command, `run/exec --wait`; on exit 124 run the `continue:` line it prints.
- Wait in the foreground, and keep each Bash call's waits at 540000 ms or less in total.
- `logs --mark` before a step, `logs --since` after it; read failures with `logs --level error`.
- Never run `collie daemon stop` or `collie daemon update`: the first stops every process the daemon
  runs, the second holds everyone's new runs, so they're the user's call.
- When a command fails with `unavailable` because the daemon has not answered, tell the user. Never
  run the `kill` command that `collie daemon stop` prints: it costs every running process.
- Don't work around a build queue (your own shell, stopping someone's build): wait for it.
- Don't change what the user set up unless asked: `sims set`, `--remote`, `~/.config/collie/`.
- When you're done, `collie stop` your test runs and simulators and `dibs release` your dibs.

herdr is optional. Your identity (the "holder") depends on where you run:

- In herdr (`HERDR_ENV=1`), the holder is your herdr pane (`HERDR_PANE_ID`). When your pane
  closes, everything you started or called dibs on is stopped and released.
- Outside herdr, the holder is your Claude Code session (`claude:<session id>`), or whatever
  `COLLIE_HOLDER` pins it to; otherwise the shell you call `collie` from. Every agent of one
  session, subagents too, shares that holder: always name the target on `stop`, and check
  `collie status` before `run`, since a teammate's process restarts instead of failing `held`.
  To work separately, set `COLLIE_HOLDER=<name>` on each command. Nothing is released for you:
  dibs last until you `dibs release` them or their 2h TTL runs out, which also stops a process
  holding them (a port, simulator or device). Other processes run until you `stop` them.

## Learn the CLI

The installed binary is the authority. Start with `collie --help`, then `collie <verb> --help`.
Every verb takes `--json`; streams print NDJSON. Errors print `error: <message>` on stderr, or
`{"error":{"code":..,"message":..}}` with `--json`, and exit 1. `run/exec --wait` exits 124
instead when the process still runs, or never started (see "Exec and tasks").

A warning on stderr (`warning: …`, a `{"warning":..}` line with `--json`) saying the daemon runs
an older build means features in this skill may be missing from it. It shows once per daemon build
and holder, so remember it for the session. Tell the user, who can run `collie daemon update`: it
keeps running servers and apps. Don't run it yourself.

While such an update waits for builds and tests, a new `run` or `exec` prints nothing until the
update is cancelled or done, and `collie status` ends with an `update: waiting for …` line. Only
while a run is queued for a device do new ones start as normal. Let it wait; don't start the command
another way. The limit of `--wait` counts meanwhile: when it runs out while the update waits, the
command exits 124, says that it did not start, and never starts; run it again. What a build or test
that the update waits for starts itself isn't held. Once the update is done a held command starts,
and an open `wait`, `logs --follow` or queued dib carries on, by itself. Only when one fails with
`unavailable`, "the daemon did not come back from moving to another build", did the new build die or
hang: a held command started nothing, and if it died the processes that ran are lost. `daemon.log`
says why; run it again. "The daemon has not answered for 30 s" is another case: it hangs, and what
you asked for may still happen later, so look at `collie status` before you ask again.

```bash
collie targets --json            # what can run here, and what each needs (e.g. a port)
collie run <target> --json       # call dibs, build, launch; prints process id, `leases`, port
collie status                    # this worktree's processes, your dibs, the build slots
collie status --all              # every worktree's, and everyone's dibs
collie status --json             # the whole snapshot: every process and dibs, who holds it, slots
collie stop [<target>…]          # default: everything you hold
collie pin <target> [--rm]       # pin or unpin it for the user, in every worktree of this repo
```

`targets --json` says `pinned: true` or `false` on every target. A pin belongs to the target's
folder, so to pin one of two same-named targets of packages in different folders, run `collie pin`
in its folder. Same-named binaries in one cargo workspace share one folder, so they share a pin.

`stop`, `wait` and `logs` take target names or process ids: a name finds this worktree's
processes, an id any worktree's. When nothing here has that name, they fail with `not_found`
(`no process for <name>`); when that name runs in other worktrees, the message also says where it
looked and lists up to 3 of them with their ids. `stop a b` stops what it finds and then fails for
the rest; a bare `collie stop` holding nothing prints an empty `stopped`. Stopping a name that
already left `status` fails `not_found` too, which is harmless at cleanup.

## Read logs without re-reading

Take a cursor before you act, then read only what happened after it:

```bash
cursor=$(collie logs --mark <target>)
# ... make a request, run a test, send a prompt ...
collie logs --since "$cursor" --json            # new records, then a {"cursor":..} line
collie logs --since "$cursor" --level warn      # only warnings and errors
```

Always `logs --mark` before a step and `logs --since` after it. Carry the returned cursor
forward to the next `--since`: in text it is the last line, `cursor: <cursor>`, printed only after
`--since <cursor>`; with `--json` it is always the `{"cursor":..}` line.

A cursor belongs to one run. If the target has been restarted since you took it, `logs --since`
still returns that old run's records, and warns on stderr:
`warning: cursor is for ended run <X>; latest is <Y> (…)`; with `--json` the warning is a
`{"warning": …}` line. Take a new `--mark` after a restart. A malformed cursor fails with
`bad_request`.

`logs` reads a target's latest run: its last 200 records (`--tail N` for N). `--all` reads every
record of the run. Search instead of paging:

```bash
# records matching a regex (Rust syntax, case-sensitive; `(?i)` ignores case), from the whole run
collie logs --grep 'panicked|FAILED' <target>
# the last 20 that pass the filters
collie logs --tail 20 --level warn <target>
# every record of the last 10 minutes (also 30s, 2h, 1d); with --run, of that run
collie logs --since 10m <target>
```

A bad `--grep` pattern fails with `bad_request`. `--since` takes a duration (a number and `s`,
`m`, `h` or `d`), else a cursor: any other value (`5x`) fails as a malformed cursor
(`bad_request`). A cursor already names its run and reads everything after it, so it doesn't go
with `--run` or `--tail` (`bad_request`).

An ended run still in `status` (exited, crashed, timed-out, or stopped on another Mac) is read as
it is. Once the target has left
`status` (stopped), `logs <target>` reads its last ended run in this worktree, and says so on
stderr: `note: <target> isn't running; showing its last run <id> (stopped, ended 3m ago)`, a
`{"warning": …}` line with `--json`. `logs <id>` reads any run by its
id. `logs --follow` reads live runs only: on an ended one it fails with `not_found`, naming the
last run's id.

Ended runs (their logs, test results and `history` entries) are kept 7 days from their last log
line; the oldest go sooner once all logs pass 500 MB. A target's latest run in a dir is kept,
however old, as long as that dir exists; once the dir is gone it ages out like the rest:

```bash
# the whole latest run, warnings and errors
collie logs --all --level warn <target>
# ended runs in this worktree, newest first; --all for every worktree
collie history [<target>] --json
# an earlier run's log, by the id `history` lists
collie logs --run <id> --level error
```

A Swift compiler diagnostic is one record with its source excerpt and notes, so `logs --level warn`
returns each warning with its context. In the output of node scripts, tasks, `exec`, and Xcode
builds and simulator runs (not cargo targets or physical devices), a code frame (`> 1 | …`, an
indented `| ^`, `5| …`, a caret line) joins the record of the line above it, as under a Next.js,
Vite (rolldown) or Vitest error.

To follow everything from a program, use `collie events`: one JSON line with what changed since
`--since <cursor>`, waiting up to `--timeout` for a change (`collie events --help` lists its keys).
After one with `"more":true`, ask again at once with `--group 0s`, so the rest doesn't wait. It
starts no daemon: code `unavailable` without one. For one run, use `logs --since` or `wait`.

## Wait, don't poll

```bash
# alternatives: one per Bash call
collie wait --until built     --timeout 300000 <target>
collie wait --until port-open --timeout 60000  <target>   # server accepts connections
collie wait --timeout 540000 <target>                     # until it ends (`--until exited`)
```

`run` and `exec` can wait themselves: `--wait` (see "Exec and tasks").

Wait in the foreground. Never put a build or test in the background and end your turn: nothing
wakes you when it finishes. A Bash call is capped at 600000 ms, so keep the waits of one call at
540000 ms or less in total, `run/exec --wait` (540000 by default) included: one wait per call, or
one `wait` naming several processes. Always pass `--timeout`: without it `wait` never gives up. A
`wait` timing out never stops the process. This replaces `sleep` and `grep` loops over the logs.

What `wait` gives:

- Reached: exit 0, and the process on stdout (a JSON object with `--json`). With `--until exited`,
  the default, its `state` is `exited` (code 0), `crashed` (a nonzero `code`, or a `signal`) or
  `timed-out` (`stopped` only for a run on another Mac that was ended there).
- Timed out: exit 1, code `timeout`, and one line on stdout saying where the process is:
  `<id> still running (4m elapsed, last: <its last log line>); it keeps running: wait again`
  (`{"still": …}` with `--json`). Run the same `wait` again. A build, or a test, task or exec
  run, that has printed nothing for 5 minutes adds `, no output for 12m` (`quiet 12m` in
  `collie status`).
- Ended before reaching the state: exit 1, code `ended`, nothing on stdout:
  `<id> is exited (code 0), will never be port-open`. Read the logs then.
  `--until port-open` on a process without a port fails with `no_port`.
- Stopped while you wait (`stop`, a rerun, a takeover, its dibs let go): exit 1, code `stopped`,
  `<id> was stopped`. The run leaves `status` for `history`, as `stopped`; a later `wait` for it
  fails with `not_found` (unless a rerun took its name).

To wait for several processes, name them all: `collie wait --timeout 540000 a b` waits for each in
turn, within one `--timeout`, prints each result (an NDJSON line each with `--json`), and stops at
the first that fails.

Two different timeouts — don't mix them up:

| | what it limits | when it runs out |
| --- | --- | --- |
| `collie wait --timeout MS` | how long *you* wait | `wait` fails with code `timeout`; the process keeps running |
| `collie run/exec --timeout MS` | how long the *process's run phase* may run (not its build) | collie **kills** it; it ends `timed-out` |

The kill limit is off by default, except for test targets: 30 minutes. `--timeout 0` turns it off. A
`timed-out` process is not `crashed` (`wait --until crashed` doesn't match it; `--until exited`
does), its last log record says it was killed, and a simulator it ran on is deleted, so the next run
gets a fresh one. Use a kill limit for anything that can hang, e.g.
`collie exec --timeout 600000 …`.

Every process result (`run`, `exec`, `wait`, `status --json`) carries `since` and `ended_at` (Unix
ms; `ended_at` is null while it runs), so a duration is `ended_at - since`, and `stage`, how far it
got: `unbuilt`, `built` (its run phase started; a `build` target's build succeeded) or `launched`
(its app launched, or it runs without a simulator or device). `stage` only moves forward, whatever
the `state`; `wait --until built` and `--until launched` go by it. `terminal` is the Herdr desktop
terminal it was started from, or null. `repo` is the git dir that all worktrees of its repo share,
or null outside git.

A process killed by a signal ends `crashed` with `code` null and `signal` set (e.g. 9); a timed-out
one usually has `signal` 15 (collie's TERM; 9 if it ignored that for 3 s). A run ended by collie
(`stop`, a takeover, a rerun, its dibs let go, `daemon stop`) ends `stopped` with `code` null and
`signal` 15. Like `timed-out`, it is not `crashed`. It leaves `status` at once, so you see
`stopped` in `history`, in `logs`' note on its last run and in `run/exec --wait`'s verdict; a
`wait` under way fails with code `stopped`.

## Build slots

collie runs only so many builds at once: a target's build step, an `exec` command and a test run
each take a build slot, an app's or server's run phase doesn't. With every slot taken, a process
shows state `queued` with `"awaits_slot": true` and starts when one frees up, in arrival order.
`wait` waits through it; its timeout line says
`still queued for a build slot (2 of 2 build slots busy: <targets>…)`.

- CI jobs on this machine hold build slots too, as build dibs (`resource: "build"`, holder `ci`,
  with `pid` and `name`; in `builds.running` as `dibs:<id>`). They queue ahead of your builds and
  never preempt a running one. Don't call `dibs acquire build` yourself: collie takes the slot for
  everything it runs.
- A build dib ends when its `pid` exits or it is released, not with the 2h TTL (its `expires_at`
  isn't enforced).
- The cap drops (never below 1) while the slot holders' processes use too much CPU or memory, and
  climbs back once they don't. While it's lowered, every build but one runs at background priority:
  slower, never stopped. The one at full speed is the oldest CI job, else the oldest build.
- While the whole machine is short of CPU or memory, whatever uses it (Xcode, simulators, other
  apps), no build starts beside a running one, even with a slot free; one always runs. The queue
  moves on, in order, once a build ends or the machine has been calm for 30 s. The `wait` line then
  adds `no other starts while the machine is short of CPU` (or `memory`, `CPU and memory`).
- Don't work around a queue (running the build in your own shell, or stopping someone's build). Wait
  for it.
- `collie status --json` shows `pid`, the daemon's own process id, which stays the same through a
  `collie daemon update`, `builds` (`cap`, `running`, `queued`, `usage`, `slowed`, `knobs`,
  `short_of`: what the whole machine is short of, or null, and `machine`: its `cpu` in percent of
  all cores and macOS's `memory_level`, 1 normal, 2 warning, 4 critical; null when unread), and each
  process's `usage` (`cpu` in percent of one core, summed over its process tree; `mem` in bytes).
  Only while a `collie daemon update` waits, it also has `update`: its `holder`, `since`,
  `holds_runs`, and what it waits for in `for`, each with `id` (null for work that is no process),
  `target`, `holder` (null for the daemon's own work) and `device` (`name` and `holder` of the one
  it is queued for, else null).
- The limits are the user's, in `~/.config/collie/config.toml`; never edit it unless asked.

### On another Mac

The user may have a second Mac collie hands slot work to when it would queue here: any `exec`, test
targets, Xcode framework builds, and tasks with `offload = true` in `collie.toml`. The name doesn't
matter. Only git checkouts are copied: a run from a dir in none, such as a folder that holds
several, stays here, and `--remote` there fails with `bad_request`. A process on the other Mac shows
`"remote": {"name": "<host>", "id": "<its id there>"}` (`id` null while a queued one moves there);
nothing else changes: `wait`, `logs` (paths are this machine's), `tests`, `problems`, `stop` and
`history` work as for any process. `status --json` shows the other Mac's slots as `builds.remote`.

- Pass `--local` to `run`/`exec` when the command:
  - writes files you need: a formatter, `lint --fix`, codegen, build output you use afterwards.
    Nothing is copied back from the other Mac;
  - reads files git ignores (`.env`, `.tmp`): they aren't copied there;
  - reads `.git`, which isn't copied either;
  - uses something on this machine: its `localhost`, such as a dibs database (`DATABASE_URL` goes
    along and would point at the other Mac), or files outside the project (`/tmp`, `~/bin`).
- Otherwise pass neither flag: collie picks the Mac with room. Never pass `--remote` unless the user
  asks for it.
- `offload = false` at the top of a `collie.toml` keeps that project on this machine, except what
  sets `offload = true` itself or runs with `--remote`.
- A server started by `exec` can move too: run it as a target, or with `--local`.
- When a run changed project files there, its log and verdict say `changed 3 files on <host>, not
  copied back; rerun with --local: a.rs, …`, and its JSON has `not_copied_back`: `count`, `files`
  (the first 5) and `with` (other runs in the same copy, any of which may have changed them); null
  when none were lost. The exit code doesn't change. If you need those files, rerun with `--local`.
- "Your next test run reuses the simulator" holds only on one machine: alternating machines means
  fresh simulators.

## Sharing with others

- `run` on a target someone else is running fails with code `held` and names the holder.
  Use their running process (read its logs, hit its port) instead of starting another.
- Do not pass `--take` to stop another holder's process unless the user asked you to.
- Need a port for something collie does not run? `collie dibs acquire port --json`, and
  `collie dibs release <id>` when done. Dibs expire after 2h unless you `collie dibs renew <id>`.
  Both fail with code `held` on a dib that someone else holds: check the number. Outside herdr and
  Claude Code, each new shell counts as someone else, even in one script: set the same
  `COLLIE_HOLDER` for `acquire`, `renew` and `release`.

## Exec and tasks

`collie exec` runs any command as a collie process: in your current directory, with your
environment, logged and shown in the Collie pane like a target. Use it for builds, checks and
test runs instead of running them in your own shell.

To build a project that has a target (`collie targets`), such as an Xcode scheme or a cargo package,
use `collie run <target>`, not `collie exec -- xcodebuild …` / `-- cargo build …`: only a target's
build feeds `collie problems` and the pane's Problems tab, so an exec build's warnings and lint
never show there. Keep `exec` for commands that are not a target's build.

```bash
# on exit 124, in the next Bash call: collie wait --timeout 540000 check
collie exec --wait --name check -- cargo check --all --locked   # collie's flags go before `--`
collie logs --level warn check
```

`--wait[=MS]` on `exec` or `run` waits for the process, at most MS (default 540000, counted from
the command's start, so it fits a Bash call; the `=` is required) and prints a verdict:

```text
check: ok · 2m
check: failed (code 1) · 3 errors · 2m
  error[E0308]: mismatched types
  …
check: timed-out · 3 errors · 30m
check: stopped · 4m
dev: ready on :3001 · 12s
MyApp DEV: launched on iPhone 17 · 1m
```

- It waits for what the process is for: a server with a port until it accepts connections, an app
  until it launched, anything else (tests, builds, tasks, exec) until it ends. A test run's verdict
  adds `· 41 passed, 2 failed`. A failed run lists up to 5 error records, and how to read the rest.
- Exit codes: 0 for ok, ready or launched; 1 for failed, timed-out, stopped, ended before it was
  ready or launched (`dev: exited (0) before it was ready`), or any collie error; 124 when MS ran
  out and it still runs: then it prints `wait`'s still-running line and
  `continue: collie wait --timeout 540000 [--until …] <name>`. Run that next; never restart the
  process for it. Without a `continue:` line it did not start, because an update of the daemon
  waits: run the same command again.
- With `--json` it prints the final process, as `wait --json` does; when MS runs out,
  `{"still": …}` on stdout and the error on stderr; when the process is stopped, only the error
  on stderr: code `stopped`, or `not_found` when the stop came before the wait began.
- `--wait` is how long you wait; `--timeout` stays the process's kill limit.

- The result of `wait --until exited` is the exit: `state` is `exited` (code 0), `crashed`
  with the command's `code`, or `timed-out`. A stop while you wait fails the `wait` with code
  `stopped` instead (see "Wait, don't poll").
- Always pass `--name`. Without it the name is the command's first two words (`cargo check`),
  so two different `cargo check …` commands would replace each other. Your rerun under the same
  name stops your old process; another holder's running process with that name fails with
  `held`. Processes with different names run side by side, also in the same worktree.
- Name it `<action>` or `<action>-<subject>`, so the pane's running block and history read alike:
  - `<action>` is the closest of `build`, `test`, `lint`, `typecheck`, `format`, `generate`,
    `migrate`, `bench`, `probe` (one-off diagnostics), `script`, in lowercase;
  - `<subject>` is what it acts on (a scheme, test target, package, crate or module), spelled as the
    project spells it; leave it out for the whole project.
  - Never your role or round (`review-`, `prepr-`, `2`), the ticket, branch, worktree, date or
    attempt: the pane and history show those already.
  - Rerun under the same name, so history groups the attempts; a variant changes the subject, never
    a suffix (`test-ListCoreTests`, not `test-ListCoreTests-2`).
  - E.g. `build-Demo-Dev`, `test-DemoNavigationTests`, `test` (the whole suite), `lint`,
    `typecheck`, `generate` (tuist or openapi), `generate-api`, `migrate`, `probe-nav-stack`. Tasks
    in `collie.toml` keep their own names.
- Environment passes through, so set what the command needs in front of `collie`:
  `CARGO_TARGET_DIR=.tmp/x RUSTFLAGS=… collie exec --name build -- cargo build --workspace --timings`.
- Every process runs with `PYTHONUNBUFFERED=1` and `NSUnbufferedIO=YES` unless your environment sets
  them, so Python and Foundation output arrives line by line. C programs using stdio still buffer
  their output to a pipe.
- A cargo build waiting on a lock another build holds (`Blocking waiting for file lock on …`)
  logs it as `warn` and shows `"blocked": true` in `status --json` until it prints anything
  else. Give your build its own `CARGO_TARGET_DIR` instead of waiting for someone else's.
  (yarn's and xcodebuild's lock lines are matched too, but untested.)
- Lines that report a failed test (e.g. `test x ... FAILED` from cargo, `not ok` from node:test,
  `FAILED` from pytest, `--- FAIL:` from go test) are `error` records:
  `collie logs --level error <name>` lists the failures.
- The Collie pane lists a live `exec` run under "running" and an ended one under "recent", not
  with the targets. It can stop one but not rerun it. Rerun it with `collie exec`.

A repo can declare its usual commands as tasks in `collie.toml`, at or above where you run collie:

```toml
[tasks.lint]
cmd = "cargo clippy --all-targets -- -D warnings"
```

Tasks are targets (`collie targets` lists them with `kind: "task"`): `collie run lint`, then
`wait`/`logs`/`stop` by name; the pane can rerun them. A task runs in the directory of its
`collie.toml`. If that file doesn't parse, or a task has the name of a detected target,
`targets` and `run` fail with code `bad_config`, naming the file and the problem: fix the file.

A repo whose project files are generated (Tuist, XcodeGen, CocoaPods) declares how to bring
them up to date:

```toml
[prepare]
cmd = "tuist generate --no-open"
watch = ["Project.swift", "Tuist", "Projects", "Package.swift", "Package.resolved"]
```

Before any target of that repo builds, collie runs `cmd` in the `collie.toml`'s directory when it
never succeeded there or a `watch` path changed since it last did (a directory counts every file
in it, so adding or removing one counts); with no `watch`, before every build. Its output is the
run's first `build` lines. If it fails, the run ends `crashed` without building. In a fresh
worktree, where nothing is generated yet, `collie run <scheme>` runs it first, then finds the
scheme; a failure there is code `prepare_failed` with the output's last lines. Don't generate the
project yourself before `collie run`; `collie exec` commands skip `[prepare]`.

In `watch`, `*` matches any run of characters within one path segment (`Projects/*/Project.swift`),
but no leading dot unless the segment starts with one; adding or removing a match counts as a
change. A `**` segment matches zero or more directories, but no dot directories or symlinks: with
`Projects/**/Project.swift`, both `Projects/Project.swift` and `Projects/A/B/Project.swift`. It
walks everything below it on each check, build output and dependencies too, so start it as low as
you can: that entry is cheaper than `**/Project.swift`. To count everything in a directory, name the
directory.

An entry that matches nothing doesn't fail the run: `collie run` prints `warning: [prepare] in
<file>: watch entry "<entry>" matches nothing` on stderr (`{"warning": …}` with `--json`) and logs
it. Fix the entry's spelling, or ignore it for a file that doesn't exist yet.

`collie run <target> -- <args>` appends args to what the run starts: for a task, to the end of
its `cmd` line; for a binary or npm script, to its command line. Builds don't get them (except
`cargo test`'s, see `collie skill tests`), and iOS apps refuse them (`bad_request`).

`collie run --build-only <target>` only builds it: no dibs on a port, simulator or device, no run
phase. It ends `exited` once built, or `crashed` with a `collie:` error record when the target has
no build step (a task, an npm script). Its process shows `"scope": "build-only"`. It never stops or
is refused by a full run of the target, and replaces only your earlier build-only run of it (another
holder's live one is `held`). It refuses the flags of a destination or a run phase (`--device`,
`--runtime`, `--sim`, `--physical`, `--slim`, `--stock`, `--only`, `--timeout`, `--no-queue`, args).
It accepts `--profile`, and applies only the profile's `configuration` (see "Profiles").
Two builds of one target in one worktree share its build dir: a cargo build waits on the other's
lock (`blocked`); a second xcodebuild fails with `database is locked`, so wait for the first.
`collie run --build-only --wait <target>` builds and gives the verdict.

### Profiles

A repo can name sets of run settings in `collie.toml`: the file in the target's directory, the one
its `[targets.<name>]` come from (not one above it, as tasks and `[prepare]` may be).

```toml
[profiles.german]
language = "de"            # the app's language
region = "de_DE"           # a locale id
location = "Berlin"        # a city below, or "52.52,13.40"
appearance = "dark"        # "dark" or "light"
configuration = "Release"  # the Xcode build configuration

[profiles.plain]           # sets nothing: a run without the target's default

[targets.MyApp]
profile = "german"         # what its runs use when they name none
```

- `collie run <target> --profile <name>` runs with that profile. Without `--profile` a run uses the
  target's `profile`, else none. Only pick one the user asked for, or that the task needs (a German
  screenshot, a Release check).
- Each ecosystem applies a key in its own way; for iOS see "Profiles on iOS" in `collie skill ios`.
  Cargo, npm and task targets apply no keys yet.
- A name the file doesn't define fails with `not_found`, listing the profiles it does. A key the
  run can't apply (a location on a physical device, any key on a cargo, npm or task target) fails
  with `bad_request` naming the key, before any dibs; that holds for the target's default profile
  too. An unknown key or a bad value in the file, or a `[targets.*]` `profile` naming no profile,
  is `bad_config`.
- The run's log starts with `collie: profile <name>: <key> <value>, …`. The process shows
  `"profile": "<name>"` in `run`/`status --json` (null for none), and `collie status` adds
  `profile <name>`. `targets --json` shows each target's default `profile` and the `profiles` its
  file defines (each left out when there are none).
- A `--build-only` run applies only `configuration`, since the others act in the run phase. Its log
  record names the keys it skipped. A `kind: "build"` target refuses the other keys.
- The cities `location` knows (any case): Berlin, London, New York, Prague, San Francisco, Tokyo.

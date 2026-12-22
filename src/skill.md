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

## Rules

- Check `collie status` before `run`; use a running process (logs, port) rather than start another.
- Never pass `--take` unless the user asked: it stops another holder's process.
- Build, run and test only through collie (`collie run <target>`, `collie exec`), not in your shell.
- Always pass `--name` to `exec`, and always name the target on `stop`.
- For a one-shot command, `run/exec --wait`; on exit 124 run the `continue:` line it prints.
- Wait in the foreground, and keep each Bash call's waits at 540000 ms or less in total.
- `logs --mark` before a step, `logs --since` after it; read failures with `logs --level error`.
- Never run `collie daemon stop`: it stops every process the daemon runs, so it's the user's call.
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
instead when the process still runs (see "Exec and tasks").

A warning on stderr (`warning: …`, a `{"warning":..}` line with `--json`) saying the daemon runs
an older build means features in this skill may be missing from it. It shows once per daemon build
and holder, so remember it for the session. Tell the user; never run `collie daemon stop` yourself:
it stops every process the daemon runs, other agents' and the user's included.

```bash
collie targets --json            # what can run here, and what each needs (e.g. a port)
collie run <target> --json       # call dibs, build, launch; prints process id, `leases`, port
collie status                    # this worktree's processes, your dibs, the build slots
collie status --all              # every worktree's, and everyone's dibs
collie status --json             # the whole snapshot: every process and dibs, who holds it, slots
collie stop [<target>…]          # default: everything you hold
```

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
the `state`; `wait --until built` and `--until launched` go by it.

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
- `collie status --json` shows `builds` (`cap`, `running`, `queued`, `usage`, `slowed`, `knobs`,
  `short_of`: what the whole machine is short of, or null, and `machine`: its `cpu` in percent of
  all cores and macOS's `memory_level`, 1 normal, 2 warning, 4 critical; null when unread), and each
  process's `usage` (`cpu` in percent of one core, summed over its process tree; `mem` in bytes).
- The limits are the user's, in `~/.config/collie/config.toml`; never edit it unless asked.

### On another Mac

The user may have a second Mac collie hands slot work to when it would queue here: test targets,
Xcode framework builds, and tasks or `exec --name` commands named `test`, `lint`, `typecheck` (or
`test-…`, `lint-…`, `typecheck-…`). Such a process shows
`"remote": {"name": "<host>", "id": "<its id there>"}` (`id` null while a queued one moves there);
nothing else changes: `wait`, `logs` (paths are this machine's), `tests`, `problems`, `stop` and
`history` work as for any process. `status --json` shows the other Mac's slots as `builds.remote`.

- Pass `--local` to `run`/`exec` when the command needs this machine: build output it will use here,
  a server on this machine's `localhost`, or git during the build (the other Mac gets the tree
  without `.git`).
- Never pass `--remote` unless the user asks for it.
- A command that writes to the tree (a formatter, `lint --fix`, codegen) must not be named `test`,
  `lint` or `typecheck`: its writes would land in the other Mac's copy and be lost.
- "Your next test run reuses the simulator" holds only on one machine: alternating machines means
  fresh simulators.

## Sharing with others

- `run` on a target someone else is running fails with code `held` and names the holder.
  Use their running process (read its logs, hit its port) instead of starting another.
- Do not pass `--take` to stop another holder's process unless the user asked you to.
- Need a port for something collie does not run? `collie dibs acquire port --json`, and
  `collie dibs release <id>` when done. Dibs expire after 2h unless you `collie dibs renew <id>`.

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
  process for it.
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
- The Collie pane lists a live `exec` run under "running" and an ended one in its history, not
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

`collie run <target> -- <args>` appends args to what the run starts: for a task, to the end of
its `cmd` line; for a binary or npm script, to its command line. Builds don't get them (except
`cargo test`'s, see "Tests"), and iOS apps refuse them (`bad_request`).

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
- Each ecosystem applies a key in its own way; for iOS see "Profiles on iOS". Cargo, npm and task
  targets apply no keys yet.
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

## Problems

`collie problems` lists this worktree's build warnings, errors and lint (from its targets' builds,
not `exec` runs) and its `TODO`/`FIXME`/`HACK` comments, one per line in the compiler's shape
(`path:line:col: warning: …  [target]`). It's display only: it never fails, and whether a warning
matters is the project's call, not collie's.

```bash
# only what this branch added: on lines added since it left the default branch
collie problems --new
# scan the TODOs again (otherwise again only after a target's run ends)
collie problems --rescan
# items with their sources (target, run, log cursor), totals, the base branch
collie problems --json
```

- A file's warnings stay until it's rebuilt: an incremental Xcode build doesn't repeat the warnings
  of files it didn't compile, so a no-op build doesn't clear them. A warning that went away because
  another file changed stays until its own file changes.
- A build that failed with no error on a file (a signing error, a crashed compiler, only
  `** BUILD FAILED **`) is one error item without a path, `error: <its first error line>  [target]`,
  until the target's next run. On a branch it counts as new.
- `new` compares with `origin/HEAD` (else `main`/`master`), uncommitted edits included.
- An untracked file is invisible to both `new` and the TODO scan until you `git add` it.

## Tests

Cargo workspaces and npm packages have test targets, found with no config: `collie targets --json`
lists them with `kind: "test"` (`cargo test` per cargo workspace; the `test` and `test:*` scripts
of a package.json).

```bash
# everything `cargo test` runs at the workspace root
collie run "cargo test" --json
# args go to `cargo test`: a package, a filter
collie run "cargo test" -- -p alpha parses_dates
# npm: args go to the script
collie run test -- --test-name-pattern=parses
# a verdict with the totals and the first failures
# on exit 124: collie wait --timeout 540000 "cargo test"
collie run --wait "cargo test"
# the failing tests, panics with file:line, the summary
collie logs --level error "cargo test"
```

- `exited` (code 0) means the tests passed; `crashed` with a code means some failed (or didn't
  compile: then the build's `error` records say why, and `stage` is `unbuilt`).
- For `cargo test`, the args narrow the build as well as the run: `-- -p alpha` compiles only
  alpha's tests. `-- --doc` runs only the doc tests; the build step leaves it out.
- For cargo, `wait --until built` returns once the tests are compiled. Compiler warnings come
  once, from the build; the run doesn't repeat them.
- Arguments for the test binaries go after a second `--`:
  `collie run "cargo test" -- -- --nocapture`.
- Use `collie run "cargo test"`, not `collie exec -- cargo test …` at the workspace root: that
  exec's default name is also `cargo test`, so it replaces the target's process.

### Build progress

While a process builds (an `exec` of `cargo` or `xcodebuild` too), and only then, `status --json`,
`run --json` and `wait` show `"progress": {"done", "total", "unit", "estimated", "targets"}`, absent
otherwise. Cargo counts `crates` of a `total` it reports (`estimated: false`). Xcode counts `steps`,
with `"targets": {"started", "total"}`. Its `total` is the step count of the last successful build
of the same target in the same dir (`steps` in `history`), so `estimated: true`, or null when there
is none. The progress lines themselves stay out of `logs`.

### Test results

A cargo, Xcode or node:test test run's process (`run`, `wait`, `status`, `history`) carries
`"tests": {"passed", "failed", "skipped", "duration_ms"}`. While it runs these are counted from its
output and approximate. When it ends they are the parsed results. `duration_ms` is the sum of the
tests' durations, and null for cargo, which prints none. `tests` is null for other runners (vitest,
jest), for an app's or a server's run, for a command that runs no tests, and for a run whose build
failed.

An `exec` or task that runs tests gets `tests` too, behind any wrapper (`tuist test`, `mise run
test`, `sh -c 'cargo test'`): they are read from its output, the lines of cargo's `test x ... ok`,
XCTest's `Test Case '…' passed`, Swift Testing's `✔ Test … passed` and node:test's `ok 1 - …`.
`collie tests --run <id>` has its per-test results. A Swift Testing test's id there is its printed
name, the console names no suite. Don't count `✔` lines yourself.

```bash
collie tests "cargo test"          # per test, its newest result across the target's runs here
collie tests --run <id> --json     # one run's results and totals (ids from `collie history`)
```

"Here" is the target in the dir nearest above yours, so a crate's own `cargo test` and the
workspace's are kept apart. A test is no longer listed once the newest full run (one without
`--only`) lacks it, unless an `--only` run since has it.

`--json` gives `{"sep", "tests": [{"id", "path", "name", "status", "duration_ms", "failure",
"process"}]}`, with `process` and `totals` too for `--run`:

- `id` is what the runner selects: `tests::parses` (cargo), `ListCoreTests/<Suite>/<test>()` (Xcode,
  as `-only-testing:` takes it).
- `path` is `id` split on `sep`. `name` is the test's own name, a Swift Testing display name
  included.
- `failure` is null or `{"message", "file", "line", "cursor"}`. Pass `cursor` to
  `collie logs --since` to read the logs from the failure on. It is null when no log record names
  the test.
- With no results, the code is `not_found`.

To run some tests only, pass ids from `collie tests` to `--only` (repeatable):

```bash
collie run "cargo test" --only tests::parses --only tests::dates::   # a test, and a group
collie run ListCoreTests --only ListCoreTests/ListTests/loads() --only ListCoreTests/CacheTests/
```

- A test's id runs exactly that test. A group's id is its path with a trailing `sep`:
  `tests::dates::` (cargo), `ListCoreTests/CacheTests/` (Xcode, a suite or class).
- Xcode: each id becomes `-only-testing:<id>`, with the trailing `/` dropped.
- Cargo: the ids are libtest filters after the first `--` in the args (one is added if there is
  none), with `--exact` unless an id is a group. Libtest filters loosely:
  - a filter applies in every test binary and to the doc tests;
  - a group matches as a substring, so `tests::` also runs `other::tests::x`;
  - `--exact` covers all filters, so with a group among the ids, the test ids match by substring
    too.
- npm and other targets refuse `--only` with `bad_request`.
- `collie tests` merges such a run into the target's list. Its process shows
  `"scope": "some-tests"` (in `status`, `history`, `wait`; else `full`, or `build-only`), so its
  `tests` totals count only the tests it ran. A stopped or
  timed-out run's results never remove tests from the list either.

### Xcode tests

Every scheme with tests (shared, or your own in `xcuserdata`, where Tuist puts the `…Tests` schemes)
is a `kind: "test"` target; an app scheme's own tests are `"<scheme> (test)"`. They run on a
simulator like an app (`sim`), building with `build-for-testing` and running
`test-without-building`.

```bash
# on exit 124: collie wait --timeout 540000 ListCoreTests
collie run --wait ListCoreTests --runtime 26.5 --device "iPhone 17 Pro Max"
collie logs --level error ListCoreTests                     # failing tests and their file:line
collie run ListCoreTests --runtime 26.5 --device "iPhone 17 Pro Max" -- "-only-testing:ListCoreTests/<Suite>/<test>()"
```

- When a project's snapshot tests are recorded on one simulator kind, always pin it
  (`--runtime 26.5 --device "iPhone 17 Pro Max"` above).
- Builds may run in parallel, and each run gets its own simulator: nothing to gate on. Your next
  test run in the same worktree (any test target, same simulator kind) reuses the simulator the last
  one ended on, still booted, so 26 test schemes don't mean 26 simulators or boots. Only a physical
  device is one at a time: a run on a busy one queues (see "Physical devices").
- When you're done testing, `collie stop <test target>` (or `collie stop`): an ended test run keeps
  its simulator booted until a stop, its pane closing or the 2h TTL, and outside herdr no pane
  closes.
- Args after `--` reach `test-without-building` (e.g. `-only-testing:`), not the build.
- A target whose stored destination is a physical device tests there, which installs an XCTest
  runner app on that device; only the user chooses that, never you.
- Use `collie run <scheme>`. When a run must mirror CI, `collie exec --sim --name <name> -- tuist
  test <scheme> -- -destination id={udid} -collect-test-diagnostics never` is fine, but
  `tuist test` regenerates that worktree's workspace: never while another run is building in the
  same worktree.

### Commands on a simulator or device of their own

A command that needs a destination (`xcodebuild test`, `tuist test`, a script) leases one with
`collie exec`, or `collie run <task>`. Don't share a named simulator, and don't gate on
`pgrep xcodebuild`: each `--sim` run gets a fresh `collie <id>` simulator, booted before the
command. `{udid}` in the command becomes its UDID, and `$COLLIE_UDID` holds it for scripts and task
lines.

```bash
collie exec --sim --runtime 27.0 --device "iPhone 18 Pro" --name unit -- \
  xcodebuild test -workspace W -scheme S -destination id={udid} -collect-test-diagnostics never
collie exec --sim --name ci-test -- \
  tuist test S -- -destination id={udid} -collect-test-diagnostics never
# queues while someone holds it
collie exec --physical "Test iPhone" --name device-test -- \
  xcodebuild test … -destination id={udid} -collect-test-diagnostics never
```

- Always pass `-collect-test-diagnostics never` to `xcodebuild test`: otherwise a failing run spends
  up to 10 minutes collecting a `simctl diagnose` before it ends.

- Always pass `--name`: two `xcodebuild test` execs with the default name replace each other.
- A rerun of the same `--name` gets the same simulator back, still booted. `collie stop <name>` when
  you're done releases it; otherwise it stays booted until your pane closes or the 2h TTL.
- `{udid}` without `--sim` or `--physical` fails with `bad_request`. `--sim`/`--physical` are for
  exec and tasks only; an Xcode target's destination is its own (`sim`).
- Each test may run 600 s at most before xcodebuild fails it as hung, and a whole run 30 minutes
  before collie kills it (`timed-out`, simulator replaced); `--timeout MS` on `run` changes that.

## Databases

For schema, migration or query work, call dibs on a throwaway Postgres or Redis in Docker, and
use its URL. Each dib is its own fresh container on a free port, bound to 127.0.0.1.

```bash
# postgres:17; --image pgvector/pgvector:pg15 for another
collie dibs acquire postgres --json
# redis:7
collie dibs acquire redis --json
# the result's service.url, e.g. postgres://collie:collie@127.0.0.1:54320/collie or redis://127.0.0.1:63790
DATABASE_URL=<service.url> collie exec --name migrate -- diesel migration run
# deletes the container and its data
collie dibs release <id>
```

- The call returns once the database accepts connections. The first use of an image pulls it,
  which can take minutes: `--timeout MS` (default 120000) bounds the pull and then the start. On
  code `timeout` while pulling, the pull goes on: acquire again a little later.
- Code `no_docker`: Docker isn't running. Ask the user to start Docker Desktop; collie never starts
  it.
- They are dibs, not part of a `run`: they stay until you release them, your herdr pane closes,
  or their 2h TTL runs out (`collie dibs renew <id>`), and survive a daemon restart or
  `collie daemon stop`. Release them when done; their data is gone with the container.
- `--preferred` and `--wait` don't apply (`bad_request`); every acquire starts a new container.

## iOS apps (Xcode schemes)

Schemes that launch an `.app` show up in `collie targets` with `needs: [{"kind":"simulator"}]`
and where they run (`sim`: a simulator kind, plus `sim.physical` when a physical device is chosen;
see "Physical devices"). Scheme names often contain spaces: quote them.

Framework and module schemes (no `.app` to launch, no tests) are `kind: "build"` targets:
`collie run <Scheme>` just builds them, for a generic simulator destination with no device, and
ends `exited` when the build succeeds. That's the way to compile one module on its own.

To check that an app or test scheme compiles, without a simulator, `collie run --build-only
<scheme>` builds it the same way (`-destination "generic/platform=iOS Simulator"`; a test scheme
with `build-for-testing`). A target stored on a physical device builds for the generic simulator
too, so a build-only run checks no signing or provisioning.

```bash
# result has simulator.udid, or device.udid on a physical device
collie run "MyApp DEV" --json
# build + first boot take minutes
# on exit 124: collie wait --timeout 540000 --until launched "MyApp DEV"
collie run --wait "MyApp DEV"
```

- Each run calls dibs on its own simulator device (`collie <n>`), created fresh and deleted when you
  let go (stop, pane close, the app exiting, `dibs release`, TTL). A fresh device starts with
  empty app data, so the app is signed out (see "Signing in"), unless the target has a template
  (see "Simulator templates"). Running the same target again from
  the same pane (outside herdr: the same session), while
  the simulator kind is unchanged, keeps the device booted and the app's data, and only reinstalls
  and relaunches. Another holder taking the target over (`--take`) retires your device.
- Need a different simulator for one run:
  `collie run "<scheme>" --device "iPhone 17 Pro" --runtime 26.5`. This doesn't change what the
  target runs on next time. Use `collie sims set "<scheme>" --device … --runtime …` only when the
  user asks to change it; it applies to every worktree of the repo. `collie sims` lists what is
  installed.
- The app's `Logger` output and stdout are the target's logs; build warnings and errors are
  `warn`/`error` records.
- On a simulator a crash isn't reported as `crashed`: `simctl launch` exits 0 when the app dies.
  Read the logs.

### Profiles on iOS

What each key of the run's profile (see "Profiles") does for an Xcode scheme:

- `language`, `region`: the launch args `-AppleLanguages (<language>) -AppleLocale <region>`,
  for this app only: system alerts (permissions, the keyboard) stay in the simulator's own
  language. A test run gets `-testLanguage <language> -testRegion <code>` instead, the code being
  what follows the last `_` of `region` (`DE` for `de_DE`).
- `location`: the simulator's simulated location (`xcrun simctl location <udid> set <lat>,<lon>`).
- `appearance`: the simulator's light or dark mode (`xcrun simctl ui <udid> appearance`).
- `configuration`: `xcodebuild -configuration` for the build, the launch and the tests; a
  `Release` app installs from `Release-iphonesimulator`. A Release test build usually fails at
  `@testable import`; the build log shows it.
- Location and appearance belong to the whole simulator, and a rerun keeps its device. So every
  simulator run, app or test, sets both before the app starts: the profile's, else light and no
  simulated location. That overrides a template's own dark mode too. If the profile's setting
  fails, the run ends `crashed` with a `collie: error:` record naming the key; a failed reset to
  the defaults only leaves a `collie: warning:` record and the run goes on.
- A physical device applies only `language`, `region` and `configuration`; a profile setting
  `location` or `appearance` is refused there (`bad_request`).
- Untested: `-testLanguage`/`-testRegion`, and `language` on a physical device. Check the result.

### Driving the app

collie builds, installs, launches and logs. On a simulator, taps, typing and screenshots go through
the Xcode MCP:

1. Take your UDID from `collie run --json` or `collie status --json` (`simulator.udid`) and only
  ever pass a UDID you hold.
2. `DeviceInteractionStartSession` with `deviceIdentifier: <udid>`, not
  `DeviceInteractionStartWorkspaceSession` or `DeviceInteractionInstallAndRun`: collie already
  built and installed the app, and an MCP install would fight it.
3. `DeviceInteractionSynthesize` to tap, type and capture.
4. `DeviceInteractionEndSession` before you `collie stop` or release your dibs.

The MCP doesn't accept every runtime (it has refused iOS 26.5 devices while accepting iOS 27.0
ones). If it refuses your UDID, its error lists the eligible devices: run on their runtime
(e.g. `--runtime 27.0`). Never pick one of the listed devices that isn't yours.

A screenshot without the MCP: `xcrun simctl io <udid> screenshot shot.png`.

Simulators run headless: collie opens the device in DeviceHub only when the target's `head` is on.
You don't need it; never turn it on (`collie sims set … --head on`) unless the user asks. DeviceHub
keeps a device's window after collie deletes the device (it offers no way to close it from outside);
close it with ⌘W.

Signing in: type test credentials through the MCP. If the app reads credentials from its
environment, set `SIMCTL_CHILD_<NAME>=…` in the environment of `collie run`; `simctl launch`
passes it to the app as `<NAME>`. Never echo credentials into a command line or a log.

### Slim simulators

A slim simulator ([simslim](https://github.com/MobAI-App/simslim)) has about 180 background daemons
switched off and uses about half the memory. Each target stores whether its simulators are slim, for
every worktree of the repo; nothing stored means stock. **Run with the target's stored setting**:
pass neither flag unless the run needs a feature slimming switches off.

```bash
collie sims set "<scheme>" --slim on                  # store: slim (or off, or the categories to keep)
collie sims set "<scheme>" --slim icloud,web,store    # store: slim except those (ids: `simslim profiles`)
collie run "<scheme>" --stock                         # this run stock, whatever is stored (= --slim=off)
collie run "<scheme>" --slim=icloud                   # this run slim except iCloud
collie exec --sim --slim --name test-X -- …           # an exec's --sim simulator, slimmed
```

Run `--stock`, or keep the category (`--slim=<ids>`), when the run needs:

- login, which keeps its tokens in the Keychain: `icloud`;
- purchases (StoreKit, RevenueCat) or push: `store`;
- universal links or deep links: `web`;
- widgets or Live Activities: `widgets`;
- a final manual check before a release: stock.

- A new slim simulator takes about a minute more: simslim reconfigures it and boots it once. A
  re-run keeps it while its setting matches. Before iOS 18.5 a slim device lasts only until it
  reboots, so each run there gets a new one.
- The `simulator` in `run`/`status --json` and in `history` carries `slim`: null for stock, else the
  categories it kept. collie sets it only after `simslim verify` passed.
- Templates are stock (a clone of a slim device comes out stock), so a slim run slims its clone too.
- Without simslim installed a slim run fails with `simslim_missing`:
  `brew install mobai-app/tap/simslim`. `slim_failed` means simslim failed: the run ends, its device
  is deleted (never reused as stock), and there's no fallback to stock — rerun, or run `--stock`.
  Physical devices refuse the flags.

### Simulator templates

A template is a starting point the user prepares (signed in, onboarding done) so every new simulator
of a target starts from it instead of empty. `collie targets --json` shows `sim.template: true` when
one exists, and `collie sims` lists them.

- Only make or delete one when the user asks: `collie sims template "<scheme>"` saves your current
  simulator of that target (it stops your process, clones the device, and replaces any older
  template); `collie sims template "<scheme>" --rm` deletes it. One per target, shared by every
  worktree of the repo. If saving fails, your simulator is kept as dibs (the error names the id);
  `collie dibs release <id>` when you no longer need it.
- A new simulator is cloned from the template only when the run's kind is the template's (same
  device and runtime, e.g. `--runtime 26.5 --device "iPhone 17 Pro Max"`). Otherwise it starts
  empty, and the run's log has a `warn` record saying so. A clone's first log record names its
  template.
- Clones copy the app's data (files, databases). Whether a keychain sign-in survives a clone is
  untested: if the app is signed out anyway, tell the user.
- Disk: a template of an app's simulator is about 1.4 GB, but clones share its blocks (about 10 MB
  each until they change).

### Physical devices

A target runs on a physical iPhone or iPad only when the human has chosen one for it:
`collie targets --json` then shows `sim.physical` (`{udid,name,model,os,state,developer_mode}`),
and `collie run` builds with signing, installs and launches there. `collie sims` lists the devices
and their `state` (`connected`, `disconnected`, `unavailable`).

- Never run `collie sims set … --physical` yourself unless the user asks: these are people's own
  devices. `--device`/`--runtime` on `sims set` switch the target back to a simulator.
- One holder at a time. A `collie run` or `exec` on a device someone else holds queues for it: it
  builds meanwhile, then shows state `queued` until the device is free, and runs then. `wait` waits
  through it, and its timeout line says `still queued for <device> behind <holder>`. `--no-queue`
  fails with `busy` instead; or run on a simulator this once
  (`collie run "<scheme>" --runtime 27.0`). `unavailable` means the device can't be used now (not
  reachable, not paired, Developer Mode off, or not listed): tell the user; don't retry in a loop.
- The first device build of a worktree is a full build plus signing; installing over Wi-Fi
  is slow: when `wait --timeout 540000` fails with `timeout`, repeat it.
- Logs: the app's `Logger` output, debug level included, arrives on `stderr` as plain text
  (`… MyApp[pid:tid] [category] message`), one record per message with its further lines. Its level
  is the level word leading the message (`DEBUG`, `INFO`, `WARN`, `ERROR`…, past `[tags]` and
  emoji), else `error` when it says error/fault/critical, else `info`, so `--level warn` and
  `--level error` work. Crash and abort lines (`Fatal error: …`, `Precondition failed: …`, an
  uncaught exception) are `error` records of their own.
- A crash shows: the process ends `crashed` (code 1) after devicectl's `stdout` line
  `App terminated due to signal 11.`. `collie stop` ends the app on the device.
- Letting go (stop, pane close, release, TTL, a failed build or launch) leaves the app
  installed with its data: the next holder may find it signed in.
- Untested: a locked phone may fail the install or launch. If a run ends `crashed`, read the
  logs and ask the user to unlock it.
- Don't drive a physical device through the Xcode MCP unless the user asks: it is untested
  with collie, and the MCP matches `deviceIdentifier` fuzzily, so a near miss lands on someone's
  phone. If asked, pass the full UDID from `collie status --json` (`device.udid`) and check which
  device the session reports.
- Environment: `DEVICECTL_CHILD_<NAME>=…` in `collie run`'s environment reaches the app as `<NAME>`.

# Changelog

Every release of collie, newest first. The CLI, the daemon and the files collie saves change
together: move the daemon to the new build after an upgrade, with `collie daemon update`.

## 0.3.0 — Unreleased

- `collie daemon update` moves the daemon to a newly installed build and keeps running servers and
  apps, with their pid, port, dibs and logs. It waits for builds, tests and other short work, and
  holds new runs meanwhile; `Ctrl-C` cancels, and `collie status` shows what it waits for. Held runs
  then start on the new build, and an open `wait`, `run/exec --wait`, `logs --follow`, `events` or
  queued dib carries on by itself, and so does a command sent just as the update goes ahead. An open
  `collie tui` also shows the results of tests that ended just as the update went ahead. A command
  that has stopped reading a long answer doesn't hold the update up, and neither does a program that
  keeps its connection to the daemon open after its answer. A held run whose command you stopped
  meanwhile never starts. See [Updating](docs/usage.md#updating). A 0.2.0 or older daemon doesn't
  know the command: run `collie daemon stop` once, which stops every process it runs.
- Every build, server, task and command collie runs has its run's id in `COLLIE_RUN`, and a
  `[prepare]` that runs before there is a run has an id of its own. A `collie` command run from a
  job passes it on, so an update that waits for the job doesn't hold what the job starts. An update
  asked for from inside such a job is refused, since it would wait for itself.
- `run/exec --wait` also exits 124 when an update held the run until its time limit ran out. It then
  says that the run did not start, and never starts it.
- A command no longer waits forever on a daemon that hangs: after 30 s without a sign of life it
  fails with `unavailable`. `collie daemon stop` then prints the command that ends the daemon. A
  long `wait` or a quiet `logs --follow` on a daemon that works goes on as before. See
  [When the daemon hangs](docs/usage.md#when-the-daemon-hangs).
- In `collie tui`, the keys that stop a run, release or renew a dib, pin, or choose a simulator no
  longer freeze the pane while the daemon is slow: it says "stopping web…" until the answer, and
  does what you press meanwhile in that order, unless one has no answer for 30 s. A stop ends the
  run it was pressed for, never a newer one of the same target. Pressed during an update, they
  wait for the new build. Quitting waits up to 6 s for what wasn't sent yet, and then says so on the
  terminal. It also says when it cancels a run that an update still holds.
- No key in `collie tui` starts a daemon any more, `r` included: after `collie daemon stop` it says
  that it wasn't sent. Open the pane again, or run any other `collie` command, such as
  `collie status`, to start a daemon; a pane that is still open then goes on with it.
- In the bottom line of `collie tui`, what became of a key comes before "daemon gone" and "the
  daemon is an older build", which pushed the reason off the edge of an 80-column pane.
- `collie tui` loads logs, test results and recent runs in the background, so you can move, scroll
  and quit while a slow daemon answers. It says "loading…" when that takes a while, and why when it
  fails, with the older test results still on show; a log without a line in it says "no output".
- In `collie tui`, a jump from a problem or a failed test into a very long log keeps the line you
  jumped to on show, also while the run prints on; `G` goes to the end. In any log, the lines you
  scrolled up to stay in place when the pane loads it again.
- In `collie tui`, the log of a run that prints faster than the pane can follow stays on show and
  goes on; it could go empty and stay so. A run that ended while the recent runs couldn't be loaded
  shows as stopped, without a time, until they load.
- The last lines of a log come as fast from a log of hundreds of MB as from a short one, and reading
  a big log, also with `--all`, a filter or `collie events`, no longer keeps other `collie` commands
  and the pane waiting. For the last lines, a filter with few matches, or the problems and test
  results of a run that ended, the daemon needs little memory, however big the log is. It
  doesn't read the log of a server or app again when it is restarted.
- A `collie daemon stop` that was cancelled or gave up before the daemon answered stopped every
  process but left the daemon up, refusing every run. The daemon now ends too, and the next command
  starts a new one.
- `collie tui` keeps its targets when the daemon ends while the pane loads them, and asks again.
- `status --json` has the daemon's `pid` and, while an update waits, `update`.
- `collie pin <target>` pins a target for every worktree of the repo (`--rm` unpins it), and
  `collie targets` says on each target whether it is `pinned`.
- In `collie tui`, a searchable list behind the target's name in the header replaces the Targets tab:
  `1` or a click opens it, pinned targets first, each with its latest result. A click on a star, or
  `P`, pins a target.
- In `collie tui`, `tab` no longer changes which run shows. The pane starts on this worktree's first
  live run, else the first pinned target, else the first target.
- In `collie tui`, test results are a tab beside the logs, for the target on show, instead of a tab
  of the sidebar and a separate report: the counts, the failed tests with their message, every test
  in a tree, and the slowest. `2` opens it and `t` switches between it and the logs; moving through
  it no longer changes the run on show or what `s` stops. `r` runs the marked tests, else the
  selected failure or row of the tree, else the whole target.
- Offloading could delete your files on the other Mac when a folder that `[remote.paths]` maps a
  worktree to already held some and wasn't a copy of collie's. It now refuses such a folder. It also
  refuses a path there with a space, a quote or another character the shell there could misread
  (see [Offloading to another Mac](docs/offloading.md)). An existing empty folder there now works,
  and so does `sh` or `bash` as the login shell there.
- Offloading copied files that git ignores only through `.git/info/exclude` or your global excludes
  file, such as a `.env`, to the other Mac, and deleted what the other Mac had built in folders
  ignored that way. Now they aren't copied, and such folders there are left alone (not yet inside
  submodules or a separate clone in the checkout). Files an earlier version already copied stay
  there until you delete them.
- When the answer of the other Mac's daemon is cut off, collie says so instead of printing a JSON
  error.
- A daemon first started from a git hook asked git about the hook's repo for every project. It could
  copy files ignored only through `.git/info/exclude` to the other Mac, and mix up the repos that
  pins and simulator choices belong to.
- An open `collie tui` could start the daemon again right after `collie daemon stop`. It now waits for
  another command to start one.
- In `collie tui`, the finished runs of the repo and its worktrees are the last group of the running
  list, "recent", instead of a History tab: one line with the last run to end, which `3` or a click
  opens and folds. The pane remembers which. Finished runs of other projects are no longer listed.
  Those of a worktree that has since been deleted are, if they started after the upgrade.
- In `collie tui`, a run under "recent" from a worktree inside the repo's folder, such as
  `.claude/worktrees/x`, now says its branch like one from a worktree beside the repo, so it no
  longer looks like the repo's own.
- In `collie tui`, a live run from a worktree inside the repo's folder is now under "other worktrees"
  with that worktree's folder, not under "yours" or "agents" like the repo's own. Live runs of other
  worktrees and projects name the worktree's folder, also when the target is in a subfolder of it,
  the run waits, such as for a build slot, or its holder has a long name. Live runs from a submodule
  or a separate clone inside the repo are now under "other projects".
- In `collie tui`, `r` on a run of a deleted folder could start a target of the same name from a
  folder above it. It is now refused, and the message names the folder.
- `run`, `exec`, `history` and `status --json` show the git dir that all worktrees of a process's repo
  share, as `repo`.
- `collie problems` no longer lists the problems of another worktree, a submodule or a separate clone
  inside the repo's folder, such as `.claude/worktrees/x`, as the repo's own. They are in the list of
  that folder. Outside git, a problem from a subfolder's run was missing or had the wrong path.
- `watch` in `[prepare]` takes `*` for any run of characters within one path segment
  (`Projects/*/Project.swift`) and `**` for any number of directories
  (`Projects/**/Project.swift`), and adding or removing a match runs the prepare step again. `**`
  walks everything below it, so the lower it starts, the cheaper it is. Each project's prepare step
  runs once more after the upgrade.
- `collie run` warns about a `[prepare]` `watch` entry that matches nothing, exact paths included.
- In `collie tui`, the row of tabs and `☰` are gone. What a run holds (ports, simulators, devices,
  databases and its build slot) is listed under that run, and the rest under "held without a run".
  `4` selects the next dib; on a selected one `n` renews it for 2 h and `x` releases it. That stops
  the run that holds it, and deletes a simulator or a database; the key line names both before you
  press `x`. In a pane narrower than 100 columns the running list is below the logs, at most half as
  high as the pane; `z` folds it to one line there, and hides it in a wider pane.
- What may move to the `[remote]` Mac no longer depends on its name. Any `collie exec` without
  `--local` may, named or not: pass `--local` when it writes files you need or needs this machine. A
  task in `collie.toml` moves only with `offload = true`, so one named `test` or `lint` now stays
  here without it.
- `offload = false` at the top of a `collie.toml` keeps everything of that project on this machine,
  except what sets `offload = true` itself or runs with `--remote`
  (see [Offloading to another Mac](docs/offloading.md)).
- Only git checkouts are copied to the `[remote]` Mac. A run from a dir in none, such as a folder
  that holds several checkouts, stays here, tests and framework builds included, and `--remote`
  there is refused. Of a checkout and a separate clone or submodule inside it, only the one copied
  first is copied, unless the checkout ignores that clone.
- An `exec`, task or test that changed project files on the `[remote]` Mac says so in its log and in
  the `--wait` verdict, and lists them as `not_copied_back` in its JSON: they aren't copied back.
- In `collie tui`, `y` or a click on "y take over" takes over the target that the question names. It
  took over the selected one, or did nothing while a `collie exec` command was on show.
- On macOS, a waiting command could in rare cases hang until an unrelated run ended:
  `collie exec --wait` after its own command had ended, or `collie logs --follow` after the daemon
  had crashed. A run no longer inherits the daemon's connections and other runs' output.
- In `collie tui`, `r` and `F` on a finished run restarted the live run of the same target. They now
  start nothing and say that a newer run is live, and the header and the bottom line don't offer
  them there. After a start from a picked run, the pane shows the new run, so the next `r` restarts
  that one.
- In `collie tui`, the message after picking a simulator or device said "r to restart" also when `r`
  would not restart the live run, such as with a finished run on show. So did the `r` button and the
  bottom line for a live build-only run, though `r` starts a full run beside it. They now say
  "restart" only when `r` does that.
- The number of a released dib isn't given to another one any more after `collie daemon stop`, so a
  late `collie dibs release 3` or `renew 3` can't end or renew a dib that someone else got since.
- `collie dibs release 3` and `renew 3` refuse a dib that someone else holds, with code `held`, and
  name it and its holder. Add `--take` to do it anyway. Outside herdr and Claude Code, a dib you got
  in another terminal counts as someone else's, and so can one that a script got with
  `id=$(collie dibs acquire …)`: such a script can't release its own dib any more until it sets
  `COLLIE_HOLDER`, as in `export COLLIE_HOLDER=my-script`. `collie tui` still releases and renews any
  dib you select; one still open from an older build must be reopened to do so for a dib that someone
  else holds. The Collie panel of the Herdr desktop app does it too, once it is updated: update it
  before collie. An older panel shows "… is held by …; pass --take to release it anyway" for a dib
  that an agent holds, and leaves the dib as it is. Until you update the panel, use the command with
  `--take`.

## 0.2.0 — 2026-12-26

- `collie events` prints what changed since a cursor, processes, dibs, build slots and log records,
  and waits for a change when there is none, so a program can follow collie without polling
  (see [Following changes](docs/events.md)).
- The same messages over a port on this machine, for the Herdr desktop app. It is off until
  `[desktop] enabled = true` in `~/.config/collie/config.toml`.
- `run`, `exec` and `status --json` show the Herdr desktop terminal a process was started from, as
  `terminal`.
- `HC_*` environment variables no longer go to the other Mac with an offloaded run: they name things
  of this one, such as its Herdr desktop terminals.
- A run whose id starts with a dot, as `collie exec -- ./build.sh` gives it, works with
  `collie logs --since`, `collie logs --run` and `collie tests --run`.

## 0.1.0 — 2026-12-23

The first release, for macOS and Linux. The iOS features need a Mac with Xcode.

- One daemon per user runs your project's processes, and everyone in the repo, people and agents,
  sees the same ones: `collie run`, `status`, `logs`, `wait` and `stop`. A second `run` of something
  already running names its holder instead of starting a duplicate; `--take` takes it over.
- Targets found without configuration: Cargo binaries, examples and tests, npm, pnpm, yarn and bun
  scripts, and Xcode schemes. `collie exec` runs any other command the same way.
- An optional `collie.toml` adds tasks, a port per target, a prepare step that runs before a build
  only when its inputs changed, and named run profiles (language, region, location, appearance and
  build configuration), which iOS apps apply.
- Dibs on ports, simulators, physical devices and throwaway Postgres and Redis containers: held by
  one holder, queued for with `--wait`, and freed on release, or after 2 hours unless
  renewed.
- Logs that are cheap to read: `--mark` and `--since` cursors, levels read from the output of
  compilers, test runners and apps, and `--grep`, `--tail` and `--level`. A code frame stays with the
  error it belongs to.
- `--wait` on `run` and `exec` ends with a one-line verdict and an exit code: 0 ok, 1 failed, 124
  still running. `--build-only` builds without launching.
- Test results per test for Cargo and Xcode, with `--only` to rerun one test, a group or the
  failures. `collie problems` lists build errors, warnings and `TODO`s, or with `--new` only what the
  branch added.
- iOS apps on a simulator of your own per holder, made from a saved template or slimmed to use less
  memory, and on physical iPhones and iPads, with a queue when someone else holds the device.
- Build slots: a limit on how many builds run at once, lower when they use too much CPU or memory,
  and one at a time while the whole machine is short. CI jobs on the same machine queue ahead of
  agents. `collie status` shows each build's progress.
- With no slot free, tests, lints and framework builds can run on another Mac over SSH, with logs,
  results and exit shown here.
- History of ended runs and their logs, kept for 7 days.
- `collie tui`, a pane with the targets, tests, history, dibs, live log, report and problems, on its
  own or as a herdr plugin. `?` lists every key.
- `--json` on every command except `tui` and `skill`, errors with a code to branch on, and
  `collie skill`, a guide for agents with topics they read when needed.

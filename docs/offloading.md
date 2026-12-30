# Offloading to another Mac

A second Mac running collie (a Mac mini build box, say) can take slot work off a laptop. When the
laptop has no free build slot (or is short of CPU or memory while a build runs) and the mini does,
collie copies the worktree there with rsync, starts the same run on the mini's daemon over an
SSH-forwarded socket, and mirrors it locally: state, logs (paths mapped back), test results,
problems and the exit. You and every agent keep using the one local `collie`; a process that runs
there shows
`"remote": {"name": "macmini", "id": "<its id there>"}` in `status`. Processes already queued on the
laptop move to the mini as soon as it frees up (`id` is null while one moves).

On the laptop, in `~/.config/collie/config.toml`:

```toml
[remote]
host = "macmini"                                   # ssh destination
socket = "/Users/you/.local/state/collie/collie.sock"  # the mini daemon's socket, on the mini
[remote.paths]
"/Users/you/Projects" = "/Users/you/collie-mirror" # where the copies go there; one to one, absolute
```

The mirror dir on the mini must be collie's alone: never your own checkouts there. collie syncs with
`--delete` and deletes copies of worktrees you remove, so it marks each copy it makes
(`.collie-copy`) and refuses to sync over or delete a git checkout or a dir it didn't make. A copy's
whole path on the mini may hold only letters, digits and `/ . _ - + @ % , = :`, so no spaces: a
worktree whose path there has anything else isn't synced. A linked worktree inside another one isn't
synced with it: it gets a copy when something of its own runs. A separate clone or a submodule
inside a checkout can't have a copy next to the checkout's, as each sync would overwrite the other's
files: whichever was copied first keeps its copy until that checkout is gone from the laptop, and
until then runs of the other stay on the laptop (with `--remote` they fail). A clone that the outer
checkout ignores is no problem.

`collie status --json` shows the mini's slots as `builds.remote` (`cap`, 1 while the mini is short
of CPU or memory, `running`, `queued`, `version`, and `error` when it takes no work: unreachable,
another commit, or new runs held there by a waiting `collie daemon update`).

**What goes:** `exec` commands, test targets (cargo, npm, Xcode test schemes on a simulator), Xcode
framework `build` targets (their build output stays on the mini), and tasks with `offload = true`.
Names play no part. **What never goes:** apps and servers, anything with a port, physical devices,
`exec --sim/--physical`. Per run, `--local` keeps it here and `--remote` sends it there even with a
free slot here (and fails if it can't).

**Only git checkouts are copied.** A run from a dir in no git checkout, such as a mapped folder that
holds several of them, stays here whatever its kind, with the reason in its log when it queues, and
`--remote` there is refused: run it from inside a checkout. The same goes for a checkout whose root
lies outside the mapped folder.

In `collie.toml`:

```toml
# Nothing of this project goes on its own. Above every [table], or it belongs to that table.
offload = false

[targets."cargo test"]
# goes all the same
offload = true

[tasks.check]
cmd = "make check"
# a task stays here without this
offload = true

[tasks.release]
cmd = "make release"
# stays here, --remote included
offload = false
```

The project's switch comes from the nearest `collie.toml` at or above the target's dir (for an
`exec`, yours) that sets it: a nested file without the key inherits it, one with `offload = true`
undoes it. `--local`, `--remote` and a target's own `offload` win over it. While a `collie.toml` on
the way can't be parsed, a run that would need it stays here, with a warning in its log.

**Files a run changes there stay there.** After an `exec`, a task or a test target ends on the mini,
collie looks for project files it created, changed or deleted in the copy, and warns in its log, in
`--wait`'s verdict and in its JSON (`not_copied_back`):

```text
changed 3 files on macmini, not copied back; rerun with --local: a.rs, b.rs, c.rs
```

- The comparison is with the copy as it was synced for that run, not with the laptop's files. Its
  exit code stays what it was.
- Files git ignores (`.gitignore`, `.git/info/exclude`, your global excludes) don't count, nor does
  a file rewritten with the same content. A tracked file that is also ignored isn't reported either,
  nor synced if a `.gitignore` ignores it. In a submodule, a file that only its own `info/exclude`
  ignores does count.
- A `.gitignore` that `.git/info/exclude` or your global excludes ignore isn't copied, so files a
  run makes under its rules can be reported.
- Runs of one worktree share its copy. When another one ran there meanwhile, collie can't tell which
  of them wrote a file, so both say so:
  `3 files changed on macmini while this and test-x ran there, …`. What a sync changes is nobody's.
- A change made at the very moment another run's sync writes the copy can be missed. When the check
  fails or takes over 10 s, the log says `couldn't check for changed files on macmini`.
- `not_copied_back` is null when nothing was left there, and also when no check was possible.

**Setting up the mini:**

- The same collie, built from the **same commit** as the laptop's: every reply carries the daemon's
  commit, and a mismatch (or `unknown`, a build outside git) stops offloading with a warning in
  `builds.remote.error`.
- Its daemon as a LaunchAgent (see [CI on the same machine](ci.md)), started through a login shell so
  the runs get your `PATH` and toolchain:
  `<array><string>/bin/zsh</string><string>-lc</string><string>exec ~/.local/bin/collie daemon --foreground</string></array>`.
  The laptop sends only the env that isn't machine-specific: no `HERDR_*`, `HC_*` or `SSH_*`
  variables, for example.
- The laptop's daemon runs `ssh` itself, often without an ssh agent (a LaunchAgent has no
  `SSH_AUTH_SOCK`): the key must load from `~/.ssh/config` (`IdentityFile`, `UseKeychain yes`),
  since it runs with `BatchMode`. Tailscale SSH may not forward Unix sockets; plain sshd over
  Tailscale does. Keep the socket paths under 104 bytes.
- rsync: macOS's own (openrsync) does. The copy gets what git tracks and what it doesn't ignore,
  never `.git`; what git ignores stays untouched on the mini (its `target/`, generated projects), so
  its builds stay incremental. That covers all of git's lists: `.gitignore` files,
  `.git/info/exclude` and your global excludes file. Not covered: ignored files inside a submodule
  or a separate clone in this checkout, which are still copied unless a `.gitignore` there names
  them.
  A file that matches an ignore pattern stays on the mini after you delete it here, even if git
  tracked it. If git can't list what it ignores, nothing is copied and the run stays on the laptop
  (with `--remote` it fails).
- For Xcode tests: the Xcode a project's `.xcode-version` names, and the simulator runtimes and
  device types its tests pin (snapshot suites). A run the mini can't do (a missing runtime) falls
  back to the laptop.
- Files git ignores but the build needs (`.env`, `Secrets.xcconfig`) aren't synced: put them on the
  mini once. Before 0.3.0 those ignored only through `.git/info/exclude` or the global excludes file
  were: such copies stay on the mini until you delete them.

Not synced either: `.git`. Builds that read git themselves (a Cargo `build.rs` calling `git`, an
Xcode run script running `git describe`) see no repo on the mini: give them `offload = false`,
and run an `exec` that reads git with `--local`.
Simulators on the mini start empty (laptop templates don't carry over), and a test run reuses the
simulator of the last one only on the same machine.

**Cleanup is automatic.** collie records each copy (`remote.json` in the state dir); within about 5
s of a worktree disappearing on the laptop (`wt remove`, `git worktree remove`), the mini deletes
its copy, its ended processes there (and the simulators they kept) and the Xcode DerivedData built
from it, unless something still runs there. It never deletes a mapped prefix itself, `/`, a home
dir, a git checkout or a dir without its `.collie-copy` marker.

# Configuration

Everything is detected; `collie.toml` (at or above where you run collie) only adds to it.

```toml
# Nothing of this project moves to the `[remote]` Mac on its own. Above every [table].
offload = false

# Override a detected target
[targets.api]
port = 3000

# A command you run often, as a target of its own
[tasks.lint]
cmd = "cargo clippy --all-targets -- -D warnings"

# Bring generated project files up to date before any build, when these paths changed
[prepare]
cmd = "tuist generate --no-open"
watch = ["Project.swift", "Projects/*/Project.swift", "Tuist", "Package.swift", "Package.resolved"]

# Named run settings: `collie run MyApp --profile german`, or a target's default
[profiles.german]
language = "de"
region = "de_DE"
location = "Berlin"       # a built-in city or "52.52,13.40"
appearance = "dark"       # or "light"
configuration = "Release"

[targets.MyApp]
profile = "german"
```

A directory in `watch` counts everything under it. `*` matches any run of characters within one path
segment, so `Projects/*/Project.swift` covers every module, new ones included; adding or removing a
match runs `cmd` again. It skips names that start with a dot, unless the segment does too (`.env*`).
`collie run` warns about an entry that matches nothing, on stderr and in the run's log, and goes on.

A `**` segment matches any number of directories, none included: `Projects/**/Project.swift` finds
`Projects/Project.swift`, `Projects/Cart/Project.swift` and `Projects/Features/Cart/Project.swift`.
It enters no directory whose name starts with a dot and follows no symlink. At the end it adds
nothing: `Projects/**` is the same as `Projects`. Each check walks every directory below the `**`,
build output and dependencies too, so `Projects/**/Project.swift` is cheaper than
`**/Project.swift`.

`offload` also goes in a `[targets.*]` or `[tasks.*]` table, for that one alone: a task moves only
with `offload = true` (see [Offloading to another Mac](offloading.md)).

Profiles are read from the `collie.toml` in the target's own directory. iOS applies them as the
app's launch arguments, `simctl` settings on the simulator and `xcodebuild -configuration`; a key a
run can't apply (a location on a physical iPhone, any key on a cargo or npm target) fails the run.

Machine-wide limits live in `~/.config/collie/config.toml`, read again every 5 seconds, so an edit
applies without restarting the daemon:

```toml
[builds]
max = 2           # most builds at once; default: cores / 4, at least 1
cpu = 70          # % of all cores the slot holders' processes may use before the cap drops
memory = 50       # % of RAM
machine_cpu = 85  # % of all cores everything on the machine may use before new builds wait
```

Over a threshold for 10 s lowers the cap by one (never below 1) and moves every build but one to
background priority (the oldest CI job keeps full speed, else the oldest build); 30 s under 80% of
both raises it again. `collie status --json` shows the cap, the queue and each process's CPU and
memory, summed over its whole process tree.

Load from anything else (Xcode, simulators, other apps) counts too, but only holds back new builds:
with all cores together over `machine_cpu` for 10 s, or macOS reporting memory pressure (warning or
critical) for 10 s, no build starts while another runs. With none running, one always starts. 30 s
under 80% of `machine_cpu` and without memory pressure ends it. `collie status` then says
`one at a time: the machine is short of CPU`. On Linux only the CPU half applies.

A port on this machine, for the Herdr desktop app, is off unless the same file has this
(see [Following changes](events.md)):

```toml
[desktop]
enabled = true
```

| Environment variable | Effect |
| --- | --- |
| `COLLIE_HOLDER` | Who you are to collie, when you want separate ownership within one session |
| `COLLIE_STATE_DIR` | Isolated state, socket and logs (default `~/.local/state/collie`) |
| `SIMCTL_CHILD_<NAME>` / `DEVICECTL_CHILD_<NAME>` | Passed to the iOS app as `<NAME>` |

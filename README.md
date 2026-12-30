# collie

**A project cockpit for a human and their coding agents.**

collie runs your project's processes — dev servers, binaries, iOS apps, builds, tests, lints —
inside one shared daemon. You and every agent working in the repo see the same running server, the
same logs and the same test results, instead of each starting a duplicate and fighting over ports,
simulators and devices.

```bash
collie targets
collie run web                                  # build, call dibs on a port, launch
collie wait --until port-open --timeout 60000 web
cursor=$(collie logs --mark web)
curl localhost:3000/health
collie logs --since "$cursor" --level warn      # only what happened since, only what matters
```

## Contents

- [Install](#install)
- [Quick start](#quick-start)
- [Logs without re-reading](docs/usage.md#logs-without-re-reading)
- [Waiting](docs/usage.md#waiting)
- [Tests](docs/usage.md#tests)
- [Pins](docs/usage.md#pins)
- [Updating](docs/usage.md#updating)
- [iOS](docs/ios.md)
- [Dibs](docs/dibs.md)
- [Who owns what](docs/dibs.md#who-owns-what)
- [Configuration](docs/configuration.md)
- [CI on the same machine](docs/ci.md)
- [Offloading to another Mac](docs/offloading.md)
- [herdr plugin](docs/herdr-plugin.md)
- [How it works](docs/how-it-works.md)
- [Following changes](docs/events.md)
- [Changelog](CHANGELOG.md)
- [Contributing and testing](CONTRIBUTING.md)
- [License](#license)

## Why

Put two agents and a human in one repo and you get three `npm run dev`s on three ports, a
`cargo build` stuck on a lock someone else holds, an agent `grep`-polling a log file in a `sleep`
loop, and a simulator that someone else's test run just erased.

collie is the shared layer underneath:

- **One process per target, owned by someone.** A second `run` fails with `held` and names the
  holder, so the agent uses the running server instead of starting another.
- **Dibs, not collisions.** Ports, simulators, physical devices and throwaway databases are leased
  to one holder and released when they're done (or after a 2h TTL).
- **Logs an agent can read cheaply.** Cursors (`--mark` / `--since`) return only what's new; levels
  are parsed from compiler, test-runner and app output, so `--level error` means something.
- **Wait, don't poll.** `collie wait --until built|launched|port-open|exited` blocks until the state
  is reached and fails fast if the process dies first.

## Features

- **Zero-config target detection** — Cargo workspaces (binaries, examples, `cargo test`), npm / pnpm
  / yarn / bun scripts, and Xcode schemes (apps, frameworks, test schemes).
- **`collie exec`** — run any one-off command as a logged, stoppable, shared process.
- **Tasks and prepare steps** in an optional `collie.toml` (e.g. `tuist generate` before a build,
  only when its inputs changed).
- **Test results** — per-test pass/fail for Cargo and Xcode, rerun just the failures with `--only`.
- **Problems** — build warnings, errors and `TODO`/`FIXME` for the worktree, or only what this
  branch added (`--new`).
- **iOS simulators** — a fresh simulator per holder, reused between runs, optionally
  [slimmed](https://github.com/MobAI-App/simslim) to half the memory, or cloned from a signed-in
  template.
- **Physical iPhones and iPads** — signed builds, install and launch, with a queue when someone else
  holds the device.
- **Throwaway Postgres and Redis** — one Docker container per dib, on a free port, deleted on
  release.
- **Build slots** — only so many builds, `exec` commands and test runs at once; fewer while the slot
  holders' processes use too much CPU or memory, with every build but one slowed to background
  priority (never below one), and one at a time while the whole machine is short of CPU or memory.
  CI jobs on the same machine join the queue, ahead of agents.
- **Offloading** — with no slot free, `exec` commands, tests and framework builds run on another Mac
  over SSH (see [Offloading to another Mac](docs/offloading.md)), mirrored locally.
- **History** — ended runs and their logs, kept 7 days; each target's latest run stays while its dir
  exists.
- **Updates without a restart** — `collie daemon update` moves the daemon to a new build and keeps
  running servers and apps (see [Updating](docs/usage.md#updating)).
- **A terminal UI** — a searchable list of targets, live runs with the dibs each holds, recent runs,
  build progress, tests, problems and live logs in one pane (`collie tui`), standalone or inside
  herdr.
- **Built for agents** — every command takes `--json` (streams are NDJSON), errors carry stable
  codes, and `collie skill` prints a usage guide for an agent's context, with topics it reads as
  needed.

## Install

Requires Rust (edition 2024). macOS for the iOS features; the rest also runs on Linux.

```sh
cargo install --git https://github.com/Clawiste/collie --locked collie
```

After an upgrade, `collie daemon update` moves the running daemon to the new build and keeps your
servers and apps running (see [Updating](docs/usage.md#updating)).

Optional extras:

| For | Install |
| --- | --- |
| iOS apps and tests | Xcode (`xcrun simctl`, `devicectl`) |
| Slim simulators | `brew install mobai-app/tap/simslim` |
| Postgres / Redis dibs | Docker Desktop |

### Teach your agent

```sh
mkdir -p ~/.claude/skills/collie
collie skill > ~/.claude/skills/collie/SKILL.md
```

`collie skill` prints the everyday agent guide (Markdown with skill front matter); point any other
agent harness at the same text. It tells the agent when to read a topic: `collie skill tests`,
`ios`, `databases` or `problems`.

## Quick start

```sh
cd your-project
collie targets                       # what can run here, and what each needs
collie run api                       # starts the daemon on first use
collie status                        # this worktree's processes, your dibs, the build slots
collie logs --follow api
collie stop api
```

One-off commands go through `exec` so they're shared and logged too:

```sh
collie exec --wait --name lint -- cargo clippy --all-targets -- -D warnings  # `lint: ok · 2m`
collie logs --level warn lint
```

### Status

`collie status` prints a line per process of the worktree you're in, then your dibs and the build
slots:

```text
api · running 12m · :3001 · held by w1:p2 (claude)
lint · exited (0) · ended 4m ago
dibs: #7 postgres :54320 · #9 port 3002 (+2 others: --all)
builds: 1/2 busy (test) · 1 queued
```

A process line adds what applies: its build slot (`slot 1/2`, `queued for a build slot (#1)`) or
the device it queues for, port, simulator or device, `@host` when it runs on the `[remote]`, build
progress, test totals, `quiet 12m` when a build or test has printed nothing for 5 minutes,
`build only`, and its holder when that isn't you. `--all` shows every worktree, each under its
path, and everyone's dibs; `--json` is the daemon's whole snapshot either way. While a
[`collie daemon update`](docs/usage.md#updating) waits, the last line says for what.

## License

MIT OR Apache-2.0, at your option: [LICENSE-MIT](LICENSE-MIT), [LICENSE-APACHE](LICENSE-APACHE).

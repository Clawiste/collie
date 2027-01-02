# Developing collie

collie is a Rust CLI, daemon and ratatui pane that runs, watches, builds and tests project processes
for a human and their coding agents, and hands out dibs on ports, simulators and devices. The
[README](README.md) says what it does, and [CONTRIBUTING.md](CONTRIBUTING.md) how to set up and test
it. How to *use* collie as an agent is `collie skill` (`src/skill.md`), a product doc: no
development rules go there.

## Scope and audience

These rules are for everyone who changes collie, human or agent. A section marked
*maintainer-only* is for a person with write access;
`gh repo view https://github.com/Clawiste/collie --json viewerPermission` says `WRITE`, `MAINTAIN`
or `ADMIN` for them. When it says anything else, or you can't tell, follow
[External contributors](#external-contributors).

## Project rules

- Do what was asked: no renames, reformatting, reorders or neighbouring fixes outside it. List
  those as suggestions instead.
- Check `git status` and `git diff` before editing and again before reporting. Someone else may be
  editing this checkout at the same time: leave their files alone and out of your report.
- No new type, trait, helper, module or layer unless the change can't be made without it; say why
  in one line. A helper with one caller is inlined, except when `clippy::too_many_lines` forces a
  long function apart, or it turns a rule into a pure fn that a unit test can reach.
- An agreed design (a flag name, a JSON shape, a call site) is built as agreed. When it turns out
  not to work, stop and say what blocked it before building something else.
- Say "fixed" or "verified" only for behaviour you observed: a test that failed before and passes
  now, a screen you read, a number you measured. Otherwise say `builds; unverified — check X`,
  and name what you couldn't observe.
- Say which checks ran, through which command, and their exit codes; say when the full suite has not
  run.

## Modules

| Part | Owns |
| --- | --- |
| `src/main.rs`, `src/cli/` | the clap definitions, the dispatch; each command's text output |
| `src/client.rs` | the daemon client: sends a request and waits for its answers |
| `src/daemon.rs`, `src/daemon/` | the per-user daemon on a Unix socket: every process, dib, simulator, pin, build slot and log, and offload to a remote Mac (`remote*.rs`) |
| `src/tui.rs`, `src/tui/` | the Collie pane |
| `src/eco.rs`, `src/eco/` | ecosystems (cargo, node, Xcode, `collie.toml` tasks), device platforms, the Xcode launch scripts |
| `src/builds.rs`, `src/logs.rs` | build slots and pressure; log records |
| `src/skill.md`, `src/skill/` | the agent guide that `collie skill [topic]` prints |
| `build.rs` | stamps the commit as `COLLIE_COMMIT` |
| `tests/cli.rs`, `tests/cli/` | end-to-end tests of the binary, through `tests/cli/harness.rs` |
| `tests/fixtures/` | fixture projects and captured tool output |
| `herdr-plugin.toml`, `scripts/open.sh`, `scripts/run-current.sh` | the [herdr plugin](docs/herdr-plugin.md) |

### Where code goes

- Modules are one level deep: `src/<area>.rs` holds the area's shared types, `mod` list and
  re-exports; `src/<area>/<topic>.rs` holds one responsibility. No `mod.rs`, no deeper nesting, no
  inline `mod foo { … }`, no "utils" file. New code that needs a home not listed here adds it here.
- Ecosystems: one per file in `src/eco/` (its `…Tool`/`…Device` beside it), registered in
  `ECOSYSTEMS`; line heuristics used by several go in `eco/classify.rs`, diagnostic parsing in
  `eco/diagnostics.rs`; device platforms one per file beside `eco/platform.rs`, registered in
  `PLATFORMS`.
- Daemon: a new socket method is one arm in `daemon/methods.rs` `call`, which parses `params` and
  calls a fn in its domain file (`dibs`, `run`, `sims`, `pins`, `problems`, `results`, `remote`, …);
  `Proc`/`State`/`Daemon` and their fields stay in `src/daemon.rs`.
- TUI: a view (a tab, a pane) is one file in `src/tui/` holding its `draw_*` and the `impl App`
  methods that build its rows; key and mouse handling stay in `tui/input.rs`, `act` and its
  sub-dispatchers in `tui/act.rs`; `App`'s fields stay in `src/tui.rs`. The running list is two
  files: `tui/running.rs` builds its rows, `tui/sidebar.rs` draws them.
  The pop-up list (targets, runtimes, devices) is `tui/picker.rs`: its drawing, rows and, unlike a
  view, keys. `tui/loads.rs` asks the daemon for logs, results and the history in the background and
  takes the answers; `tui/sends.rs` sends what a key asks the daemon to do and takes those answers;
  what the other events and a new status change is in `tui/state.rs`.
- CLI: `src/main.rs` keeps `main`, the clap definitions and the dispatch; each `cmd_*` and its text
  output go in `src/cli/<topic>.rs`, shared output (`print`) in `src/cli.rs`. What talks to the
  daemon is `src/client.rs`.
- Visibility: `pub(super)` within an area; what other areas use is `pub(crate)` and re-exported from
  the area root, so callers write `crate::eco::Sim`, not `crate::eco::platform::Sim`.

### Splitting a file

- A file nearing ~1000 lines is split by responsibility, along an existing seam, in its own
  move-only commit before the feature lands. That commit updates the bullets above.
- Moved bodies stay byte-identical. Only these may change: `use`, `mod` and `#[path]` lines,
  visibility, the `impl` block wrapping moved methods, `include_str!` paths, and rustfmt's reflow of
  those. A rename or a "small fix" is its own commit. Check it with
  `git diff --color-moved=dimmed-zebra`.
- Tests move with the code they test. A helper used by several files stays in the shared file. Why:
  moving `place` out of `eco/classify.rs` created an import cycle.

### Daemon

- `daemon.lock()` is a std `Mutex`. Take it, change `State`, drop the guard, then call
  `daemon.changed()` once. Why: `changed` locks again to build the snapshot it broadcasts, so calling
  it, or anything else that locks, with the guard held deadlocks.
- Never hold the std guard across an `.await`. A lock that must span awaits is a separate
  `AsyncMutex`, such as `TEMPLATES` in `daemon/sim_templates.rs`; one that doesn't await stays std
  (`SIMS` in `daemon/sims.rs`).
- Race-prone hand-offs: leave the queue under the lock, then drain the channel once more (`acquire`
  in `daemon/dibs.rs`). Why: without the drain, a port handed over just as a `--wait` dib timed out
  stayed held by nobody for its 2 h TTL.
- A helper split off for `too_many_lines` still takes and drops the lock where the original did, and
  keeps its sends, writes and spawns in the original order.
- Shutdown is `rt.shutdown_background()`, with the `daemon.lock` file leaked until the process
  exits, so a new daemon can't start while a `spawn_blocking` closure may still write the state dir
  (`daemon/serve.rs`). Don't "fix" either into a graceful join. An update is the exception: it waits
  up to 5 s for blocking work, because its exec would cut that off.
- An update replaces the daemon by another build in the same process. `daemon/update.rs` waits until
  nothing is in the way (`blocks`) and holds new runs meanwhile (`holds_runs`);
  `daemon/update_swap.rs` tries the new build out, writes the handover and execs.
  Work that a new build can't pick up joins `blocks`; a new method that starts a process
  joins `can_be_held`; one called from a run the update waits for isn't held (`awaits_run`). New work
  that waits says how it resumes: the params to change go into `moving`. `serve`
  resumes from the handover, also when the exec failed. `daemon/handover.rs` is what one build gives
  the next: its shape, its format number, and the descriptors in it.
- A process the daemon starts that may run long, or leave one behind that does, is started through
  `inherit_stdio_only` (`daemon/exec.rs`). Why: macOS can't open a socket or pipe and keep it from
  children in one call, so a child started in between kept a client's connection or another run's
  output open until it ended.
- Daemon-side logging is `elog!`, which stamps the line into `daemon.log`. Not inside the panic
  hook: see the comment in `daemon/serve.rs`.
- The daemon answers JSON; the CLI formats it.
- Offloading: `daemon/remote.rs` decides what may go to the `[remote]` Mac and forwards it,
  `remote_copy.rs` syncs the worktree with rsync and finds the files a run changed in the copy,
  `remote_mirror.rs` mirrors the remote process here,
  and `remote_watch.rs` watches the remote's slots and moves queued work to it.

### The pane

- No redraw and no rebuild per frame. Draw when an event, a key or the daemon changed something;
  rebuild derived rows (filtered logs, trees, badges) when their input changes, not in `draw_*`.
- A change to the event loop, the draw path or row building comes with a CPU measurement of the pane
  before and after, idle and under a busy log.
- Every key and mouse action is a row of `KEYS` in `tui/input.rs`, which is the help screen (`?`). A
  key added, removed or changed updates `KEYS` in the same change.
- `key` in `tui/input.rs` routes a key to an open overlay first (list, metadata, help, text input,
  prompt), then to the global keys, then down the focused block's chain from `key_focused`. A new
  block or tab joins that routing: reachable by `tab`/`shift-tab`, and by number or letter like its
  siblings (`3` for the recent runs, `4` for the next dib, `2`, `t` and `p` for the container's
  tabs).

### Ecosystems and devices

- Add or change an ecosystem by the checklist in the `Ecosystem` doc comment in `src/eco.rs`.
- `check_args` refuses run args the run phase would drop, with `bad_request`. Example: an Xcode app
  target refuses args, because its run phase is collie's launch script.
- Simulators are per dib: each run or `exec --sim` leases a fresh one (`daemon/sim_devices.rs`),
  cloned from the target's saved template when it has one of the same kind
  (`daemon/sim_templates.rs`); a rerun keeps its simulator (`daemon/run_leases.rs`); the stored
  choice is `sims.json` (`daemon/sims.rs`). Read those files before changing how one is picked,
  created or kept.
- `src/eco/xcode_launch.sh` and `xcode_launch_device.sh` are compiled into the binary and run as the
  app's run phase. They are POSIX `sh`.

## Checks

Once per clone, `mise trust && mise install` gets the tools pinned in `.mise.toml`, and
`git config core.hooksPath .githooks` sets up the pre-commit hook; `rust-toolchain.toml` pins Rust.
`scripts/checks.sh` holds the checks, `collie.toml` declares them as collie tasks, and CI runs them
on macOS and Linux with `cargo test --locked`:

| Task | With collie | Without |
| --- | --- | --- |
| Format check | `collie run fmt --wait` | `scripts/checks.sh fmt` |
| Apply formatting | `collie run format --wait` | `scripts/checks.sh format` |
| All linters | `collie run lint --wait` | `scripts/checks.sh lint` |
| Debug build | `collie exec --name build --local --wait -- cargo build --locked` | `cargo build --locked` |
| One test | `collie exec --name t --local --wait -- cargo test --locked <filter>` | `cargo test --locked <filter>` |
| Full suite | `collie exec --name suite --local --wait -- cargo test --locked --no-fail-fast` | `cargo test --locked --no-fail-fast` |

- When collie is installed, build, run and test through it, so others see the run and it takes a
  build slot. `--wait` exits 0 ok, 1 failed, 124 still running (run the `continue:` line it prints).
  Read a failure with `collie logs <name> --level error`.
- Look at `collie status` first and give every `exec` a name of your own: agents of one session
  share one holder, so a second `collie run lint` restarts a teammate's run instead of failing. When
  one is running, `collie wait` for it. `collie wait` exits 0 for any end; the process's own exit is
  the `code:` line it prints.
- `--local` keeps a build on this machine: an offloaded run mirrors logs and exit back, not
  `target/`.
- `fmt` and `lint` are clean before a change counts as done, and the full suite passes before every
  commit. The hook runs `fmt` and `lint` on the working tree; never skip it with `--no-verify`.
- A new shell script goes into `shells` in `scripts/checks.sh`, a new Markdown file into `globs` in
  `.markdownlint-cli2.jsonc`.
- A real word goes into `cspell.json`, sorted, when cspell rejects it, and into `_typos.toml`,
  with a comment, when typos does. Fix a misspelling instead.

### Lints

- Never suppress a lint in code: no `#[allow]` or `#[expect]`. Never raise a threshold; they only go
  down. An exception goes in `Cargo.toml` `[lints]` with a reason, and only with a maintainer's yes.
  A new lint that contradicts none already on gets denied.
- The exceptions today: `redundant_pub_crate` contradicts rustc's `unreachable_pub`; `syn` may be
  duplicated (`clippy.toml`, `deny.toml`) until crossterm's and ratatui-core's macros leave syn 2.
  `float_arithmetic` is deliberately not enabled: `builds.rs` works in fractional percentages.
- A function past 100 lines hands one coherent block, not an arbitrary cut, to a helper beside it
  named for it.

What the less obvious lints want:

| Lint | Write | Not |
| --- | --- | --- |
| `non_ascii_literal` | `"\u{b7}"`, also inside `format!`; the separator is `tui::SEP` | `"·"` |
| `min_ident_chars` | `lease`, `line`, `err` | `l`, `x`, `e` |
| `shadow_reuse`, `shadow_same`, `shadow_unrelated` | `let trimmed = line.trim();` | `let line = line.trim();` |
| `absolute_paths` | `use std::fs;` then `fs::write(…)` | `std::fs::write(…)` |
| `unused_trait_names` | `use std::io::Write as _;` | `use std::io::Write;` |
| `arithmetic_side_effects` | `a.saturating_sub(b)`, `checked_add` | `a - b` |
| `integer_division` | `n.div_euclid(4)` | `n / 4` |
| `as_conversions` | `u32::try_from(n)`, `u64::from(n)` | `n as u32` |
| `indexing_slicing` | `list.get(i)` | `list[i]` |
| `wildcard_enum_match_arm` | every variant named | `_ =>` on an enum |
| `str_to_string` | `.to_owned()`, `.into()` | `"x".to_string()` |
| `uninlined_format_args` | `format!("{id}.log")` | `format!("{}.log", id)` |
| `undocumented_unsafe_blocks` | `// SAFETY:` above each `unsafe` block | a bare `unsafe {}` |
| `struct_excessive_bools` | a small enum | a struct's 4th `bool` |
| `unused_results` | `drop(x)` for a value with a destructor, else `_ = expr;` | `let _ = …`, `let _: T = …` |
| `doc_paragraphs_missing_punctuation` | a doc paragraph that ends with punctuation | one that doesn't |

- Paths are at most two segments: functions keep their module (`fs::write`, `env::var`), and
  `io::`/`fmt::` items keep theirs (`io::Result`). tokio's `Command` and `Mutex` are always
  `AsyncCommand` and `AsyncMutex`; a bare `Command` or `Mutex` is std's.
- JSON (the `At` trait in `src/daemon.rs`): write with `*value.at_mut("k") = …`, never
  `value["k"] = …`, which panics on a non-object. `.at(i)` reads without panicking.
- Outside tests, no `unwrap`, `expect`, `panic!`, `todo!` or `unreachable!`: return an error or
  handle the case. Tests may `unwrap`, `expect`, `panic!` and index; every other lint holds there.
- After a rename, grep the old name across `src/` and `tests/`: rust-analyzer misses names inside
  `json!` and some test struct literals. Read every closure the rename touched. Why: one rename
  produced `find(|lease| lease.id == lease.id)`, which compiles and is always true.
- Comment only a non-obvious why, such as code that looks redundant and isn't. A comment naming a
  tool's quirk names the tool and the version it was seen on. `// ponytail:` marks a known
  limitation and what would change it.

## Tests

A behaviour change comes with a test of it that fails without the change.
[CONTRIBUTING.md](CONTRIBUTING.md) lists the layers and how to run them.

- Unit tests live in `#[cfg(test)] mod tests` of the file they test, helpers shared across files in
  `<area>/testkit.rs`. Logic that otherwise needs a daemon, a terminal or a device gets a pure fn
  and a unit test (`holder_from` in `src/client.rs`). `src/tui/recent_tests.rs` tests "recent" across
  the pane's files, with keys, clicks and drawn rows; `src/tui/loads_tests.rs` tests what it loads
  in the background, with the daemon's answers as events.
- CLI tests are `tests/cli/<topic>.rs`, declared from `tests/cli.rs` with `#[path]`. They drive the
  built binary through `Daemon` in `tests/cli/harness.rs`: each has its own state dir under
  `CARGO_TARGET_TMPDIR`, no herdr, and a lock so one runs at a time; it stops on drop.
- Tool output is tested from captures in `tests/fixtures/`, kept byte-exact to what the tool
  printed, never from hand-written lines; `classify` through `classified` in `eco/testkit.rs`.
- Name a test for the behaviour, as a sentence, with no `test_` prefix. Give an `assert!` a message
  that says what should hold.
- Fail, don't skip, when an external tool is missing, and name the tool:
  `.expect("this test needs lsof")`. CI installs what the tests need, and
  [CONTRIBUTING.md](CONTRIBUTING.md) lists it.
- Timing-based tests get wide margins, since a loaded machine stretches every delay. Poll for a
  condition with a deadline: `until` in the harness, or its `PATIENCE` (2 min) as the limit of a
  read; never a fixed `sleep` followed by an assertion. A stand-in process that must outlive such a
  wait sleeps for 600 s.
- No test depends on the user's state dir, herdr or a real simulator or device. A unit test that
  would send the daemon a request panics (`no_daemon_in_tests` in `src/client.rs`); a new thread that
  sends one calls it before spawning.

### Screens

- `src/tui/screens.rs` draws every screen of the pane at a wide and a narrow size and compares it
  with `src/tui/snapshots/`; those of the running list are in `src/tui/running_screens.rs`, those
  of loads in `src/tui/loads_tests.rs`, those of the bottom line in `src/tui/bottom_screens.rs`. A
  new screen or state gets a `check` there. The snapshots hold text and layout, not colours.
- A changed screen fails the test and shows the difference. Write the new snapshots with
  `INSTA_UPDATE=always cargo test --locked --bin collie tui`, then read
  `git diff src/tui/snapshots/` line by line, as you would code; with
  [cargo-insta](https://insta.rs) installed, `cargo insta review` shows them one by one. Delete the
  `.snap` files of a removed screen by hand. CI never writes one: there a missing or changed
  snapshot fails.
- `tests/cli/tui.rs` runs the pane in a real pseudo-terminal against a scratch daemon, reads what the
  terminal shows, presses keys and quits; `tests/cli/tui_sends.rs` does so for what its keys send.
- Panic terminal restore, real herdr panes and mouse input in a real terminal are covered by
  neither: say so instead of "verified".

### Trying a dev build

Run the debug binary against a scratch daemon of its own, never the one you work with. Give every
command the whole environment when your shell doesn't keep exports between calls:

```sh
env -u HERDR_PANE_ID COLLIE_STATE_DIR="$PWD/.tmp/state" \
  HERDR_SOCKET_PATH="$PWD/.tmp/no-herdr.sock" COLLIE_HOLDER=probe target/debug/collie status
# … the same prefix for every command that tries the change, then:
env -u HERDR_PANE_ID COLLIE_STATE_DIR="$PWD/.tmp/state" \
  HERDR_SOCKET_PATH="$PWD/.tmp/no-herdr.sock" COLLIE_HOLDER=probe target/debug/collie daemon stop
rm -rf .tmp/state
```

- `.tmp/` is the scratch dir: git and the checks ignore it. Delete it when done.
- To see the pane, run `target/debug/collie tui` with the same prefix, at a narrow and a wide size,
  and read the screen before saying how it looks.
- Performance claims come with a measurement before and after: CPU with `ps -o pcpu= -p <pid>`
  sampled over 10 s, hot stacks on macOS with `sample <pid> 5`.
- A Unix socket path has a limit of 104 bytes on macOS. In a deep checkout, use a short
  `COLLIE_STATE_DIR` under `/tmp`. When CLI tests fail there with "path must be shorter than
  SUN_LEN", build through a short link and remove it afterwards:

```sh
ln -sfn "$PWD/target" "/tmp/cl-$(printf %s "$PWD" | shasum | cut -c1-8)" && touch tests/cli.rs
collie exec --name suite --local --wait -- \
  env CARGO_TARGET_DIR="/tmp/cl-$(printf %s "$PWD" | shasum | cut -c1-8)" \
  cargo test --locked --no-fail-fast
rm "/tmp/cl-$(printf %s "$PWD" | shasum | cut -c1-8)"
```

## Contracts

Agents script against collie, so what follows changes only on purpose, with its docs and tests in
the same change.

### CLI

- Verbs, flags, help text, JSON keys and exit codes are the contract. A clap flag name, a `json!`
  key or a serde field name is wire, not internals: never change one because a Rust name changed.
- Every verb takes `--json`; streams print NDJSON. Check both outputs, plain and `--json`.
- Errors go to stderr: `error: <message>`, or `{"error": {"code", "message"}}` with `--json`, and
  exit 1. `run`/`exec --wait` exits 124 when the process still runs, or an update still holds it, at
  the deadline. No other exit code for a new failure: use a coded error.
- A clap field's `///` doc comment is its `--help` text, which agents read first. Keep it accurate
  and say what a default is.
- The holder comes from `holder_from` in `src/client.rs`: `HERDR_PANE_ID`, then `COLLIE_HOLDER`, then
  `CLAUDE_CODE_SESSION_ID` (as `claude:<id>`), then `host:<ppid>`.
- When the daemon is an older build than the client, the CLI warns once per holder per daemon build
  (`STALE` in `src/client.rs`).

### Socket protocol

- The socket is `collie.sock` in the state dir (`COLLIE_STATE_DIR`, else `~/.local/state/collie`). A
  request is one NDJSON line, `{"id", "method", "params"}`, to which the CLI's `send_with` adds
  `cwd` and `holder`, and `within`, the `COLLIE_RUN` it was called from, to `daemon.update` and to
  what an update can hold; the answer carries `result` or `error: {code, message}`. `subscribe`
  streams `{"event": …}` lines, and `daemon.update` a `waiting` one each time what it waits for
  changes, then `swapping`. A held run whose client closes its writing side, as `--wait` does at its
  deadline, is answered with `timeout` and never starts.
- A request refused because the daemon moves to another build gets `resend` beside its `error`: the
  params to change before sending it again, `{}` for none. A `timeout_ms` in it is what is left of
  a waiting limit, less the time until it is sent again. Only `resend` permits sending a request
  again; after a connection that just ended, the request may have run. A `subscribe` that was read
  gets none.
- When an update closes the daemon, each connection from which it has read no request yet gets that
  refusal with `id: null` and `resend: {}`, and nothing is read from it any more (`conn` in
  `daemon/methods.rs`). `send_with` looks for it also when sending fails, and subtracts the time of
  the move from a waiting limit itself.
- An update waits until an answer is sent, but not while its client takes nothing of it for 5 s
  (`tell` in `daemon/methods.rs`). What the socket can't keep is then lost, so a last line without
  its `\n` was cut: `send_with` reports that and never uses the line.
- No request waits forever on a daemon that hangs (`next_line` in `src/client.rs`). After 10 s
  without a line the client asks `status` on a second connection, and any line back starts the count
  again; after 30 s without one on either, connecting and sending included, it fails with
  `unavailable`. The request may still run later, so no text may say that it didn't. The pane loads
  logs, results and the history in the background (`load_logs` and `ask` in `tui/loads.rs`), and
  asks again with the next status for what failed with `unavailable` or without a code. What its keys
  ask for is sent in the background too, each once the one before it is answered, has had no answer
  for 30 s, or is sent when that is a run (`in_turn` in `tui/sends.rs`), and never asked again. None
  of it starts a daemon; only opening the pane does. What is pressed while the daemon is gone acts
  on what the last status showed (`last_status` in `tui/state.rs`). A daemon started after a real
  stop gives out the numbers of dibs again only when `next-dib.json` is lost or damaged, and an
  update keeps the pid: a release or renew that waited, or was pressed while the daemon is gone, is
  sent only to a daemon with the pid of the last status, and a selected dib stays selected only
  then. Those that an update refuses are sent again in the same order.
  Quitting waits at most 6 s for what isn't sent yet, or has to be sent again after a `resend`
  (`on_sent` of `send_with`), and then says so (`lost_by_quitting`); what just went out gets 1 s for
  that `resend`. A refused connection counts as silence while `daemon.lock` is held: macOS refuses
  more than 128 waiting ones. Linux lets `connect` wait for a place, so `connect_within` limits that.
- `events` (`daemon/feed.rs`) answers what changed since a cursor. `daemon/desktop.rs` sends the same
  messages, and takes the same requests except `daemon.stop`, `daemon.update` and the streaming
  ones, over a TCP port on 127.0.0.1, off by default. The messages are described in
  [Following changes](docs/events.md); a changed or removed key raises `PROTOCOL` in
  `daemon/feed.rs`, an added one doesn't. Why: the desktop app's mod is released on its own and
  compares that number.
- An error a caller must tell apart is `coded("<code>", msg)`, not `anyhow!`. Reuse a code before
  adding one; list them with `grep -rho 'coded("[a-z_]*"' src | sort | uniq -c`.
- A remote takes work only from a daemon at the same commit (`COLLIE_COMMIT`; a dirty build still
  carries its `HEAD`). Its processes are held by `<holder>@<host>`.

### Saved state

- The CLI, the daemon, wire JSON and saved state change together, with no compatibility for older
  collie versions: no aliases, old formats or old-daemon fallbacks, and no `#[serde(default)]` added
  only for files written by an older build. Picking up a new daemon is the user's
  `collie daemon update`. That handover is the one place where two builds meet: the old build writes
  it, the new build reads it. It starts with a format number, and a build reads only its own number,
  so an update across a changed format is refused and the user restarts instead. Raise the number
  with any change to its shape, except an added `Option` that both builds can do without: that keeps
  it, with a test that a handover without it still loads. It gets no aliases, defaults or readers for
  older formats either.
- Saved state lives in the state dir: `leases.json`, `next-dib.json`, `devices.json`, `sims.json`,
  `pins.json`, `history.jsonl`, `prepared.json`, `stale-warned.json`, `desktop.json`, the pane's
  `tui.json`, and on a remote `copies/`, a private git index per copy.
  Change a shape there and in its readers in the same commit.
- Two such reads predate this rule: `Sim.slim` and `Sim.platform` in `eco/platform.rs`.
  `platform`'s default also serves its current `skip_serializing_if = "is_ios"`, so it isn't purely
  back-compat. Don't add more.

### `collie.toml`

[Configuration](docs/configuration.md) is its manual. A key added or changed there, in `[remote]`
or in the machine-wide config is documented on that page or in
[Offloading](docs/offloading.md) in the same change.

### Platforms

collie runs on macOS and Linux. macOS-only syscalls sit behind `cfg(target_os = "macos")`; the Xcode
and iOS paths refuse elsewhere at runtime with `no_xcode` when `xcrun` fails. Real simulators,
devices, signing, `ssh` and `rsync` aren't covered by the test suite: test the parsing and the
decisions on fixtures, and report the rest as unverified. `tests/cli/remote.rs` pairs two local
daemons, which covers the logic of offloading, not a second Mac.

## Safety

- The daemon you work with runs other people's processes. Never run `collie daemon stop` or
  `collie daemon update` on it unless its owner asks: the first stops every process, for every
  holder, and the second holds everyone's new runs and moves it to your build.
- When your installed collie or the herdr plugin runs from a checkout's `target/release/collie`,
  `cargo build --release` there replaces the binary under the running daemon and pane. Build debug
  unless the owner asks.
- Never `--take` or stop a process someone else holds. Queue for a build slot or a dib instead.
- `collie.toml` holds shell commands, and `[prepare]` runs before any build. Read an unfamiliar
  repo's file before you run a target there. Never make detecting or listing targets run one.
- Offloading copies the worktree over `ssh` and deletes copies on the other Mac. Keep the guards in
  `daemon/remote_copy.rs`: never sync over or delete a mapped prefix, `/`, a home dir, a git checkout
  or a dir without its `.collie-copy` marker. Point a test at a real `[remote]` only when its owner
  asks.
- Pass values to a shell as arguments (`sh -c '… "$1"' sh "$value"`), not by joining strings.
- Pin each GitHub action to a commit, with its version in a comment. Keep
  `permissions: contents: read`.

## Docs

Each doc has one reader; write for that reader and don't copy text between them.

| File | Reader | Holds |
| --- | --- | --- |
| `README.md` | people deciding on and installing collie | what and why, features, install, quick start |
| `docs/*.md` | people using collie | the manual, one topic a page |
| `CHANGELOG.md` | people upgrading | what each release changed for them |
| `CONTRIBUTING.md` | people changing collie | setup, test layers, sending a change |
| `src/skill.md` | agents using collie (`collie skill`) | everyday use, and when to read a topic |
| `src/skill/<topic>.md` | the same agents (`collie skill <topic>`) | tests, iOS, databases, problems |
| `KEYS` in `tui/input.rs` | people in the pane (`?`) | every key and mouse action |
| `--help` (clap `///` docs) | everyone, agents first | each verb and flag |
| `AGENTS.md` | whoever changes collie | how to work on this repo |

- A behaviour change updates every doc that describes it in the same change, not a follow-up. A new
  flag, error code, JSON key, target kind or default lands in `--help` and `src/skill.md`, and in
  `docs/` when it changes what a person configures or sees (the README for install and features).
- Each change a user can see gets an entry in `CHANGELOG.md`, in the same change, under the topmost
  heading, `## <next version> — Unreleased`. Add that heading if it is missing.
- `src/skill.md` loads whole every time an agent uses collie, so what only some tasks need goes in a
  topic. Read the paragraphs around the one you change: one stale sentence sends agents wrong.
- markdownlint's defaults apply, with lines of at most 100 characters (tables exempt): no inline
  HTML, unique headings, a language on every code fence.

## Branches, commits and pull requests

- Commit, push, open a pull request, merge, tag or release only when the person you work for asks
  for that step, each time.
- Work on a branch named `type/short-description`, in kebab case, with the same types as commits:
  `feat/machine-load-slots`, `fix/stale-port`, `docs/offloading`.
- [Conventional Commits](https://www.conventionalcommits.org): `type(scope): summary`, with the types
  `feat`, `fix`, `refactor`, `chore`, `docs` and `test`. The scope is the area or feature (`tui`,
  `dibs`, `remote`, `builds`, `lint`, `deps`); leave it out when the change spans areas.
- The summary is lowercase, has no trailing period, and says what changed for the user or the code.
  The body says why, as `-` bullets wrapped at about 72 columns; a one-line paragraph is fine for a
  small change. Name what didn't change when a reader would wonder. A move-only split says so and
  lists what went where.
- One concern per commit: a split, a lint sweep or a rename is not mixed into a feature.
- Pushed history is append-only: fixes go on as new commits; no amend, rebase, squash or force-push
  of a pushed branch unless the person you work for asks.
- A pull request goes against `main`. Its title follows the commit style and its body fills in
  [the template](.github/pull_request_template.md). Name each changed [contract](#contracts) under
  "User-facing changes". It waits for green CI.

```text
fix(dibs): keep a port handed over as a --wait times out

- a --wait dib that timed out just as a port freed up was handed that
  port anyway, which stayed held for nobody for the 2 h TTL; the waiter
  now leaves the queue under the lock first, then takes any lease that
  arrived meanwhile
```

## Releases (maintainer-only)

Prepare on a branch, then stop and ask before each step that others can see.

1. Pick the version. Before 1.0, a change to a [contract](#contracts) or a new feature raises the
   minor number, a fix the patch number. Set it in `Cargo.toml` and `herdr-plugin.toml`, and run
   `cargo check` so `Cargo.lock` follows.
2. In `CHANGELOG.md`, replace `Unreleased` in the heading with the date: `## 0.2.0 — 2027-01-15`.
   Check that the entry covers every user-visible change since the last tag.
3. Run `fmt`, `lint` and the full suite. **Stop here: show the changelog entry and wait for the
   go.**
4. Commit as `chore(release): v<version>` and get the branch onto `main` through a pull request.
   Wait until CI is green on that commit of `main`.
5. Tag that commit and push the tag: `git tag -a v<version> -m "collie <version>"`.
6. Make the GitHub release "collie `<version>`" from the tag, with the changelog entry as its notes.

Never move or reuse a published tag. Fix a bad release with a new patch release.

## External contributors

- Work in a fork, and leave the version and the release date alone.
- Ask in an issue before changing a [contract](#contracts) or a [safety](#safety) rule.
- Say in the pull request which checks and tests you ran, and which you couldn't.

## Upkeep

- When a command, module, contract or release step changes, update the README, `docs/` or
  `CONTRIBUTING.md` first, then this file, in the same change. A stale rule is worse than none: if
  the code and a rule disagree, say so.
- When a correction reveals a project convention, add it to its section here in the same change, with
  a "Why:" when it came from a failure.
- Each fact has one home; link to it. Check every path, symbol and command against the repo before
  writing it. Keep to what is specific to collie. `CLAUDE.md` only includes this file.

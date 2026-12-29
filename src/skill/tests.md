# Tests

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

## Build progress

While a process builds (an `exec` of `cargo` or `xcodebuild` too), and only then, `status --json`,
`run --json` and `wait` show `"progress": {"done", "total", "unit", "estimated", "targets"}`, absent
otherwise. Cargo counts `crates` of a `total` it reports (`estimated: false`). Xcode counts `steps`,
with `"targets": {"started", "total"}`. Its `total` is the step count of the last successful build
of the same target in the same dir (`steps` in `history`), so `estimated: true`, or null when there
is none. The progress lines themselves stay out of `logs`.

## Test results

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

## Xcode tests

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
  device is one at a time: a run on a busy one queues (see "Physical devices" in
  `collie skill ios`).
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

## Commands on a simulator or device of their own

A command that needs a destination (`xcodebuild test`, `tuist test`, a script) leases one with
`collie exec`, or `collie run <task>`. Don't share a named simulator, and don't gate on
`pgrep xcodebuild`: each `--sim` run gets a fresh `collie <id>` simulator, booted before the
command. `{udid}` in the command becomes its UDID, and `$COLLIE_UDID` holds it for scripts and task
lines. `$COLLIE_RUN` is the run's own id, in every command collie runs. Pass it on when a script
clears the environment: a `collie` command in there needs it to go on while an update waits.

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

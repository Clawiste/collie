# Ecosystems, Platforms and iOS

> **Primary directive:** an ecosystem teaches collie one kind of project (cargo, node, Xcode,
> `collie.toml` tasks) through the `Ecosystem` trait. Add or change one by the steps in that
> trait's doc comment, with a fixture project and a test.

## Ecosystems

- Where ecosystem and platform code goes is in `structure.md`. The daemon finds a target's
  ecosystem by `id` in `ECOSYSTEMS`.
- Follow the checklist in the `Ecosystem` doc comment in `src/eco.rs`.
- Classifying output is tested on captured tool output (`tests/fixtures/*.txt`) through
  `classified` in `eco/testkit.rs`, not on hand-written lines.
- `check_args` refuses run args the run phase would drop, with `bad_request`. Example: an Xcode app
  target refuses args, because its run phase is collie's launch script.

## Platforms and devices

- A device platform registers in `PLATFORMS`. `Sim` and `Physical` (in `eco/platform.rs`) are the
  leased devices.
- Simulators are per dib: each run or `exec --sim` leases a fresh `collie <lease id>` simulator
  (`daemon/sim_devices.rs`), cloned from the target's saved template when it has one of the same
  kind (`daemon/sim_templates.rs`), and slimmed by simslim when asked. A rerun keeps its simulator
  (`daemon/run_leases.rs`). The stored choice per repo and target is `sims.json` (`daemon/sims.rs`).
- Read those files before changing how a simulator is picked, created or kept; the user-facing
  rules are in `src/skill/ios.md` (iOS apps, slim simulators, templates, physical devices).

## Xcode launch scripts

- `src/eco/xcode_launch.sh` and `xcode_launch_device.sh` are `include_str!`'d into the binary
  (`eco/xcode_launch.rs`) and run as the app's run phase. They are POSIX `sh`; shell checks are in
  `building.md`.

## Verifying

- Real simulators, physical devices, signing and `devicectl` can't be exercised in a sandbox or by
  the test suite. Test the parsing and the decisions on fixtures (`simctl-runtimes.json`,
  `devicectl-devices.json`, `xcodebuild-test-*.txt`), then report the device path as
  `builds; unverified on a simulator/device — check X`, naming X.

## Quality Gates

- A new ecosystem went through the whole `Ecosystem` checklist, with `classify` tested on captured
  output.
- A device change names, in the report, what wasn't run on a real simulator or device.

## Anti-Patterns

- Passing app args through `run_args`: an Xcode app's run phase drops them, so `check_args`
  refuses them.
- Claiming a simulator or device flow works from a green test run alone.

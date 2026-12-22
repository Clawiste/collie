# iOS apps (Xcode schemes)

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

## Profiles on iOS

What each key of the run's profile (see "Profiles" in `collie skill`) does for an Xcode scheme:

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

## Driving the app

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

## Slim simulators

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

## Simulator templates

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

## Physical devices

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

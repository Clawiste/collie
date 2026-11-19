use super::classify::{
    crash_line, failed_banner, heuristic, plain, round_u64, swift_continues, test_failed,
    waits_for_lock, xctest_outcome,
};
use super::{
    Ctx, Ecosystem, Ios, Level, Platform, Progress, Resource, Source, Target, Targets, Task,
    only_refused,
};
use crate::logs::Record;
use anyhow::{Context as _, Result, bail, ensure};
use serde_json::{Value, json};
use std::borrow::Cow;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;

/// A task or exec that runs xcodebuild or tuist (`runs_xcode`): a `Task` whose output is read by
/// Xcode's build rules. Its own type because `classify` has no target, and an Xcode app's run phase
/// needs other rules.
pub(crate) struct XcodeTool;

impl Ecosystem for XcodeTool {
    fn id(&self) -> &'static str {
        Task.id()
    }

    fn detect(&self, dir: &Path) -> Result<Vec<Target>> {
        Task.detect(dir)
    }

    fn needs(&self, t: &Target) -> Vec<Resource> {
        Task.needs(t)
    }

    fn build(&self, t: &Target, ctx: &Ctx) -> Option<Command> {
        Task.build(t, ctx)
    }

    fn run(&self, t: &Target, ctx: &Ctx) -> Command {
        Task.run(t, ctx)
    }

    fn classify(&self, _: Source, line: &str) -> (Level, String) {
        (xcode_level(line), line.into())
    }

    /// Task's, not just Xcode's: the script may run `cargo test` beside xcodebuild.
    fn outcome(&self, line: &str) -> Option<&'static str> {
        Task.outcome(line)
    }

    fn progress<'a>(&self, line: &'a str, p: &mut Option<Progress>) -> Option<Cow<'a, str>> {
        xcode_progress(line, p)
    }

    fn continues(&self, open: &str, line: &str) -> bool {
        Task.continues(open, line)
    }

    fn platform(&self) -> Option<&'static dyn Platform> {
        Some(&Ios)
    }
}

/// Boots the device, streams the app's unified log, installs and launches it, and runs until the
/// app exits. Args: udid, app path, bundle id, executable name, `1` to open the device in
/// `DeviceHub`. That goes through `DeviceHub`'s (undocumented) `devices:` URL (a simulator's
/// `CoreDevice` id is its UDID): `DeviceHub` ignores a `-CurrentDeviceUDID` argument. The app's
/// stdout/stderr go to files that are followed only after simctl's `<bundle id>: <pid>` line is
/// printed, so no app output can come before that line. The pid is a host process, so `kill -0`
/// sees it exit. The files live under ~/Library because the simulator maps `/tmp` and
/// `/var/folders` (`$TMPDIR`) into the device's own data directory. Each run removes the dirs of
/// runs whose script is gone (killed with SIGKILL, so its EXIT trap never ran).
const LAUNCH: &str = r#"
xcrun simctl bootstatus "$1" -b || exit 1
[ "$5" = 1 ] && open "devices://device/open?id=$1"
for d in "$HOME"/Library/Caches/collie.*.*; do
  p=${d##*/collie.}; p=${p%%.*}
  case $p in ''|*[!0-9]*) continue ;; esac
  [ -d "$d" ] && ! kill -0 "$p" 2>/dev/null && rm -rf "$d"
done
out=$(mktemp -d "$HOME/Library/Caches/collie.$$.XXXXXX") || exit 1
trap 'kill $log $tails 2>/dev/null; rm -rf "$out"' EXIT
trap 'exit 143' TERM INT
xcrun simctl spawn "$1" log stream --style ndjson --level debug --predicate "process == \"$4\"" &
log=$!
xcrun simctl install "$1" "$2" || exit 1
# As Xcode does: with stdout a file, print() would otherwise only show up when its buffer fills or
# the app exits.
export SIMCTL_CHILD_NSUnbufferedIO="${SIMCTL_CHILD_NSUnbufferedIO:-YES}"
# The first launch on a freshly slimmed device (simslim 0.13, iOS 27.0) takes ~6 s and often fails
# "did not return a process handle" (NSPOSIXErrorDomain 3) though the app did start; so does a
# relaunch that terminates that app. Asking again without terminating gets the running app's pid (or
# launches it, if it really didn't start).
udid=$1 bundle=$3
launch() {
  xcrun simctl launch "$@" --stdout="$out/stdout" --stderr="$out/stderr" "$udid" "$bundle"
}
if ! launched=$(launch --terminate-running-process 2>"$out/launch"); then
  cat "$out/launch" >&2
  grep -q "did not return a process handle" "$out/launch" || exit 1
  echo "collie: launch failed, retrying"
  sleep 1
  launched=$(launch) || exit 1
fi
echo "$launched"
tail -F -n +1 "$out/stdout" 2>/dev/null & tails=$!
tail -F -n +1 "$out/stderr" >&2 2>/dev/null & tails="$tails $!"
while kill -0 "${launched##*: }" 2>/dev/null; do sleep 1; done
sleep 1
"#;

/// Installs and launches the app on a physical device and runs until it exits. Args: udid, app
/// path, bundle id. `--console` bridges the app's streams only "if the app is not already running",
/// hence `--terminate-existing`; a TERM to devicectl is forwarded to the app. No `-e` (it overrides
/// every `DEVICECTL_CHILD_*`), no `-j -` (refused with `--console`).
const LAUNCH_DEVICE: &str = r#"
xcrun devicectl device install app --device "$1" "$2" || exit 1
export DEVICECTL_CHILD_NSUnbufferedIO="${DEVICECTL_CHILD_NSUnbufferedIO:-YES}"
exec xcrun devicectl device process launch --console --terminate-existing --device "$1" "$3"
"#;

pub(crate) struct Xcode;

impl Xcode {
    /// `xcodebuild` with the container, scheme and destination that build and showBuildSettings
    /// must share, and the caller's env with `.xcode-version`'s `DEVELOPER_DIR` (an Xcode in
    /// `apps`) over it.
    fn xcodebuild(t: &Target, ctx: &Ctx, apps: &Path) -> Result<Command> {
        let base = || -> Result<Command> {
            let container = t.package.as_deref().unwrap_or_default();
            let flag = if container.ends_with(".xcworkspace") {
                "-workspace"
            } else {
                "-project"
            };
            let mut cmd = Command::new("xcodebuild");
            cmd.envs(&ctx.env);
            if let Some(dev) = developer_dir(&t.dir, apps)? {
                cmd.env("DEVELOPER_DIR", dev);
            }
            // An app scheme's tests are the target `<scheme> (test)`; detection refuses a scheme of
            // that name next to the app.
            // ponytail: a lone test-only scheme named `… (test)` loses the suffix too; keep the
            // scheme name in Target if one appears
            let scheme = if t.kind == "test" {
                t.name.strip_suffix(" (test)").unwrap_or(&t.name)
            } else {
                &t.name
            };
            cmd.args([flag, container, "-scheme", scheme]).current_dir(&t.dir);
            Ok(cmd)
        };
        let mut cmd = base()?;
        if let Some(udid) = ctx.device.as_deref().or(ctx.simulator.as_deref()) {
            cmd.args(["-destination", &format!("id={udid}")]);
        } else if let Some(d) = generic_destination(base()?) {
            cmd.args(["-destination", d]);
        }
        Ok(cmd)
    }

    fn launch(t: &Target, ctx: &Ctx) -> Result<Command> {
        let mut xb = Self::xcodebuild(t, ctx, Path::new("/Applications"))?;
        let out = xb.args(["-showBuildSettings", "-json"]).output()?;
        ensure!(
            out.status.success(),
            "xcodebuild -showBuildSettings: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
        let all: Value = serde_json::from_slice(&out.stdout)?;
        let s = all
            .as_array()
            .into_iter()
            .flatten()
            .map(|e| &e["buildSettings"])
            .find(|s| s["WRAPPER_EXTENSION"] == "app");
        let s = s.context("scheme builds no .app")?;
        Ok(Self::launch_script(t, ctx, s, &xb))
    }

    /// The launch script for app `settings` (its build settings), with `xb`'s env.
    pub(super) fn launch_script(t: &Target, ctx: &Ctx, s: &Value, xb: &Command) -> Command {
        let get = |k: &str| s[k].as_str().unwrap_or_default().to_owned();
        let app = format!("{}/{}", get("TARGET_BUILD_DIR"), get("WRAPPER_NAME"));
        let mut cmd = Command::new("sh");
        let bundle = get("PRODUCT_BUNDLE_IDENTIFIER");
        if let Some(udid) = &ctx.device {
            cmd.args(["-c", LAUNCH_DEVICE, "sh", udid, &app, &bundle]).current_dir(&t.dir);
        } else {
            let udid = ctx.simulator.clone().unwrap_or_default();
            let head = if ctx.head { "1" } else { "0" };
            cmd.args([
                "-c",
                LAUNCH,
                "sh",
                &udid,
                &app,
                &bundle,
                &get("EXECUTABLE_NAME"),
                head,
            ])
            .current_dir(&t.dir);
        }
        for (k, v) in xb.get_envs() {
            if let Some(v) = v {
                cmd.env(k, v);
            }
        }
        if ctx.device.is_some() {
            // A device has no `log stream` for collie to follow: this has the app mirror its
            // `Logger` output to stderr, which `--console` bridges, debug level included (DT_MODE
            // alone mirrors info and up). Set here so it beats the caller's env.
            cmd.env("DEVICECTL_CHILD_OS_ACTIVITY_DT_MODE", "enable");
            cmd.env("DEVICECTL_CHILD_OS_ACTIVITY_MODE", "debug");
        }
        cmd
    }
}

/// `cmd`, after booting `ctx`'s leased simulator (none for a physical device: unchanged):
/// xcodebuild shuts down a simulator it booted itself once its tests end, so every rerun on a
/// carried device would boot it again.
pub(super) fn boot_first(ctx: &Ctx, cmd: Command) -> Command {
    let Some(udid) = ctx.simulator.as_deref().filter(|_| ctx.device.is_none()) else {
        return cmd;
    };
    let mut boot = Command::new("sh");
    boot.args([
        "-c",
        r#"xcrun simctl bootstatus "$1" -b || exit 1; shift; exec "$@""#,
        "sh",
        udid,
    ]);
    boot.arg(cmd.get_program()).args(cmd.get_args());
    if let Some(dir) = cmd.get_current_dir() {
        boot.current_dir(dir);
    }
    for (k, v) in cmd.get_envs() {
        if let Some(v) = v {
            boot.env(k, v);
        }
    }
    boot
}

/// A command that prints `e` as a build error and fails; lets `build()/run()` report errors through
/// their logs.
pub(super) fn failing(e: &anyhow::Error) -> Command {
    let mut cmd = Command::new("sh");
    cmd.args([
        "-c",
        r#"printf 'collie: error: %s\n' "$1" >&2; exit 1"#,
        "sh",
        &format!("{e:#}"),
    ]);
    cmd
}

fn attr<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let rest = tag.split_once(&format!("{name} = \""))?.1;
    rest.split('"').next()
}

/// Projects a workspace references; `group:` locations nest under their enclosing group's.
fn workspace_projects(ws: &Path) -> Vec<PathBuf> {
    let Ok(xml) = std::fs::read_to_string(ws.join("contents.xcworkspacedata")) else {
        return vec![];
    };
    let root = ws.parent().unwrap_or(ws).to_path_buf();
    let (mut groups, mut projects) = (vec![root.clone()], vec![]);
    for tag in xml.split('<').skip(1) {
        if tag.starts_with("/Group") {
            groups.pop();
            continue;
        }
        let group = tag.starts_with("Group");
        if !group && !tag.starts_with("FileRef") {
            continue;
        }
        let base = groups.last().unwrap_or(&root);
        let path = match attr(tag, "location").and_then(|l| l.split_once(':')) {
            Some(("group", p)) => base.join(p),
            Some(("container", p)) => root.join(p),
            Some(("absolute", p)) => PathBuf::from(p),
            _ => base.clone(),
        };
        if group && !tag.trim_end().ends_with("/>") {
            groups.push(path);
        } else if path.extension().is_some_and(|e| e == "xcodeproj") {
            projects.push(path);
        }
    }
    projects
}

/// Whether the scheme's Run action launches an `.app` (not an extension, framework or test bundle).
fn runs_app(scheme: &str) -> bool {
    let launch = scheme
        .split("<LaunchAction")
        .nth(1)
        .and_then(|s| s.split("</LaunchAction>").next());
    let runnable = launch.and_then(|l| l.split("<BuildableProductRunnable").nth(1));
    runnable
        .and_then(|r| attr(r, "BuildableName"))
        .is_some_and(|n| Path::new(n).extension().is_some_and(|x| x == "app"))
}

/// Whether the scheme's Build action builds anything (its entries are only there).
fn builds(scheme: &str) -> bool {
    scheme.contains("<BuildActionEntry")
}

/// Each scheme's `generic_destination`, by its `xcodebuild` args (container and scheme): asking
/// takes seconds on a big workspace.
// ponytail: a scheme whose platforms change keeps its old destination until the daemon restarts.
static DESTINATIONS: std::sync::Mutex<Vec<Destination>> = std::sync::Mutex::new(Vec::new());

type Destination = (Vec<String>, Option<&'static str>);

/// A generic destination for what scheme `xb` (an `xcodebuild` without one) builds, from its
/// targets' `SUPPORTED_PLATFORMS`; None to let xcodebuild pick.
fn generic_destination(mut xb: Command) -> Option<&'static str> {
    let key: Vec<String> = xb.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
    let cached = DESTINATIONS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, d)| *d);
    if let Some(d) = cached {
        return d;
    }
    let mut ask = || -> Option<&'static str> {
        let out = xb.args(["-showBuildSettings", "-json"]).output().ok()?;
        let all: Value = serde_json::from_slice(&out.stdout).ok()?;
        let platforms: Vec<&str> = all
            .as_array()?
            .iter()
            .filter_map(|e| e["buildSettings"]["SUPPORTED_PLATFORMS"].as_str())
            .flat_map(|s| s.split(' '))
            .collect();
        generic_for(&platforms)
    };
    let found = ask();
    DESTINATIONS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push((key, found));
    found
}

/// The generic destination for one of `platforms` (`SUPPORTED_PLATFORMS` values): a simulator
/// before a device, which would need signing, and iOS before the others.
fn generic_for(platforms: &[&str]) -> Option<&'static str> {
    let order = [
        ("iphonesimulator", "generic/platform=iOS Simulator"),
        ("macosx", "generic/platform=macOS"),
        ("xrsimulator", "generic/platform=visionOS Simulator"),
        ("watchsimulator", "generic/platform=watchOS Simulator"),
        ("appletvsimulator", "generic/platform=tvOS Simulator"),
    ];
    order.iter().find(|(p, _)| platforms.contains(p)).map(|(_, d)| *d)
}

/// Whether the scheme's Test action has tests to run: testables or a test plan.
fn tests(scheme: &str) -> bool {
    let test = scheme
        .split("<TestAction")
        .nth(1)
        .and_then(|s| s.split("</TestAction>").next())
        .unwrap_or_default();
    test.contains("<TestableReference") || test.contains("<TestPlanReference")
}

/// `DEVELOPER_DIR` of the Xcode in `apps` whose version equals `.xcode-version` (nearest up from
/// `dir`); None without the file.
fn developer_dir(dir: &Path, apps: &Path) -> Result<Option<PathBuf>> {
    let Some(want) = dir
        .ancestors()
        .find_map(|d| std::fs::read_to_string(d.join(".xcode-version")).ok())
    else {
        return Ok(None);
    };
    let want = want.trim();
    let mut have = vec![];
    for e in std::fs::read_dir(apps)?.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if !(name.starts_with("Xcode") && Path::new(&name).extension().is_some_and(|x| x == "app"))
        {
            continue;
        }
        let plist =
            std::fs::read_to_string(e.path().join("Contents/version.plist")).unwrap_or_default();
        let version = plist
            .split("<key>CFBundleShortVersionString</key>")
            .nth(1)
            .and_then(|s| s.split("<string>").nth(1));
        let version = version.and_then(|s| s.split("</string>").next()).unwrap_or_default();
        if version == want {
            return Ok(Some(e.path().join("Contents/Developer")));
        }
        have.push(format!("{version} at {}", e.path().display()));
    }
    have.sort();
    bail!(
        ".xcode-version wants Xcode {want}, installed: {}; install it with `xcodes install {want}`",
        have.join(", ")
    )
}

/// The level of an xcodebuild or tuist line (build, tests, or an Xcode target's lines outside its
/// log stream). Strict, so files and settings named after errors (`ErrorView.swift`,
/// `…_AS_ERROR=YES`) stay info, on stderr too.
fn xcode_level(line: &str) -> Level {
    let p = plain(line);
    let l = p.trim();
    let lower = l.to_lowercase();
    // xcodebuild 27 also says this of a script phase that succeeded (seen building an app's tests).
    let quiet_success = lower.starts_with("error: ")
        && l.contains("failed with exit code 0 but produced no further output");
    // `path: error: …` from the compiler, a bare `error: …` from the build system; a Swift crash's
    // `File.swift:12: Fatal error: …`; tuist's `[x]`, `❌`, `✖`; `** BUILD FAILED **`, `** TEST
    // FAILED **`.
    let error = lower.contains(": error: ")
        || lower.starts_with("error: ")
        || lower.starts_with("fatal error: ")
        || lower.contains(": fatal error: ")
        || ["[x] ", "❌ ", "✖ "].iter().any(|m| l.starts_with(m))
        || failed_banner(l)
        || crash_line(l)
        || test_failed(line);
    let warning = lower.contains(": warning: ")
        || lower.starts_with("warning: ")
        || ["[!] ", "⚠️ ", "⚠ "].iter().any(|m| l.starts_with(m));
    if waits_for_lock(line) || quiet_success {
        Level::Warn
    } else if error {
        Level::Error
    } else if warning {
        Level::Warn
    } else {
        Level::Info
    }
}

/// xcodebuild's log (without `-quiet`): `note: Target dependency graph (4 targets)` gives the
/// target count, and each step header, unindented and ending `(in target 'C' from project 'P')`,
/// counts a step. Left out of the log: blank lines, the header and the indented command lines under
/// it, and the graph's indented `Target '…'` lines (each to a blank or unindented line). Everything
/// else stays, diagnostics with their indented excerpts and the tool's output included.
fn xcode_progress<'a>(line: &'a str, p: &mut Option<Progress>) -> Option<Cow<'a, str>> {
    let new = || Progress { unit: "steps", ..Default::default() };
    if line.trim().is_empty() {
        if let Some(p) = p {
            p.step = false;
        }
        return None;
    }
    let indented = line.starts_with([' ', '\t']);
    let graph = line
        .strip_prefix("note: Target dependency graph (")
        .and_then(|r| r.strip_suffix(" targets)").or_else(|| r.strip_suffix(" target)")));
    if let Some(n) = graph.and_then(|n| n.parse().ok()) {
        let p = p.get_or_insert_with(new);
        let started = u64::try_from(p.seen.len()).unwrap_or(u64::MAX);
        p.targets = Some(Targets { started, total: n });
        p.step = true;
        return Some(line.into());
    }
    if let Some(p) = p.as_mut().filter(|p| p.step) {
        if indented {
            return None;
        }
        p.step = false;
    }
    // A rule name (`SwiftCompile`, `Ld`) first: a warning about a target ends in `(in target …)`
    // too.
    let rule = |head: &str| {
        head.split(' ').next().is_some_and(|w| {
            w.starts_with(|c: char| c.is_ascii_uppercase())
                && w.chars().all(|c| c.is_ascii_alphanumeric())
        })
    };
    let header = line
        .strip_suffix("')")
        .and_then(|l| l.rsplit_once(" (in target '"))
        .filter(|(head, _)| !indented && rule(head));
    let Some((target, _)) = header.and_then(|(_, t)| t.split_once("' from project '")) else {
        return Some(line.into());
    };
    let p = p.get_or_insert_with(new);
    (p.done, p.step) = (p.done + 1, true);
    p.seen.insert(target.into());
    if let Some(t) = &mut p.targets {
        t.started = u64::try_from(p.seen.len()).unwrap_or(u64::MAX);
    }
    None
}

impl Ecosystem for Xcode {
    fn id(&self) -> &'static str {
        "xcode"
    }

    fn detect(&self, dir: &Path) -> Result<Vec<Target>> {
        let find = |ext: &str| {
            dir.ancestors().find_map(|d| {
                let mut hits: Vec<_> = std::fs::read_dir(d)
                    .ok()?
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| p.extension().is_some_and(|e| e == ext))
                    .collect();
                hits.sort();
                hits.into_iter().next()
            })
        };
        let Some(container) = find("xcworkspace").or_else(|| find("xcodeproj")) else {
            return Ok(vec![]);
        };
        let root = container.parent().unwrap_or(dir).to_path_buf();
        // Shared schemes, then the user's own (Tuist generates test schemes there), of the
        // workspace and each project.
        let user = std::env::var("USER").map(|u| format!("xcuserdata/{u}.xcuserdatad/xcschemes"));
        let mut scheme_dirs = vec![];
        for c in std::iter::once(container.clone()).chain(workspace_projects(&container)) {
            scheme_dirs.push(c.join("xcshareddata/xcschemes"));
            scheme_dirs.extend(user.as_ref().ok().map(|u| c.join(u)));
        }
        let mut targets = vec![];
        let mut seen = HashSet::new();
        for d in scheme_dirs {
            let mut files: Vec<_> =
                std::fs::read_dir(d).into_iter().flatten().flatten().map(|e| e.path()).collect();
            files.sort();
            for f in files.iter().filter(|f| f.extension().is_some_and(|e| e == "xcscheme")) {
                let name: String = f.file_stem().unwrap_or_default().to_string_lossy().into();
                if !seen.insert(name.clone()) {
                    continue;
                }
                let scheme = std::fs::read_to_string(f)?;
                let app = runs_app(&scheme);
                let target = |target_name: String, kind: &str| Target {
                    name: target_name,
                    ecosystem: self.id().into(),
                    dir: root.clone(),
                    kind: kind.into(),
                    package: Some(container.to_string_lossy().into()),
                    needs_port: false,
                    port: None,
                    cargo_target_dir: None,
                    offload: None,
                };
                if app {
                    targets.push(target(name.clone(), "app"));
                }
                if tests(&scheme) {
                    targets.push(target(if app { format!("{name} (test)") } else { name }, "test"));
                } else if !app && builds(&scheme) {
                    // A framework's or module's: it builds, nothing runs.
                    targets.push(target(name, "build"));
                }
            }
        }
        // Schemes are unique by name, so a clash is a scheme named like an app scheme's tests;
        // `run` would pick one.
        for (i, t) in targets.iter().enumerate() {
            if targets[..i].iter().any(|o| o.name == t.name) {
                let app = t.name.trim_end_matches(" (test)");
                let msg = format!(
                    "{}: scheme \"{}\" clashes with the tests of app scheme \"{app}\"; rename it",
                    container.display(),
                    t.name
                );
                bail!(crate::daemon::coded("bad_config", msg));
            }
        }
        // A tuist workspace has a framework scheme per module, dozens: after the apps and tests, by
        // name.
        targets.sort_by(|a, b| match (a.kind == "build", b.kind == "build") {
            (true, true) => a.name.cmp(&b.name),
            (x, y) => x.cmp(&y),
        });
        Ok(targets)
    }

    fn needs(&self, t: &Target) -> Vec<Resource> {
        if t.kind == "build" {
            vec![]
        } else {
            vec![Resource::Simulator]
        }
    }

    fn build(&self, t: &Target, ctx: &Ctx) -> Option<Command> {
        let cmd = Self::xcodebuild(t, ctx, Path::new("/Applications")).map(|mut c| {
            // Not `-quiet`, which hides the step headers `progress` counts; `progress` keeps them
            // out of the log.
            c.arg(if t.kind == "test" { "build-for-testing" } else { "build" });
            if ctx.device.is_some() {
                c.arg("-allowProvisioningUpdates");
            }
            c
        });
        Some(cmd.unwrap_or_else(|e| failing(&e)))
    }

    fn run(&self, t: &Target, ctx: &Ctx) -> Command {
        if t.kind == "test" {
            // ponytail: 600 s per test, then xcodebuild fails it as hung; make it a target setting
            // if a suite needs longer
            let test = [
                "test-without-building",
                "-test-timeouts-enabled",
                "YES",
                "-maximum-test-execution-time-allowance",
                "600",
            ];
            // After a failure xcodebuild otherwise runs `simctl diagnose` for up to 10 minutes,
            // keeping the run live.
            let diagnostics = ["-collect-test-diagnostics", "never"];
            let mut xb = match Self::xcodebuild(t, ctx, Path::new("/Applications")) {
                Ok(c) => c,
                Err(e) => return failing(&e),
            };
            // Read by `results`; unique per process, since xcodebuild refuses a path that exists.
            xb.args(test)
                .args(diagnostics)
                .arg("-resultBundlePath")
                .arg(ctx.log.with_extension("xcresult"));
            return boot_first(ctx, xb);
        }
        Self::launch(t, ctx).unwrap_or_else(|e| failing(&e))
    }

    fn classify(&self, src: Source, line: &str) -> (Level, String) {
        if src == Source::Build {
            return (xcode_level(line), line.into());
        }
        // devicectl's line when the app dies of a signal; 15 is collie's own stop.
        if let Some(sig) = line
            .strip_prefix("App terminated due to signal ")
            .filter(|_| src == Source::Stdout)
        {
            return (if sig == "15." { Level::Info } else { Level::Error }, line.into());
        }
        // simctl's second line when the app won't launch, after `An error was encountered
        // processing the command …`.
        if line.starts_with("The request to open \"") && line.ends_with(" failed.") {
            return (Level::Error, line.into());
        }
        // The run phase (a launch, a test run) prints the app's own output too, so the generic
        // rules, not the build's.
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            return (heuristic(src, line), line.into());
        };
        let Some(msg) = v["eventMessage"].as_str() else {
            return (heuristic(src, line), line.into());
        };
        let level = match v["messageType"].as_str().unwrap_or_default() {
            _ if v["subsystem"].as_str().is_some_and(|s| s.starts_with("com.apple.")) => {
                Level::Debug
            }
            "Fault" | "Error" => Level::Error,
            "Debug" => Level::Debug,
            _ => Level::Info,
        };
        (level, msg.into())
    }

    /// `-only-testing:<id>` each.
    fn select(&self, t: &Target, ids: &[String], mut args: Vec<String>) -> Result<Vec<String>> {
        if t.kind != "test" {
            bail!(crate::daemon::coded("bad_request", only_refused(t)));
        }
        args.extend(ids.iter().map(|id| format!("-only-testing:{}", id.trim_end_matches('/'))));
        Ok(args)
    }

    fn check_args(&self, t: &Target, args: &[String]) -> Result<()> {
        use crate::daemon::coded;
        match t.kind.as_str() {
            _ if args.is_empty() => Ok(()),
            "app" => bail!(coded(
                "bad_request",
                format!(
                    "{} is an app: its run phase is collie's launch script, which would drop the \
                     args",
                    t.name
                )
            )),
            "build" => bail!(coded(
                "bad_request",
                format!("{} only builds: there is no run phase for args", t.name)
            )),
            _ => Ok(()),
        }
    }

    fn outcome(&self, line: &str) -> Option<&'static str> {
        xctest_outcome(line)
    }

    fn progress<'a>(&self, line: &'a str, p: &mut Option<Progress>) -> Option<Cow<'a, str>> {
        xcode_progress(line, p)
    }

    fn continues(&self, _: &str, line: &str) -> bool {
        swift_continues(line)
    }

    fn platform(&self) -> Option<&'static dyn Platform> {
        Some(&Ios)
    }

    fn launched(&self, src: Source, line: &str) -> bool {
        // `simctl launch` prints `<bundle id>: <pid>` once the app process exists; the launch
        // script prints nothing of the app's before it. On a device, devicectl prints its line
        // before it bridges the app's streams.
        if src == Source::Stdout
            && line.starts_with("Launched application with ")
            && line.ends_with(" bundle identifier.")
        {
            return true;
        }
        let Some((id, pid)) = line.split_once(": ") else {
            return false;
        };
        src == Source::Stdout
            && id.contains('.')
            && !id.contains(' ')
            && pid.trim().parse::<u32>().is_ok()
    }

    /// From the run's result bundle, which is deleted after (it reaches tens of MB: package schemes
    /// collect coverage).
    fn results(&self, t: &Target, ctx: &Ctx, recs: &[(String, Record)]) -> Option<Value> {
        let bundle = ctx.log.with_extension("xcresult");
        if t.kind != "test" || !bundle.exists() {
            return None;
        }
        // The env xcodebuild ran with: `get test-results` needs Xcode 16+, so the pinned one.
        let mut cmd = Command::new("xcrun");
        cmd.envs(&ctx.env)
            .args([
                "xcresulttool",
                "get",
                "test-results",
                "tests",
                "--compact",
                "--path",
            ])
            .arg(&bundle);
        if let Ok(Some(dev)) = developer_dir(&t.dir, Path::new("/Applications")) {
            cmd.env("DEVELOPER_DIR", dev);
        }
        let out = cmd.output();
        drop(std::fs::remove_dir_all(&bundle));
        let out = out.ok().filter(|o| o.status.success())?;
        let tests = xcresult_tests(&serde_json::from_slice(&out.stdout).ok()?, recs);
        (!tests.is_empty()).then(|| json!({"sep": "/", "tests": tests}))
    }
}

/// The test cases in `xcresulttool get test-results tests` output. A case's runnable id is its
/// nearest test bundle's name plus its `nodeIdentifier` (`SumTests/Outer/adds()`), never built from
/// depth: test plans with several configurations or repetitions may add levels (unverified).
fn xcresult_tests(v: &Value, recs: &[(String, Record)]) -> Vec<Value> {
    fn walk(n: &Value, bundle: &str, recs: &[(String, Record)], out: &mut Vec<Value>) {
        let bundle = if n["nodeType"] == "Unit test bundle" || n["nodeType"] == "UI test bundle" {
            n["name"].as_str().unwrap_or(bundle)
        } else {
            bundle
        };
        let mut kids = n["children"].as_array().into_iter().flatten();
        if n["nodeType"] != "Test Case" {
            return kids.for_each(|c| walk(c, bundle, recs, out));
        }
        let name = n["name"].as_str().unwrap_or_default();
        let status = match n["result"].as_str() {
            Some("Passed" | "Expected Failure") => "passed",
            Some("Skipped") => "skipped",
            _ => "failed",
        };
        let failure = kids.find(|c| c["nodeType"] == "Failure Message").map(|f| {
            // ponytail: the first error record naming the case (`-[SumTests.SumXCTests testFails]`,
            // `Test failsHere() recorded an issue`); a display-named test or a shared name can miss
            // or hit another's.
            let needle = name.trim_end_matches("()");
            let at = recs
                .iter()
                .find(|(_, r)| r.level == Level::Error && r.line.contains(needle))
                .map(|(c, _)| c);
            let loc = &f["sourceLocation"];
            json!({
                "message": f["name"],
                "file": loc["filePath"],
                "line": loc["lineNumber"],
                "cursor": at
            })
        });
        out.push(json!({
            "id": format!("{bundle}/{}", n["nodeIdentifier"].as_str().unwrap_or(name)),
            "name": name,
            "status": status,
            "duration_ms": n["durationInSeconds"].as_f64().and_then(|s| round_u64(s * 1000.0)),
            "failure": failure,
        }));
    }
    let mut out = vec![];
    for n in v["testNodes"].as_array().into_iter().flatten() {
        walk(n, "", recs, &mut out);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eco::testkit::*;
    use crate::eco::{Cargo, caller_developer_dir, diagnostic};
    use std::collections::HashMap;

    #[test]
    fn xcresult_tests_take_ids_from_the_bundle_and_node_identifier() {
        let v: Value =
            serde_json::from_str(&std::fs::read_to_string(fixture("xcresult-tests.json")).unwrap())
                .unwrap();
        let rec = |level, line: &str| Record {
            ts: 0,
            source: Source::Stdout,
            level,
            line: line.into(),
        };
        let recs = [
            (
                "p@0".to_owned(),
                rec(Level::Info, "Test Case '-[SumTests.SumXCTests testFails]' started."),
            ),
            (
                "p@1".to_owned(),
                rec(
                    Level::Error,
                    "/x/T.swift:6: error: -[SumTests.SumXCTests testFails] : XCTAssertEqual failed",
                ),
            ),
        ];
        let tests = xcresult_tests(&v, &recs);
        let ids: Vec<&str> = tests.iter().map(|t| t["id"].as_str().unwrap()).collect();
        for want in [
            "SumTests/Outer/adds()",
            "SumTests/Outer/Inner/nested()",
            "SumTests/SumXCTests/testFails()",
            "SumTests/topLevel()",
        ] {
            assert!(ids.contains(&want), "{want} in {ids:?}");
        }
        let by = |id: &str| tests.iter().find(|t| t["id"] == id).unwrap();
        assert_eq!(by("SumTests/Outer/adds()")["name"], "Adds with a display name");
        let fails = by("SumTests/SumXCTests/testFails()");
        assert_eq!(
            (&fails["status"], &fails["failure"]["line"], &fails["failure"]["cursor"]),
            (&"failed".into(), &6.into(), &"p@1".into())
        );
        assert!(
            fails["failure"]["file"].as_str().unwrap().ends_with("T.swift")
                && fails["duration_ms"] == 101
        );
        assert_eq!(
            by("SumTests/Outer/failsHere()")["failure"]["cursor"],
            Value::Null,
            "no error record names it"
        );
        assert_eq!(tests.iter().filter(|t| t["status"] == "passed").count(), 4);
    }

    #[test]
    fn xcodebuild_test_failures_are_errors_and_everything_else_info() {
        let levels = |name: &str| -> Vec<(Level, String)> {
            let text = std::fs::read_to_string(fixture(name)).unwrap();
            text.lines().map(|l| Xcode.classify(Source::Stdout, l)).collect()
        };
        // An app's test target on an iOS 26.5 simulator, all passing (trimmed to the test runner's
        // lines; names neutral).
        let pass = levels("xcodebuild-test-pass.txt");
        assert!(
            pass.iter().all(|(l, _)| *l == Level::Info),
            "{:#?}",
            pass.iter().filter(|(l, _)| *l != Level::Info).collect::<Vec<_>>()
        );
        // One failing XCTest and one failing Swift Testing test on an iOS simulator.
        let fail = levels("xcodebuild-test-fail.txt");
        let errors: Vec<&str> = fail
            .iter()
            .filter(|(l, _)| *l == Level::Error)
            .map(|(_, s)| s.as_str())
            .collect();
        assert_eq!(
            errors,
            [
                "/tmp/xfail/Tests/SumTests/SumTests.swift:10: error: -[SumTests.SumXCTests \
                 testFails] :",
                "Test Case '-[SumTests.SumXCTests testFails]' failed (1.194 seconds).",
                "✘ Test failsSwiftTesting() recorded an issue at SumTests.swift:6:34: Expectation \
                 failed: Sum.add(1, 2) == 4",
                "✘ Test failsSwiftTesting() failed after 0.017 seconds with 1 issue.",
                "✘ Test run with 2 tests in 0 suites failed after 0.020 seconds with 1 issue.",
            ]
        );
        assert!(fail.iter().all(|(l, _)| matches!(l, Level::Error | Level::Info)));
        let outcomes = |name: &str| {
            let text = std::fs::read_to_string(fixture(name)).unwrap();
            let all: Vec<_> = text.lines().filter_map(|l| Xcode.outcome(l)).collect();
            ["passed", "failed", "skipped"].map(|o| all.iter().filter(|a| **a == o).count())
        };
        assert_eq!(
            outcomes("xcodebuild-test-fail.txt"),
            [2, 2, 0],
            "an XCTest and a Swift Testing test each; not `recorded an issue`"
        );
        assert_eq!(
            outcomes("xcodebuild-test-pass.txt"),
            [33, 0, 0],
            "not the suite lines or `Test run with 33 tests`"
        );
        assert_eq!(Cargo.outcome("test tests::ignored ... ignored, slow"), Some("skipped"));
        assert_eq!(Cargo.outcome("test result: ok. 1 passed; 0 failed"), None);
        assert_eq!(
            Xcode.classify(Source::Stderr, "** TEST EXECUTE FAILED **").0,
            Level::Error,
            "printed on stderr"
        );
        assert_eq!(
            heuristic(
                Source::Stdout,
                "✔ Test \"A decoding error maps to the empty feed\" passed after 0.001 seconds."
            ),
            Level::Info
        );
        assert_eq!(
            heuristic(Source::Stdout, "􁁛 Test addsSwiftTesting() passed after 0.001 seconds."),
            Level::Info,
            "macOS"
        );
        // XCTest's format, with "error" in passing names (made up; the captures had none).
        for l in [
            "Test Case '-[FeedTests testDecodingErrorMapsToEmpty]' started.",
            "Test Case '-[FeedTests testDecodingErrorMapsToEmpty]' passed (0.001 seconds).",
            "Test Suite 'ErrorHandlingTests' started at 2026-10-28 22:29:57.792.",
            "Test Suite 'ErrorHandlingTests' passed at 2026-10-28 22:29:58.995.",
        ] {
            assert_eq!(heuristic(Source::Stdout, l), Level::Info, "{l}");
        }
        assert_eq!(
            heuristic(
                Source::Stdout,
                "Test Case '-[FeedTests testDecodingErrorMapsToEmpty]' failed (0.002 seconds)."
            ),
            Level::Error
        );
    }

    #[test]
    fn xcode_rules_keep_names_that_mention_errors_info() {
        // Lines from a day of two apps' builds.
        let infos = [
            "[IssueReporting] Compiling ErrorReporting.swift",
            "[WidgetsUI] Compiling ErrorView.swift",
            r"    export __DIAGNOSE_INVALID_DEPLOYMENT_TARGET_AS_ERROR\=YES",
            "    ✔ \"parse returns unknown route error for unsupported path\" (0.001 seconds)",
            "LLVM Profile Error: Failed to write file \"default.profraw\": Operation not permitted",
            "   ▸ If the error is actionable, address it",
            "Compiling Error+Extensions.swift",
        ];
        for l in infos {
            assert_eq!(xcode_level(l), Level::Info, "{l}");
        }
        assert_eq!(Xcode.classify(Source::Build, "Linting 'ErrorView.swift' (3/4)").0, Level::Info);
        assert_eq!(
            XcodeTool.classify(Source::Stderr, "Linting 'ErrorView.swift' (3/4)").0,
            Level::Info,
            "a tuist exec's stderr too"
        );
        let warns = [
            "[!]  /x/SpeechService.swift:132:20: Todo Violation: TODOs should be resolved \
             (Propagate error in…)",
            "/x/ProfileClient.swift:64:30: warning: Simplify error composition…",
            "error: the following command failed with exit code 0 but produced no further output",
        ];
        for l in warns {
            assert_eq!(xcode_level(l), Level::Warn, "{l}");
        }
        let errors = [
            "[x] xcodebuild: error: The workspace named \"Demo\" does not contain a scheme named \
             \"Demo-Dev\".",
            "  xcodebuild: error: …",
            "✖ Error ",
            "  ** TEST FAILED ** ",
            "** BUILD FAILED **",
            "error: Build input files cannot be found: '…'",
            "/tmp/xfail/Tests/SumTests/SumTests.swift:10: error: -[SumTests.SumXCTests \
             testFails] :",
            "✘ Test failsSwiftTesting() recorded an issue at SumTests.swift:6:34: Expectation \
             failed",
            "Test Case '-[SumTests.SumXCTests testFails]' failed (1.194 seconds).",
            "MyApp/File.swift:12: Fatal error: Unexpectedly found nil",
            // A failed `build-for-testing` whose only failure line this was.
            "** TEST BUILD FAILED **",
            // swift-frontend crashing mid-build, and a Rust build phase panicking.
            "Stack dump:",
            "PLEASE submit a bug report to https://github.com/swiftlang/swift/issues and include \
             the crash backtrace.",
            "error: compile command failed due to signal 6 (use -v to see invocation)",
            "thread 'main' panicked at build.rs:3:5:",
            // Rust 1.9x, with the thread's id (a cargo build script's, seen).
            "  thread 'main' (3287462) panicked at build.rs:1:13:",
            "Fatal error: Unexpectedly found nil while unwrapping an Optional value",
        ];
        for l in errors {
            assert_eq!(xcode_level(l), Level::Error, "{l}");
        }
    }

    #[test]
    fn xcode_detects_app_schemes_through_nested_groups() {
        let ts = Xcode.detect(&fixture("xcode-ws/Projects/My App")).unwrap();
        // Widget's Run action launches an app extension and it has no tests: it only builds.
        assert_eq!(
            ts.iter().map(|t| (t.name.as_str(), t.kind.as_str())).collect::<Vec<_>>(),
            [
                ("My App", "app"),
                ("My App (test)", "test"),
                ("Widget", "build")
            ]
        );
        assert_eq!(ts[0].dir, fixture("xcode-ws"));
        assert!(ts[0].package.as_deref().unwrap().ends_with("xcode-ws/App.xcworkspace"));
        assert_eq!(Xcode.needs(&ts[0]), [Resource::Simulator]);
        assert!(ts[2].package.as_deref().unwrap().ends_with("xcode-ws/App.xcworkspace"));
        assert_eq!(Xcode.needs(&ts[2]), [], "no simulator, device or port");
        // No device to name: a generic destination, or none (the fixture has no project to ask for
        // its platforms).
        let args = Xcode
            .build(&ts[2], &Ctx::default())
            .unwrap()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            args.contains("-scheme Widget") && args.ends_with(" build") && !args.contains("id="),
            "{args}"
        );
        assert!(
            !builds(
                "<Scheme><BuildAction><BuildActionEntries></BuildActionEntries></BuildAction>\
                 </Scheme>"
            ),
            "nothing to build: skipped"
        );
        assert_eq!(
            generic_for(&["iphoneos", "iphonesimulator"]),
            Some("generic/platform=iOS Simulator")
        );
        assert_eq!(
            generic_for(&["macosx", "iphonesimulator"]),
            Some("generic/platform=iOS Simulator")
        );
        assert_eq!(generic_for(&["macosx"]), Some("generic/platform=macOS"));
        assert_eq!(generic_for(&["driverkit"]), None);
    }

    #[test]
    fn xcode_test_schemes_come_from_the_users_xcuserdata_too_and_run_their_tests() {
        // A copy, so the scheme can sit under this machine's $USER without a per-user file in the
        // repo.
        let tmp = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/tmp/xcode-user");
        drop(std::fs::remove_dir_all(&tmp));
        std::fs::create_dir_all(&tmp).unwrap();
        assert!(
            Command::new("cp")
                .arg("-R")
                .arg(fixture("xcode-ws"))
                .arg(&tmp)
                .status()
                .unwrap()
                .success()
        );
        let schemes = tmp.join(format!(
            "xcode-ws/Projects/My App/My App.xcodeproj/xcuserdata/{}.xcuserdatad/xcschemes",
            std::env::var("USER").unwrap()
        ));
        std::fs::create_dir_all(&schemes).unwrap();
        std::fs::copy(fixture("xcode-user-scheme.xcscheme"), schemes.join("CoreTests.xcscheme"))
            .unwrap();
        // A user copy of a shared scheme doesn't list it twice.
        std::fs::copy(
            fixture(
                "xcode-ws/Projects/My App/My App.xcodeproj/xcshareddata/xcschemes/My App.xcscheme",
            ),
            schemes.join("My App.xcscheme"),
        )
        .unwrap();
        let ts = Xcode.detect(&tmp.join("xcode-ws")).unwrap();
        let kinds: Vec<_> = ts.iter().map(|t| (t.name.as_str(), t.kind.as_str())).collect();
        assert_eq!(
            kinds,
            [
                ("My App", "app"),
                ("My App (test)", "test"),
                ("CoreTests", "test"),
                ("Widget", "build")
            ]
        );
        let ctx = Ctx {
            simulator: Some("U".into()),
            log: "/logs/p1.log".into(),
            ..Default::default()
        };
        let args = |c: Command| {
            c.get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join(" ")
        };
        let (app_tests, core) = (&ts[1], &ts[2]);
        assert!(
            args(Xcode.build(app_tests, &ctx).unwrap())
                .ends_with("-scheme My App -destination id=U build-for-testing"),
            "the app scheme's own name"
        );
        let run = args(Xcode.run(core, &ctx));
        let want = "-scheme CoreTests -destination id=U test-without-building \
                    -test-timeouts-enabled YES -maximum-test-execution-time-allowance 600 \
                    -collect-test-diagnostics never -resultBundlePath /logs/p1.xcresult";
        assert!(run.ends_with(want), "{run}");
        assert!(
            run.contains("bootstatus") && run.contains(" sh U xcodebuild -workspace "),
            "the simulator is booted first: {run}"
        );
        let phone = Ctx {
            device: Some("P".into()),
            ..Default::default()
        };
        assert_eq!(Xcode.run(core, &phone).get_program(), "xcodebuild", "a physical device isn't");
        assert!(
            args(Xcode.build(&ts[0], &ctx).unwrap()).ends_with(" build"),
            "the app still builds"
        );
        std::fs::copy(
            fixture("xcode-user-scheme.xcscheme"),
            schemes.join("My App (test).xcscheme"),
        )
        .unwrap();
        let e = Xcode.detect(&tmp.join("xcode-ws")).unwrap_err();
        assert_eq!(e.downcast_ref::<crate::daemon::Coded>().unwrap().0, "bad_config");
        assert!(
            e.to_string().ends_with(
                "App.xcworkspace: scheme \"My App (test)\" clashes with the tests of app scheme \
                 \"My App\"; rename it"
            ),
            "{e}"
        );
    }

    #[test]
    fn xcode_classify_and_launched() {
        let c = |src, l: &str| Xcode.classify(src, l).0;
        assert_eq!(
            c(
                Source::Build,
                "/p/Feed.swift:3:9: warning: initialization of 'x' was never used"
            ),
            Level::Warn
        );
        assert_eq!(
            c(Source::Build, "/p/Feed.swift:3:9: error: cannot find 'y' in scope"),
            Level::Error
        );
        assert_eq!(c(Source::Build, "** BUILD FAILED **"), Level::Error);
        // Bare build-system lines, Xcode 27: an app's build-for-testing, a scratch package's failed
        // build.
        assert_eq!(
            c(
                Source::Build,
                "warning: 'SFSymbolsMacroImpl' is missing a dependency on 'SwiftParser' because \
                 dependency scan of Swift module 'SFSymbolsMacroImpl' discovered a dependency on \
                 'SwiftParser'"
            ),
            Level::Warn
        );
        assert_eq!(
            c(
                Source::Build,
                "error: the following command failed with exit code 1 but produced no further \
                 output"
            ),
            Level::Error
        );
        assert_eq!(
            c(
                Source::Build,
                "error: the following command failed with exit code 0 but produced no further \
                 output"
            ),
            Level::Warn,
            "a build that succeeded"
        );
        assert_eq!(
            c(Source::Build, "collie: error: .xcode-version wants Xcode 99.0"),
            Level::Error
        );
        let log = |kind: &str, sub: &str| {
            format!(
                r#"{{"messageType":"{kind}","subsystem":"{sub}","eventMessage":"feed loaded"}}"#
            )
        };
        assert_eq!(
            Xcode.classify(Source::Stdout, &log("Default", "com.example.myapp")),
            (Level::Info, "feed loaded".into())
        );
        assert_eq!(c(Source::Stdout, &log("Error", "com.example.myapp")), Level::Error);
        assert_eq!(c(Source::Stdout, &log("Fault", "com.example.myapp")), Level::Error);
        assert_eq!(c(Source::Stdout, &log("Debug", "com.example.myapp")), Level::Debug);
        assert_eq!(c(Source::Stdout, &log("Error", "com.apple.UIKit")), Level::Debug);
        assert!(Xcode.launched(Source::Stdout, "com.example.myapp.dev: 7592"));
        assert!(!Xcode.launched(Source::Stdout, "cfg v1.2: 3"));
        assert!(!Xcode.launched(Source::Stderr, "com.example.myapp.dev: 7592"));
        assert!(!Xcode.launched(Source::Stdout, "Migration Elapsed:00:00 seconds"));
        assert!(!Xcode.launched(
            Source::Stdout,
            "[2026-10-28 13:58:30 +0000] Status=0, isTerminal=NO, Elapsed=00:00."
        ));
        assert!(!Xcode.launched(Source::Stdout, &log("Default", "com.example.myapp")));
        // devicectl 651.13.5, `device process launch --console`, after `device install app`'s `•
        // options: ` line.
        assert!(Xcode.launched(
            Source::Stdout,
            "Launched application with com.example.myapp.dev bundle identifier."
        ));
        assert!(!Xcode.launched(
            Source::Stderr,
            "Launched application with com.example.myapp.dev bundle identifier."
        ));
        assert!(!Xcode.launched(Source::Stdout, "• bundleID: com.example.myapp.dev"));
        assert!(!Xcode.launched(Source::Stdout, "Waiting for the application to terminate…"));
        assert_eq!(c(Source::Stdout, "App terminated due to signal 11."), Level::Error, "a crash");
        assert_eq!(
            c(Source::Stdout, "App terminated due to signal 15."),
            Level::Info,
            "collie stop"
        );
        // simctl failing to launch the app, on the run phase's stderr.
        let launch = "An error was encountered processing the command \
                      (domain=FBSOpenApplicationServiceErrorDomain, code=4):";
        assert_eq!(c(Source::Stderr, launch), Level::Error);
        assert_eq!(c(Source::Stderr, "The request to open \"com.x\" failed."), Level::Error);
        // A command running xcodebuild reads its run output by the build rules: names stay info, on
        // stderr too.
        assert_eq!(
            XcodeTool.classify(Source::Stderr, "Linting 'ErrorView.swift' (3/4)").0,
            Level::Info
        );
        assert_eq!(XcodeTool.classify(Source::Stdout, "  ** TEST FAILED ** ").0, Level::Error);
    }

    #[test]
    fn xcode_version_picks_the_matching_xcode() {
        let tmp = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/tmp/xcode-version");
        drop(std::fs::remove_dir_all(&tmp));
        let (apps, proj) = (tmp.join("Applications"), tmp.join("proj/sub"));
        for (app, v) in [
            ("Xcode-27.0.0-release.candidate.app", "27.0"),
            ("Xcode-27.1.0.app", "27.1"),
        ] {
            std::fs::create_dir_all(apps.join(app).join("Contents")).unwrap();
            let plist = format!(
                "<dict>\n\t<key>CFBundleShortVersionString</key>\n\t<string>{v}</string>\n</dict>"
            );
            std::fs::write(apps.join(app).join("Contents/version.plist"), plist).unwrap();
        }
        std::fs::create_dir_all(&proj).unwrap();
        assert_eq!(developer_dir(&proj, &apps).unwrap(), None);
        // The caller's env reaches showBuildSettings and simctl; a pinned Xcode wins over its
        // DEVELOPER_DIR.
        let env: HashMap<String, String> = [("DEVELOPER_DIR", "/caller"), ("FOO", "1")]
            .map(|(k, v)| (k.into(), v.into()))
            .into();
        let ctx = Ctx {
            simulator: Some("U".into()),
            env: env.clone(),
            ..Default::default()
        };
        let t = Target {
            dir: proj.clone(),
            package: Some("A.xcworkspace".into()),
            ..Xcode.detect(&fixture("xcode-ws")).unwrap()[0].clone()
        };
        let envs = |target: &Target| -> HashMap<String, String> {
            let cmd = Xcode::xcodebuild(target, &ctx, &apps).unwrap();
            cmd.get_envs()
                .map(|(k, v)| (k.to_string_lossy().into(), v.unwrap().to_string_lossy().into()))
                .collect()
        };
        assert_eq!(
            (envs(&t)["DEVELOPER_DIR"].as_str(), envs(&t)["FOO"].as_str()),
            ("/caller", "1")
        );
        assert_eq!(caller_developer_dir(&proj, &env).as_deref(), Some("/caller"));
        std::fs::write(tmp.join("proj/.xcode-version"), "27.0\n").unwrap();
        assert_eq!(
            developer_dir(&proj, &apps).unwrap(),
            Some(apps.join("Xcode-27.0.0-release.candidate.app/Contents/Developer"))
        );
        let pinned = apps.join("Xcode-27.0.0-release.candidate.app/Contents/Developer");
        assert_eq!(envs(&t)["DEVELOPER_DIR"], pinned.to_string_lossy());
        assert_eq!(caller_developer_dir(&proj, &env), None);
        std::fs::write(tmp.join("proj/.xcode-version"), "99.0").unwrap();
        let e = developer_dir(&proj, &apps).unwrap_err().to_string();
        for want in [
            "Xcode 99.0",
            "27.0 at ",
            "27.1 at ",
            "Xcode-27.1.0.app",
            "xcodes install 99.0",
        ] {
            assert!(e.contains(want), "{e}");
        }
    }

    #[test]
    fn xcode_counts_steps_and_targets_and_keeps_diagnostics_inside_a_step() {
        let diag = std::fs::read_to_string(fixture("swiftc-diagnostic.txt")).unwrap();
        let header =
            "SwiftCompile normal arm64 /p/Sources/C/F.swift (in target 'C' from project 'Prog')";
        let mut lines = vec![
            "note: Building targets in dependency order",
            "note: Target dependency graph (4 targets)",
            "    Target 'C' in project 'Prog'",
            "        ➜ Explicit dependency on target 'A' in project 'Prog'",
            "    Target 'A' in project 'Prog' (no dependencies)",
            "",
            header,
            "    cd /p",
            "    builtin-swiftTaskExecution -- \
             /Applications/Xcode.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/\
             bin/swift-frontend -c",
        ];
        lines.extend(diag.lines());
        lines.extend([
            "",
            "SwiftDriverJobDiscovery normal arm64 Compiling F5.swift (in target 'D' from project \
             'Prog')",
            "    cd /p",
            "",
        ]);
        lines.push(
            "/p/Sources/D/G.swift:1:1: warning: Run script build phase 'Lint' will be run during \
             every build (in target 'D' from project 'Prog')",
        );
        lines.push("** BUILD SUCCEEDED **");
        let mut p = None;
        let kept: Vec<String> = lines
            .iter()
            .filter_map(|l| Xcode.progress(l, &mut p).map(Cow::into_owned))
            .collect();
        let pr = p.unwrap();
        assert_eq!(
            (pr.done, pr.total, pr.unit, pr.targets),
            (2, None, "steps", Some(Targets { started: 2, total: 4 })),
            "the warning ending `(in target …)` is no step"
        );
        let diag: Vec<&str> = diag.lines().filter(|l| !l.trim().is_empty()).collect();
        let mut want: Vec<&str> = lines[..2].to_vec();
        want.extend(&diag);
        want.extend(&lines[lines.len() - 2..]);
        assert_eq!(
            kept, want,
            "left out: blanks, the graph's target lines, step headers and their indented commands"
        );
        assert!(
            kept.iter().any(|l| l.starts_with(" 85 |")),
            "a diagnostic's indented excerpt stays"
        );
        let recs = |ls: &[&str]| crate::daemon::group(ls, |h, l| Xcode.continues(h, l));
        let kept: Vec<&str> = kept.iter().map(String::as_str).collect();
        assert!(
            recs(&kept).windows(recs(&diag).len()).any(|w| w == recs(&diag)),
            "problems read the diagnostic with its excerpt and note as before: {:#?}",
            recs(&kept)
        );
        assert_eq!(
            recs(&kept).iter().filter(|r| diagnostic(r).is_some()).count(),
            1 + recs(&diag).iter().filter(|r| diagnostic(r).is_some()).count()
        );
    }
}

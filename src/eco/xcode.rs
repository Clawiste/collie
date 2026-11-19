use super::classify::{heuristic, swift_continues, xctest_outcome};
use super::xcode_build::developer_dir;
use super::xcode_output::{xcode_level, xcode_progress, xcresult_tests};
use super::{
    Ctx, Ecosystem, Ios, Level, Platform, Progress, Resource, Source, Target, Task, only_refused,
};
use crate::daemon::At as _;
use crate::logs::Record;
use anyhow::{Result, bail};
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

    fn progress<'line>(
        &self,
        line: &'line str,
        p: &mut Option<Progress>,
    ) -> Option<Cow<'line, str>> {
        xcode_progress(line, p)
    }

    fn continues(&self, open: &str, line: &str) -> bool {
        Task.continues(open, line)
    }

    fn platform(&self) -> Option<&'static dyn Platform> {
        Some(&Ios)
    }
}

pub(crate) struct Xcode;

/// `cmd`, after booting `ctx`'s leased simulator (none for a physical device: unchanged):
/// xcodebuild shuts down a simulator it booted itself once its tests end, so every rerun on a
/// carried device would boot it again.
pub(super) fn boot_first(ctx: &Ctx, cmd: Command) -> Command {
    let Some(udid) = ctx.simulator.as_deref().filter(|_| ctx.device.is_none()) else {
        return cmd;
    };
    let mut boot = Command::new("sh");
    _ = boot
        .args([
            "-c",
            r#"xcrun simctl bootstatus "$1" -b || exit 1; shift; exec "$@""#,
            "sh",
            udid,
        ])
        .arg(cmd.get_program())
        .args(cmd.get_args());
    if let Some(dir) = cmd.get_current_dir() {
        _ = boot.current_dir(dir);
    }
    for (k, v) in cmd.get_envs() {
        if let Some(v) = v {
            _ = boot.env(k, v);
        }
    }
    boot
}

/// A command that prints `e` as a build error and fails; lets `build()/run()` report errors through
/// their logs.
pub(super) fn failing(e: &anyhow::Error) -> Command {
    let mut cmd = Command::new("sh");
    _ = cmd.args([
        "-c",
        r#"printf 'collie: error: %s\n' "$1" >&2; exit 1"#,
        "sh",
        &format!("{e:#}"),
    ]);
    cmd
}

fn attr<'tag>(tag: &'tag str, name: &str) -> Option<&'tag str> {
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
            drop(groups.pop());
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

/// Whether the scheme's Test action has tests to run: testables or a test plan.
fn tests(scheme: &str) -> bool {
    let test = scheme
        .split("<TestAction")
        .nth(1)
        .and_then(|s| s.split("</TestAction>").next())
        .unwrap_or_default();
    test.contains("<TestableReference") || test.contains("<TestPlanReference")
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
            if targets.iter().take(i).any(|o| o.name == t.name) {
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
            _ = c.arg(if t.kind == "test" { "build-for-testing" } else { "build" });
            if ctx.device.is_some() {
                _ = c.arg("-allowProvisioningUpdates");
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
            _ = xb
                .args(test)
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
        let Some(msg) = v.at("eventMessage").as_str() else {
            return (heuristic(src, line), line.into());
        };
        let level = match v.at("messageType").as_str().unwrap_or_default() {
            _ if v.at("subsystem").as_str().is_some_and(|s| s.starts_with("com.apple.")) => {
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

    fn progress<'line>(
        &self,
        line: &'line str,
        p: &mut Option<Progress>,
    ) -> Option<Cow<'line, str>> {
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
        _ = cmd
            .envs(&ctx.env)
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
            _ = cmd.env("DEVELOPER_DIR", dev);
        }
        let out = cmd.output();
        drop(std::fs::remove_dir_all(&bundle));
        let out = out.ok().filter(|o| o.status.success())?;
        let tests = xcresult_tests(&serde_json::from_slice(&out.stdout).ok()?, recs);
        (!tests.is_empty()).then(|| json!({"sep": "/", "tests": tests}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eco::testkit::*;
    use crate::eco::xcode_build::generic_for;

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
        _ = std::fs::copy(
            fixture("xcode-user-scheme.xcscheme"),
            schemes.join("CoreTests.xcscheme"),
        )
        .unwrap();
        // A user copy of a shared scheme doesn't list it twice.
        _ = std::fs::copy(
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
        _ = std::fs::copy(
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
}

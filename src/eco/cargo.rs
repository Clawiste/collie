use super::classify::{cargo_status, heuristic, libtest_outcome, plain, waits_for_lock};
use super::{
    Ctx, Ecosystem, Level, Platform, Progress, Resource, Source, Target, Task, only_refused,
    port_need,
};
use crate::daemon::At as _;
use crate::daemon::{coded, inherit_stdio_only};
use crate::logs::Record;
use anyhow::{Result, bail, ensure};
use serde_json::{Value, json};
use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;

type Count = (u64, u64);

/// Cargo's progress bar (`CARGO_TERM_PROGRESS_WHEN=always`), `    Building [=====>   ] 31/126:
/// serde_core, …`, which a pipe gets as `\r`-separated segments ahead of the line that follows it.
/// Returns the newest `Building` count and the line without bar segments or the blanks cargo clears
/// them with: None when nothing is left, `line` itself without bars.
fn cargo_bar(line: &str) -> (Option<Count>, Option<Cow<'_, str>>) {
    let bar = |seg: &str| -> Option<(String, Count)> {
        if !seg.contains(" [") {
            return None;
        }
        let plain_seg = plain(seg);
        let (label, rest) = plain_seg.trim_start().split_once(" [")?;
        let (filled, after) = rest.split_once("] ")?;
        if label.is_empty()
            || !label.chars().all(|ch| ch.is_ascii_alphabetic())
            || !filled.chars().all(|ch| matches!(ch, '=' | '>' | ' '))
        {
            return None;
        }
        if filled.is_empty() && label != "Building" {
            return None;
        }
        let count = after
            .split([':', ' '])
            .next()
            .and_then(|counts| counts.split_once('/'))
            .and_then(|(n, total)| Some((n.parse().ok()?, total.parse().ok()?)))?;
        Some((label.to_owned(), count))
    };
    let (mut count, mut bars, mut kept) = (None, false, vec![]);
    for seg in line.split('\r') {
        match bar(seg) {
            Some((label, counts)) => {
                (count, bars) = ((label == "Building").then_some(counts).or(count), true);
            }
            // `plain`: under `CARGO_TERM_COLOR=always` cargo clears its bar with `\x1b[K`.
            None if !plain(seg).trim().is_empty() => kept.push(seg),
            None => {}
        }
    }
    match (bars, kept.is_empty()) {
        (false, _) => (None, Some(line.into())),
        (true, true) => (count, None),
        (true, false) => (count, Some(kept.join("\n").into())),
    }
}

pub(crate) struct Cargo;

impl Ecosystem for Cargo {
    fn id(&self) -> &'static str {
        "cargo"
    }

    fn detect(&self, dir: &Path) -> Result<Vec<Target>> {
        if !dir.ancestors().any(|ancestor| ancestor.join("Cargo.toml").is_file()) {
            return Ok(vec![]);
        }
        let out = inherit_stdio_only(&mut Command::new("cargo"))
            .args(["metadata", "--format-version", "1", "--no-deps"])
            .current_dir(dir)
            .output()?;
        ensure!(
            out.status.success(),
            "cargo metadata: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
        let metadata: Value = serde_json::from_slice(&out.stdout)?;
        let root = PathBuf::from(metadata.at("workspace_root").as_str().unwrap_or_default());
        let target_dir = metadata.at("target_directory").as_str().map(PathBuf::from);
        let mut targets = vec![];
        for pkg in metadata.at("packages").as_array().into_iter().flatten() {
            for target in pkg["targets"].as_array().into_iter().flatten() {
                let kind = target.at("kind").at(0).as_str().unwrap_or_default();
                if kind == "bin" || kind == "example" {
                    targets.push(Target {
                        name: target.at("name").as_str().unwrap_or_default().into(),
                        ecosystem: self.id().into(),
                        dir: root.clone(),
                        kind: kind.into(),
                        package: pkg["name"].as_str().map(Into::into),
                        needs_port: false,
                        port: None,
                        cargo_target_dir: target_dir.clone(),
                        offload: None,
                        profile: None,
                    });
                }
            }
        }
        // What `cargo test` runs at the root; `-- -p <pkg>` or `-- <filter>` narrows it.
        targets.push(Target {
            name: "cargo test".into(),
            ecosystem: self.id().into(),
            dir: root,
            kind: "test".into(),
            package: None,
            needs_port: false,
            port: None,
            cargo_target_dir: target_dir,
            offload: None,
            profile: None,
        });
        Ok(targets)
    }

    fn needs(&self, target: &Target) -> Vec<Resource> {
        port_need(target)
    }

    fn build(&self, target: &Target, ctx: &Ctx) -> Option<Command> {
        let mut cmd = Command::new("cargo");
        _ = cmd.envs(cargo_progress_env(&ctx.env));
        if target.kind == "test" {
            // The run's args (`-p alpha`, a filter, `-- --nocapture`), so the build compiles only
            // what the run needs; but not `--doc`, which cargo refuses with `--no-run` (doc tests
            // are compiled by the run itself).
            _ = cmd
                .args(["test", "--no-run", "--message-format=json"])
                .args(ctx.args.iter().filter(|arg| *arg != "--doc"))
                .current_dir(&target.dir);
            return Some(cmd);
        }
        _ = cmd.args(["build", "--message-format=json"]);
        if let Some(package) = &target.package {
            _ = cmd.args(["-p", package]);
        }
        _ = cmd
            .args([format!("--{}", target.kind), target.name.clone()])
            .current_dir(&target.dir);
        Some(cmd)
    }

    fn run(&self, target: &Target, _: &Ctx) -> Command {
        if target.kind == "test" {
            // JSON, as the build: the warnings `cargo test` replays then come as JSON lines
            // `classify` can tell apart.
            let mut cmd = Command::new("cargo");
            _ = cmd
                .args(["test", "--no-fail-fast", "--message-format=json"])
                .current_dir(&target.dir);
            return cmd;
        }
        // Not `cargo run`: even with -q it replays cached compiler warnings on stderr, duplicating
        // the build's warn records.
        // ponytail: target dir comes from detect's env, so a caller-set CARGO_TARGET_DIR or a
        // [build] target triple makes this run a stale binary or fail to spawn; take `executable`
        // from the build's compiler-artifact message to fix.
        let dir = target
            .cargo_target_dir
            .clone()
            .unwrap_or_else(|| target.dir.join("target"))
            .join("debug");
        let bin = if target.kind == "example" {
            dir.join("examples").join(&target.name)
        } else {
            dir.join(&target.name)
        };
        let mut cmd = Command::new(bin);
        _ = cmd.current_dir(&target.dir);
        cmd
    }

    fn classify(&self, src: Source, line: &str) -> (Level, String) {
        if src == Source::Stderr && !waits_for_lock(line) {
            let trimmed = line.trim();
            // The targets `cargo test --no-fail-fast` lists under `error: 1 target failed:`.
            if trimmed.starts_with("`--") && trimmed.ends_with('`') {
                return (Level::Error, line.into());
            }
            if cargo_status(&plain(line)) {
                return (Level::Info, line.into());
            }
        }
        let cargo_json = [
            "compiler-message",
            "compiler-artifact",
            "build-script-executed",
            "build-finished",
        ];
        let msg = match serde_json::from_str::<Value>(line) {
            Ok(value)
                if src == Source::Build
                    || cargo_json.contains(&value.at("reason").as_str().unwrap_or_default()) =>
            {
                value
            }
            _ => return (heuristic(src, line), line.into()),
        };
        let (level, text) = match msg.at("reason").as_str().unwrap_or_default() {
            "compiler-message" => {
                let level = match msg.at("message").at("level").as_str().unwrap_or_default() {
                    level_name if level_name.starts_with("error") => Level::Error,
                    "warning" => Level::Warn,
                    _ => Level::Info,
                };
                let rendered = msg.at("message").at("rendered").as_str().unwrap_or_default();
                (level, rendered.trim_end().into())
            }
            "build-finished" => {
                (Level::Info, format!("build finished, success={}", msg.at("success")))
            }
            "compiler-artifact" => (
                Level::Debug,
                format!("compiled {}", msg.at("target").at("name").as_str().unwrap_or_default()),
            ),
            other => (Level::Debug, other.into()),
        };
        // On stdout, warnings are `cargo test` replaying the build's; errors are a real recompile
        // failing (after `-p`, `--features` or an edit), so they keep their level.
        (
            if src == Source::Build || level == Level::Error {
                level
            } else {
                Level::Debug
            },
            text,
        )
    }

    fn results(&self, target: &Target, _: &Ctx, recs: &[(String, Record)]) -> Option<Value> {
        let tests = cargo_tests(recs);
        (target.kind == "test" && !tests.is_empty()).then(|| json!({"sep": "::", "tests": tests}))
    }

    /// Filters after the first `--`.
    fn select(
        &self,
        target: &Target,
        ids: &[String],
        mut args: Vec<String>,
    ) -> Result<Vec<String>> {
        if target.kind != "test" {
            bail!(coded("bad_request", only_refused(target)));
        }
        if !args.iter().any(|arg| arg == "--") {
            args.push("--".into());
        }
        // ponytail: libtest filters by substring, in every test binary and the doc tests: a group
        // (`tests::`) also matches `other::tests::x`, and `--exact` holds for all filters, so a mix
        // with a group runs without it.
        args.extend(ids.iter().cloned());
        if !ids.iter().any(|id| id.ends_with("::")) {
            args.push("--exact".into());
        }
        Ok(args)
    }

    fn outcome(&self, line: &str) -> Option<&'static str> {
        libtest_outcome(&plain(line))
    }

    fn progress<'line>(
        &self,
        line: &'line str,
        progress: &mut Option<Progress>,
    ) -> Option<Cow<'line, str>> {
        let (count, kept) = cargo_bar(line);
        if let Some((done, total)) = count {
            *progress = Some(Progress {
                done,
                total: Some(total),
                unit: "crates",
                ..Default::default()
            });
        }
        let build_over = kept
            .as_deref()
            .is_some_and(|kept_line| plain(kept_line).trim_start().starts_with("Finished "));
        if build_over {
            *progress = None;
        }
        kept
    }

    /// Never: its build's diagnostics come whole, from JSON.
    fn continues(&self, _: &str, _: &str) -> bool {
        false
    }
}

/// Env that makes cargo print its progress bar into collie's pipe, unless the caller's `env` sets
/// its own.
pub(crate) fn cargo_progress_env(
    env: &HashMap<String, String>,
) -> Vec<(&'static str, &'static str)> {
    if env.contains_key("CARGO_TERM_PROGRESS_WHEN") {
        vec![]
    } else {
        vec![
            ("CARGO_TERM_PROGRESS_WHEN", "always"),
            ("CARGO_TERM_PROGRESS_WIDTH", "100"),
        ]
    }
}

/// libtest's `test <path> ... ok|FAILED|ignored` lines on stdout, each failure with the location
/// and message its `---- <path> stdout ----` block's panic gives. Stable libtest prints no
/// durations (its JSON output needs nightly).
pub(super) fn cargo_tests(recs: &[(String, Record)]) -> Vec<Value> {
    let lines: Vec<(&str, String)> = recs
        .iter()
        .filter(|(_, record)| record.source == Source::Stdout)
        .map(|(cursor, record)| (cursor.as_str(), plain(&record.line)))
        .collect();
    let mut tests: Vec<Value> = vec![];
    let mut captured: Option<&str> = None;
    for (index, (cursor, line)) in lines.iter().enumerate() {
        let trimmed = line.trim_end();
        if let (Some(status), Some((path, _))) = (
            libtest_outcome(trimmed),
            trimmed.strip_prefix("test ").and_then(|rest| rest.rsplit_once(" ... ")),
        ) {
            // ponytail: the same path in two test binaries (or as a doc test) is one entry, a
            // failure winning
            match tests.iter_mut().find(|test| test.at("id") == path) {
                Some(test) if status == "failed" => *test.at_mut("status") = status.into(),
                Some(_) => {}
                None => tests.push(json!({
                    "id": path, "name": path.rsplit("::").next(), "status": status,
                    "duration_ms": null, "failure": null
                })),
            }
        } else if let Some(path) =
            trimmed.strip_prefix("---- ").and_then(|rest| rest.strip_suffix(" stdout ----"))
        {
            captured = Some(path);
        } else if let (Some(path), Some((_, panic_at))) =
            (captured, trimmed.split_once(" panicked at "))
        {
            // `src/lib.rs:15:9:`, the message on the next line.
            let (at, joined_message) = panic_at
                .split_once('\n')
                .map_or((panic_at, None), |(at, rest)| (at, rest.lines().next()));
            let mut loc = at.trim_end_matches(':').rsplitn(3, ':').skip(1);
            let (line_no, file) = (loc.next().and_then(|n| n.parse::<u64>().ok()), loc.next());
            let message = joined_message
                .or_else(|| lines.get(index.saturating_add(1)).map(|(_, next)| next.as_str()))
                .map(str::trim);
            if let Some(test) = tests.iter_mut().find(|test| test.at("id") == path) {
                *test.at_mut("failure") =
                    json!({"message": message, "file": file, "line": line_no, "cursor": cursor});
            }
            captured = None;
        }
    }
    tests
}

/// A task or exec that runs cargo (`runs_cargo`): a `Task` that also reads cargo's progress bar.
/// Its own type so that no other command's lines go through `cargo_bar`.
pub(crate) struct CargoTool;

impl Ecosystem for CargoTool {
    fn id(&self) -> &'static str {
        Task.id()
    }

    fn detect(&self, dir: &Path) -> Result<Vec<Target>> {
        Task.detect(dir)
    }

    fn needs(&self, target: &Target) -> Vec<Resource> {
        Task.needs(target)
    }

    fn build(&self, target: &Target, ctx: &Ctx) -> Option<Command> {
        Task.build(target, ctx)
    }

    fn run(&self, target: &Target, ctx: &Ctx) -> Command {
        Task.run(target, ctx)
    }

    /// Cargo's: its status lines (`Compiling`, `Finished`) come on stderr. Its
    /// `--message-format=json` lines are its build's, not a test run replaying them (an exec has no
    /// build of its own), so their warnings stay warnings.
    fn classify(&self, src: Source, line: &str) -> (Level, String) {
        let source = if src == Source::Stdout && line.starts_with("{\"reason\":") {
            Source::Build
        } else {
            src
        };
        Cargo.classify(source, line)
    }

    fn outcome(&self, line: &str) -> Option<&'static str> {
        Task.outcome(line)
    }

    fn progress<'line>(
        &self,
        line: &'line str,
        progress: &mut Option<Progress>,
    ) -> Option<Cow<'line, str>> {
        Cargo.progress(line, progress)
    }

    fn continues(&self, open: &str, line: &str) -> bool {
        Task.continues(open, line)
    }

    fn platform(&self) -> Option<&'static dyn Platform> {
        Task.platform()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eco::detect_all;
    use crate::eco::testkit::*;

    #[test]
    fn cargo_detects_bins_and_examples() {
        let mut names: Vec<_> = detect_all(&fixture("cargo-ws"))
            .unwrap()
            .into_iter()
            .map(|target| (target.name, target.kind))
            .collect();
        names.sort();
        let want = [
            ("alpha", "bin"),
            ("beta", "bin"),
            ("cargo test", "test"),
            ("demo", "example"),
            ("lint", "task"),
        ];
        assert_eq!(names, want.map(|(n, kind)| (n.into(), kind.into())));
    }

    #[test]
    fn cargo_test_reports_failures_as_errors_and_no_replayed_warnings() {
        let target = detect_all(&fixture("cargo-tests"))
            .unwrap()
            .into_iter()
            .find(|target| target.kind == "test")
            .unwrap();
        assert_eq!(
            (target.name.as_str(), target.dir.clone()),
            ("cargo test", fixture("cargo-tests"))
        );
        let build = Cargo.build(&target, &Ctx::default()).unwrap();
        assert_eq!(
            build.get_args().collect::<Vec<_>>(),
            ["test", "--no-run", "--message-format=json"]
        );
        assert_eq!(classified(&Cargo, build).1, Some(0_i32));
        let args: Vec<String> =
            ["-p", "cargo-tests", "passes", "--", "--nocapture"].map(String::from).into();
        let narrowed =
            Cargo.build(&target, &Ctx { args: args.clone(), ..Default::default() }).unwrap();
        assert_eq!(
            narrowed.get_args().skip(3).map(|arg| arg.to_string_lossy()).collect::<Vec<_>>(),
            args,
            "the run's args narrow the build too"
        );
        assert_eq!(
            classified(&Cargo, narrowed).1,
            Some(0_i32),
            "cargo takes a filter and `-- \u{2026}` with --no-run"
        );
        let doc = Cargo
            .build(
                &target,
                &Ctx {
                    args: vec!["--doc".into()],
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(
            classified(&Cargo, doc).1,
            Some(0_i32),
            "--doc is the run's alone: cargo refuses it with --no-run"
        );
        let beta = detect_all(&fixture("cargo-ws"))
            .unwrap()
            .into_iter()
            .find(|candidate| candidate.name == "beta")
            .unwrap();
        assert!(
            !Cargo
                .build(&beta, &Ctx { args, ..Default::default() })
                .unwrap()
                .get_args()
                .any(|arg| arg == "passes"),
            "other kinds: run only"
        );
        let (recs, code) = classified(&Cargo, Cargo.run(&target, &Ctx::default()));
        assert_eq!(code, Some(101_i32));
        let errors: Vec<&str> = recs
            .iter()
            .filter(|(level, _)| *level == Level::Error)
            .map(|(_, text)| text.as_str())
            .collect();
        for want in [
            "test tests::fails ... FAILED",
            "panicked at src/lib.rs:15:9:",
            "test result: FAILED. 1 passed; 1 failed; 1 ignored",
            "`--lib`",
        ] {
            assert!(errors.iter().any(|err| err.contains(want)), "{want} not in {errors:#?}");
        }
        // A lock wait is a real warning: parallel tests' cargo calls share target/fixtures and the
        // package cache.
        assert!(
            !recs.iter().any(|(level, text)| *level == Level::Warn && !waits_for_lock(text)),
            "the replayed unused-variable warning, cargo's status lines: {recs:#?}"
        );
        assert!(
            recs.iter()
                .any(|(level, text)| *level == Level::Debug && text.contains("unused variable")),
            "replayed as debug"
        );
        let mut filtered = Cargo.run(&target, &Ctx::default());
        _ = filtered.arg("passes");
        assert_eq!(classified(&Cargo, filtered).1, Some(0_i32), "a filter narrows the run");
    }

    #[test]
    fn cargo_classifies_a_recompile_and_a_bins_lines_in_the_run() {
        let rerun = |level: &str| {
            format!(
                concat!(
                    r#"{{"reason":"compiler-message","#,
                    r#""message":{{"level":"{level}","rendered":"{level}: x"}}}}"#
                ),
                level = level
            )
        };
        assert_eq!(
            Cargo.classify(Source::Stdout, &rerun("error")).0,
            Level::Error,
            "a recompile in the run phase failing"
        );
        assert_eq!(Cargo.classify(Source::Stdout, &rerun("warning")).0, Level::Debug);
        assert_eq!(
            Cargo.classify(Source::Stderr, "       Error bind failed").0,
            Level::Error,
            "a bin's own line in cargo's layout"
        );
        assert_eq!(
            Cargo
                .classify(Source::Stderr, "    Blocking waiting for file lock on build directory")
                .0,
            Level::Warn
        );
    }

    #[test]
    fn cargo_results_come_from_the_runs_stdout() {
        let target = detect_all(&fixture("cargo-tests"))
            .unwrap()
            .into_iter()
            .find(|target| target.kind == "test")
            .unwrap();
        let out = Cargo
            .run(&target, &Ctx::default())
            .env("CARGO_TARGET_DIR", concat!(env!("CARGO_MANIFEST_DIR"), "/target/fixtures"))
            .output()
            .unwrap();
        let recs: Vec<(String, Record)> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .enumerate()
            .map(|(i, line)| {
                (
                    format!("p@{i}"),
                    Record {
                        ts: 0,
                        source: Source::Stdout,
                        level: Cargo.classify(Source::Stdout, line).0,
                        line: line.into(),
                    },
                )
            })
            .collect();
        let results = Cargo.results(&target, &Ctx::default(), &recs).unwrap();
        assert_eq!(results["sep"], "::");
        let tests = results["tests"].as_array().unwrap();
        let by = |id: &str| {
            tests
                .iter()
                .find(|test| test["id"] == id)
                .unwrap_or_else(|| panic!("{id} in {tests:#?}"))
        };
        assert_eq!(
            (&by("tests::passes")["status"], &by("tests::ignored")["status"]),
            (&"passed".into(), &"skipped".into())
        );
        let fails = by("tests::fails");
        assert_eq!(
            (&fails["status"], &fails["name"], &fails["duration_ms"]),
            (&"failed".into(), &"fails".into(), &Value::Null)
        );
        let failure = &fails["failure"];
        assert_eq!(
            (&failure["file"], &failure["line"], &failure["message"]),
            (&"src/lib.rs".into(), &15_i32.into(), &"assertion `left == right` failed".into())
        );
        let panic = recs
            .iter()
            .find(|(cursor, _)| failure["cursor"] == cursor.as_str())
            .map(|(_, record)| record.line.as_str());
        assert!(
            panic.is_some_and(|line| line.contains("panicked at src/lib.rs:15:9:")),
            "the cursor is the panic's record: {panic:?}"
        );
        assert_eq!(tests.len(), 3);
    }

    #[test]
    fn cargo_build_warning_is_a_build_warn_record() {
        let target = detect_all(&fixture("cargo-ws"))
            .unwrap()
            .into_iter()
            .find(|target| target.name == "beta")
            .unwrap();
        let out = Cargo
            .build(&target, &Ctx::default())
            .unwrap()
            .env("CARGO_TARGET_DIR", concat!(env!("CARGO_MANIFEST_DIR"), "/target/fixtures"))
            .output()
            .unwrap();
        let levels: Vec<_> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|line| Cargo.classify(Source::Build, line))
            .collect();
        assert!(
            levels
                .iter()
                .any(|(level, text)| *level == Level::Warn && text.contains("unused variable")),
            "{levels:?}"
        );
    }

    #[test]
    fn a_cargo_execs_status_lines_are_info_and_its_diagnostics_keep_their_level() {
        let level = |line: &str| CargoTool.classify(Source::Stderr, line).0;
        for line in [
            "   Compiling collie v0.1.0 (/x/collie)",
            "    Checking serde v1.0.229",
            " Documenting collie v0.1.0 (/x/collie)",
            "    Finished `dev` profile [unoptimized + debuginfo] target(s) in 4.20s",
            "     Running unittests src/main.rs (target/debug/deps/collie-0123abcd)",
            "  Executable unittests src/main.rs (target/debug/deps/collie-0123abcd)",
            "   Generated /x/target/doc/collie/index.html",
            "   Packaging collie v0.1.0 (/x/collie)",
            "  Installing /x/.cargo/bin/collie",
            "     Removed 1234 files, 1.2GiB total",
            "\x1b[1m\x1b[92m   Compiling\x1b[0m collie v0.1.0 (/x/collie)",
        ] {
            assert_eq!(level(line), Level::Info, "{line:?}");
        }
        assert_eq!(level("warning: unused variable: `x`"), Level::Warn);
        assert_eq!(level("    Blocking waiting for file lock on build directory"), Level::Warn);
        assert_eq!(level("error[E0425]: cannot find value `x` in this scope"), Level::Error);
        assert_eq!(level("error: test failed, to rerun pass `--lib`"), Level::Error);
        assert_eq!(
            CargoTool
                .classify(Source::Stdout, "test validation_error::rejects_empty ... ok")
                .0,
            Level::Info
        );
        let json = concat!(
            r#"{"reason":"compiler-message","#,
            r#""message":{"level":"warning","rendered":"warning: unused variable: `x`"}}"#
        );
        assert_eq!(
            CargoTool.classify(Source::Stdout, json),
            (Level::Warn, "warning: unused variable: `x`".into()),
            "`--message-format=json`: no test run replays it"
        );
        assert_eq!(
            Cargo.classify(Source::Stdout, json).0,
            Level::Debug,
            "a test target's run replays its build's"
        );
    }

    #[test]
    fn cargo_run_does_not_replay_build_warnings() {
        let mut target = detect_all(&fixture("cargo-ws"))
            .unwrap()
            .into_iter()
            .find(|target| target.name == "beta")
            .unwrap();
        // Its own target dir: another test's concurrent build of beta in target/fixtures can
        // replace the binary while this one spawns it (seen as NotFound).
        let target_dir = concat!(env!("CARGO_MANIFEST_DIR"), "/target/fixtures-run");
        assert!(
            Cargo
                .build(&target, &Ctx::default())
                .unwrap()
                .env("CARGO_TARGET_DIR", target_dir)
                .output()
                .unwrap()
                .status
                .success()
        );
        target.cargo_target_dir = Some(target_dir.into());
        let out = Cargo.run(&target, &Ctx::default()).output().unwrap();
        assert_eq!(
            (&*String::from_utf8_lossy(&out.stdout), &*String::from_utf8_lossy(&out.stderr)),
            ("beta\n", "")
        );
    }

    #[test]
    fn cargos_bar_counts_crates_and_stays_out_of_the_log() {
        let mut progress = None;
        // As collie records it from cargo 1.96 with `CARGO_TERM_PROGRESS_WHEN=always`.
        let mixed = "    Building [=====>                    ] 31/126: serde_core, \
                    parking_lot_core(build), itertools,\u{2026}\r   Compiling smallvec v1.16.4";
        assert_eq!(
            Cargo.progress(mixed, &mut progress).as_deref(),
            Some("   Compiling smallvec v1.16.4"),
            "the text after the bar stays"
        );
        let pr = progress.clone().unwrap();
        assert_eq!(
            (pr.done, pr.total, pr.unit, pr.estimated, pr.targets),
            (31, Some(126), "crates", false, None)
        );
        let only = "    Building [======>                   ] 40/126: a\
                    \r    Building [=======>                  ] 52/126: b\r                    ";
        assert_eq!(
            Cargo.progress(only, &mut progress),
            None,
            "bars and cargo's clearing blanks alone: dropped"
        );
        assert_eq!(progress.as_ref().unwrap().done, 52, "the newest count");
        let line = "   Compiling smallvec v1.16.4";
        assert!(
            matches!(
                Cargo.progress(line, &mut progress),
                Some(Cow::Borrowed(kept)) if kept == line
            ),
            "a line without a bar is untouched"
        );
        let coloured = "\x1b[1m\x1b[36m    Building\x1b[0m [=>  ] 3/9: x\r\x1b[K";
        assert_eq!(
            CargoTool.progress(coloured, &mut progress),
            None,
            "coloured, with its clearing escape, for an exec of cargo"
        );
        assert_eq!(progress.as_ref().unwrap().done, 3);
        let mut other = None;
        assert_eq!(
            Task.progress(coloured, &mut other).as_deref(),
            Some(coloured),
            "another exec's lines are all kept"
        );
        for bracketed in [
            "Warning [] cache miss",
            "TODO [ ] finish",
            "Notes [==] 3 left",
        ] {
            assert_eq!(
                Cargo.progress(bracketed, &mut other).as_deref(),
                Some(bracketed),
                "no `n/m` count: no bar"
            );
        }
        assert!(other.is_none());
        let finished = "    Finished `dev` profile [unoptimized + debuginfo] target(s) in 3.82s";
        assert_eq!(Cargo.progress(finished, &mut progress).as_deref(), Some(finished));
        assert!(
            progress.is_none(),
            "the build is over: no progress for what an exec runs after it"
        );
        let mut none = None;
        assert_eq!(
            Cargo.progress("a [b] c\rd", &mut none).as_deref(),
            Some("a [b] c\rd"),
            "no bar: kept whole, \\r and all"
        );
        assert!(none.is_none());
    }
}

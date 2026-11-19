use super::cargo::cargo_tests;
use super::classify::{
    heuristic, libtest_outcome, panicked, place, plain, round_u64, rustc_continues, tap_outcome,
    xctest_outcome,
};
use super::config::config;
use super::xcode::{boot_first, failing};
use super::{
    Cargo, Ctx, Ecosystem, Ios, Level, Platform, Resource, Source, Target, Xcode, port_need,
};
use crate::logs::Record;
use anyhow::{Context as _, Result};
use serde_json::{Value, json};
use std::path::Path;
use std::process::Command;

/// `XCTest`'s `Test Case '-[Mod.Class test]' passed (0.001 seconds).` and Swift Testing's `✔ Test
/// adds() passed after 0.001 seconds.` lines (`xctest_outcome`), for a command with no result
/// bundle (an exec's `xcodebuild test`, `tuist test`). An `XCTest` case's id is `Mod/Class/test()`,
/// as the result bundle names it; a Swift Testing test's is its printed name, the console naming no
/// suite. A failure is the first other error record naming the test.
fn console_xctests(recs: &[(String, Record)]) -> Vec<Value> {
    let lines: Vec<(&str, Level, String)> = recs
        .iter()
        .filter(|(_, r)| r.source != Source::Build)
        .map(|(c, r)| (c.as_str(), r.level, plain(&r.line)))
        .collect();
    let mut tests = vec![];
    for (_, _, l) in &lines {
        let l = l.lines().next().unwrap_or_default().trim();
        let Some(status) = xctest_outcome(l) else {
            continue;
        };
        let (id, name, needle, secs) = if let Some((case, after)) =
            l.strip_prefix("Test Case '").and_then(|r| r.split_once("' "))
        {
            let inner = case.strip_prefix("-[").and_then(|c| c.strip_suffix(']')).unwrap_or(case);
            let (class, method) =
                inner.split_once(' ').or_else(|| inner.rsplit_once('.')).unwrap_or(("", inner));
            let secs = after.split_once('(').and_then(|(_, s)| s.split(' ').next());
            (
                format!("{}/{method}()", class.replace('.', "/")),
                format!("{method}()"),
                case.to_owned(),
                secs,
            )
        } else {
            let rest = l.split_once(" Test ").map_or(l, |(_, r)| r);
            let ends = [" passed after ", " failed after ", " skipped: \""];
            let Some((printed, after)) = ends
                .iter()
                .find_map(|e| rest.split_once(e))
                .or_else(|| Some((rest.strip_suffix(" skipped.")?, "")))
            else {
                continue;
            };
            let name = printed.trim_matches('"');
            (
                name.to_owned(),
                name.to_owned(),
                format!("Test {printed} recorded an issue at "),
                after.split(' ').next(),
            )
        };
        let failure = lines
            .iter()
            .filter(|_| status == "failed")
            .find(|(_, lv, r)| {
                *lv == Level::Error
                    && !r.trim_start().starts_with("Test Case '")
                    && r.contains(&needle)
            })
            .map(|(c, _, r)| {
                let r = r.lines().next().unwrap_or_default().trim();
                let (file, line, message) = if let Some((file, line, _, message)) =
                    r.split_once(" recorded an issue at ").and_then(|(_, at)| place(at))
                {
                    (file, Some(line), message)
                } else {
                    let (at, message) = r.split_once(": error: ").unwrap_or(("", r));
                    let (file, line) =
                        at.rsplit_once(':').map_or((at, None), |(f, n)| (f, n.parse::<u64>().ok()));
                    (
                        file,
                        line,
                        message
                            .strip_prefix(needle.as_str())
                            .map_or(message, |m| m.trim_start().trim_start_matches(':')),
                    )
                };
                json!({
                    "message": message.trim(),
                    "file": (!file.is_empty()).then_some(file),
                    "line": line,
                    "cursor": c
                })
            });
        let ms = secs.and_then(|s| s.parse::<f64>().ok()).and_then(|s| round_u64(s * 1000.0));
        tests.push(json!({
            "id": id, "name": name, "status": status, "duration_ms": ms, "failure": failure
        }));
    }
    tests
}

/// node:test's TAP lines (`tap_outcome`), each test with the `duration_ms` and failure of the YAML
/// block under it; its id is its `# Subtest:` path, joined by ` > `. A suite's own line (`type:
/// 'suite'` in its block) is left out.
fn tap_tests(recs: &[(String, Record)]) -> Vec<Value> {
    let lines: Vec<(&str, String)> = recs
        .iter()
        .filter(|(_, r)| r.source == Source::Stdout)
        .flat_map(|(c, r)| {
            plain(&r.line).lines().map(|l| (c.as_str(), l.to_owned())).collect::<Vec<_>>()
        })
        .collect();
    let (mut path, mut tests): (Vec<(usize, String)>, Vec<Value>) = (vec![], vec![]);
    for (k, (cursor, l)) in lines.iter().enumerate() {
        let (indent, t) = (l.len().saturating_sub(l.trim_start().len()), l.trim());
        if let Some(name) = t.strip_prefix("# Subtest: ") {
            path.push((indent, name.into()));
            continue;
        }
        let Some(status) = tap_outcome(t) else {
            continue;
        };
        path.retain(|(i, _)| *i <= indent);
        let own = path.pop_if(|(i, _)| *i == indent).map(|(_, n)| n);
        let name = own.unwrap_or_else(|| {
            t.split_once(" - ")
                .map_or("", |(_, n)| n)
                .split(" # ")
                .next()
                .unwrap_or_default()
                .into()
        });
        let opened = lines.get(k.saturating_add(1)).is_some_and(|(_, next)| next.trim() == "---");
        let block: Vec<&str> = lines
            .iter()
            .skip(k.saturating_add(1))
            .map(|(_, below)| below.trim())
            .take_while(|below| opened && *below != "...")
            .collect();
        if block.contains(&"type: 'suite'") {
            continue;
        }
        let field = |key: &str| {
            block.iter().find_map(|row| row.strip_prefix(key)).map(|v| v.trim_matches('\''))
        };
        let ms = field("duration_ms: ").and_then(|v| v.parse::<f64>().ok()).and_then(round_u64);
        let failure = (status == "failed").then(|| {
            let at = field("location: ").and_then(place);
            // `error: |-` (an assertion's message) starts a block: its first line.
            let message = field("error: ").map(|v| {
                if v.starts_with(['|', '>']) {
                    block
                        .iter()
                        .skip_while(|row| !row.starts_with("error: "))
                        .nth(1)
                        .copied()
                        .unwrap_or_default()
                } else {
                    v
                }
            });
            json!({
                "message": message,
                "file": at.map(|(f, ..)| f),
                "line": at.map(|(_, line, ..)| line),
                "cursor": cursor
            })
        });
        let id = path
            .iter()
            .map(|(_, n)| n.as_str())
            .chain([name.as_str()])
            .collect::<Vec<_>>()
            .join(" > ");
        tests.push(json!({
            "id": id, "name": name, "status": status, "duration_ms": ms, "failure": failure
        }));
    }
    tests
}

/// Tasks declared in `collie.toml` (`[tasks.<name>] cmd = "…"`, kind `task`), and `exec`'s ad hoc
/// commands (kind `exec`, never detected: the daemon builds the target, and the command arrives as
/// the run args).
pub(crate) struct Task;

impl Ecosystem for Task {
    fn id(&self) -> &'static str {
        "task"
    }

    fn detect(&self, dir: &Path) -> Result<Vec<Target>> {
        let Some(root) = dir.ancestors().find(|d| d.join("collie.toml").is_file()) else {
            return Ok(vec![]);
        };
        Ok(config(root)?
            .tasks
            .into_iter()
            .map(|(name, def)| Target {
                name,
                ecosystem: self.id().into(),
                dir: root.into(),
                kind: "task".into(),
                package: None,
                needs_port: false,
                port: None,
                cargo_target_dir: None,
                offload: def.offload,
            })
            .collect())
    }

    fn needs(&self, t: &Target) -> Vec<Resource> {
        port_need(t)
    }

    fn build(&self, _: &Target, _: &Ctx) -> Option<Command> {
        None
    }

    fn run(&self, t: &Target, ctx: &Ctx) -> Command {
        // The daemon appends the run args, which `sh` passes to the line as "$@": at its end, or as
        // exec's whole command.
        let line = match t.kind.as_str() {
            "exec" => Ok("exec".to_owned()),
            _ => config(&t.dir).and_then(|c| {
                c.tasks
                    .get(&t.name)
                    .map(|d| d.cmd.trim_end().to_owned())
                    .with_context(|| format!("no task {} in collie.toml", t.name))
            }),
        };
        let line = match line {
            Ok(l) => l,
            Err(e) => return failing(&e),
        };
        let mut cmd = Command::new("sh");
        _ = cmd.args(["-c", &format!("{line} \"$@\""), "sh"]).current_dir(&t.dir);
        boot_first(ctx, cmd)
    }

    fn classify(&self, src: Source, line: &str) -> (Level, String) {
        (heuristic(src, line), line.into())
    }

    /// A task's command can be any runner's, behind any wrapper (`mise run test`, `sh -c …`): each
    /// format's lines are distinct, so `cargo test`'s, `xcodebuild test`'s, Swift Testing's and
    /// node:test's all count.
    fn outcome(&self, line: &str) -> Option<&'static str> {
        Cargo
            .outcome(line)
            .or_else(|| Xcode.outcome(line))
            .or_else(|| tap_outcome(&plain(line)))
    }

    /// As `outcome`, any runner's, from its lines: libtest's, `XCTest`'s and Swift Testing's,
    /// node:test's; the `sep` of the first that has any.
    // ponytail: one `sep` per run, so in an exec that runs two of them the others' ids group by the
    // first's; a `sep` per test needs `save_results`' paths and the Tests tree (tui `level`) to
    // read it.
    fn results(&self, _: &Target, _: &Ctx, recs: &[(String, Record)]) -> Option<Value> {
        let runs = [
            ("::", cargo_tests(recs)),
            ("/", console_xctests(recs)),
            (" > ", tap_tests(recs)),
        ];
        let sep = runs.iter().find(|(_, tests)| !tests.is_empty())?.0;
        Some(json!({
            "sep": sep,
            "tests": runs.into_iter().flat_map(|(_, tests)| tests).collect::<Vec<_>>()
        }))
    }

    /// As `outcome`, any runner's: `swift build` and `swift test` (not xcodebuild, so not
    /// `XcodeTool`) print swiftc's grouped diagnostics, `cargo build` rustc's human-readable ones,
    /// and a Rust panic its message: to a blank line, its `note: …`, or what libtest prints next.
    // ponytail: a blank line inside a record is held back until the line after it, which is what
    // this sees; a binary's output after its second panic (which prints no `note:`) joins it until
    // 200 ms pass without a line.
    fn continues(&self, open: &str, line: &str) -> bool {
        let p = plain(line);
        let t = p.trim_start();
        let next = [
            "note: ",
            "---- ",
            "failures:",
            "successes:",
            "test result: ",
        ]
        .iter()
        .any(|s| t.starts_with(s))
            || libtest_outcome(t).is_some()
            || panicked(t);
        rustc_continues(line)
            || Xcode.continues(open, line)
            || (panicked(open) && !t.is_empty() && !next)
    }

    /// Used only by `--sim` and `--physical`, which lease iOS devices.
    fn platform(&self) -> Option<&'static dyn Platform> {
        Some(&Ios)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eco::testkit::*;
    use crate::eco::{CargoTool, Node, XcodeTool, detect_all};

    #[test]
    fn tasks_pass_run_args_to_the_line_and_exec_runs_them_whole() {
        let lint = detect_all(&fixture("cargo-ws/alpha"))
            .unwrap()
            .into_iter()
            .find(|t| t.name == "lint")
            .unwrap();
        assert_eq!((lint.ecosystem.as_str(), lint.dir.clone()), ("task", fixture("cargo-ws")));
        let out = |t: &Target, args: &[&str]| {
            String::from_utf8(Task.run(t, &Ctx::default()).args(args).output().unwrap().stdout)
                .unwrap()
        };
        assert_eq!(out(&lint, &["x y", "$HOME"]), "a#b|c=d|x y|$HOME|");
        let exec = Target {
            kind: "exec".into(),
            name: "printf %s".into(),
            ..lint.clone()
        };
        assert_eq!(out(&exec, &["printf", "%s-", "a b", ";"]), "a b-;-");
        let gone = Target { name: "gone".into(), ..lint };
        let err = Task.run(&gone, &Ctx::default()).output().unwrap();
        assert_eq!(
            String::from_utf8_lossy(&err.stderr),
            "collie: error: no task gone in collie.toml\n"
        );
    }

    #[test]
    fn an_execs_tests_count_from_its_output_whatever_wraps_the_runner() {
        let lines = [
            ("test validation_error::rejects_empty ... ok", Some("passed")),
            ("test tests::fails ... FAILED", Some("failed")),
            (
                "Test Case '-[SumTests.SumXCTests testAdds]' passed (0.001 seconds).",
                Some("passed"),
            ),
            ("✔ Test adds() passed after 0.001 seconds.", Some("passed")),
            ("✘ Test failsHere() failed after 0.002 seconds with 1 issue.", Some("failed")),
            ("➜ Test later() skipped.", Some("skipped")),
            // Swift 6.4's `swift test` on macOS, piped.
            ("􁁛  Test passes() passed after 0.001 seconds.", Some("passed")),
            ("􀙟  Test skipped() skipped.", Some("skipped")),
            ("􀙟  Test skippedWithReason() skipped: \"not yet\"", Some("skipped")),
            ("􁁛  Test run with 3 tests in 0 suites passed after 0.001 seconds.", None),
            ("􀟈  Test run started.", None),
            // node:test piped (TAP).
            ("ok 1 - adds", Some("passed")),
            ("not ok 2 - fails", Some("failed")),
            ("    ok 1 - a subtest", Some("passed")),
            ("ok 3 - later # SKIP not yet", Some("skipped")),
            ("not ok 2 - later # TODO", Some("skipped")),
            ("ok 1 - handles \\# skip-list", Some("passed")),
            ("ok 4", Some("passed")),
            ("ok", None),
            ("ok then", None),
            ("ok 12ms", None),
            ("1..4", None),
            ("# pass 3", None),
            ("test result: ok. 1 passed; 0 failed", None),
        ];
        let all: [&dyn Ecosystem; 4] = [&Task, &CargoTool, &XcodeTool, &Node];
        for (l, want) in lines {
            for e in all {
                assert_eq!(e.outcome(l), want, "{l}");
            }
        }
    }

    fn exec_records(text: &str) -> Vec<(String, Record)> {
        let lines: Vec<&str> = text.lines().collect();
        let grouped = crate::daemon::group(&lines, |h, l| Task.continues(h, l));
        grouped
            .into_iter()
            .enumerate()
            .map(|(i, line)| {
                (
                    format!("p@{i}"),
                    Record {
                        ts: 0,
                        source: Source::Stdout,
                        level: Task
                            .classify(Source::Stdout, line.lines().next().unwrap_or_default())
                            .0,
                        line,
                    },
                )
            })
            .collect()
    }

    fn exec_target() -> Target {
        Target {
            name: "test".into(),
            ecosystem: "task".into(),
            dir: "/w".into(),
            kind: "exec".into(),
            package: None,
            needs_port: false,
            port: None,
            cargo_target_dir: None,
            offload: None,
        }
    }

    fn ids(v: &Value) -> Vec<(String, String)> {
        v["tests"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| {
                (t["id"].as_str().unwrap().to_owned(), t["status"].as_str().unwrap().to_owned())
            })
            .collect()
    }

    fn pair(id: &str, status: &str) -> (String, String) {
        (id.to_owned(), status.to_owned())
    }

    fn exec_results(recs: &[(String, Record)]) -> Value {
        Task.results(&exec_target(), &Ctx::default(), recs).unwrap()
    }

    fn assert_xcodebuild_results() {
        let xcode =
            exec_records(&std::fs::read_to_string(fixture("xcodebuild-test-fail.txt")).unwrap());
        let v = exec_results(&xcode);
        let want = [
            ("SumTests/SumXCTests/testAdds()", "passed"),
            ("SumTests/SumXCTests/testFails()", "failed"),
            ("addsSwiftTesting()", "passed"),
            ("failsSwiftTesting()", "failed"),
        ];
        assert_eq!((&v["sep"], ids(&v)), (&json!("/"), want.map(|(i, s)| pair(i, s)).to_vec()));
        let by = |id: &str| {
            v["tests"].as_array().unwrap().iter().find(|t| t["id"] == id).unwrap().clone()
        };
        let (xc, st) = (by("SumTests/SumXCTests/testFails()"), by("failsSwiftTesting()"));
        assert_eq!(
            (
                &xc["duration_ms"],
                &xc["failure"]["file"],
                &xc["failure"]["line"],
                &xc["failure"]["message"]
            ),
            (
                &json!(1_194_i32),
                &json!("/tmp/xfail/Tests/SumTests/SumTests.swift"),
                &json!(10_i32),
                &json!("")
            ),
            "`XCTFail()`: no message"
        );
        assert_eq!(
            (
                &st["duration_ms"],
                &st["failure"]["file"],
                &st["failure"]["line"],
                &st["failure"]["message"]
            ),
            (
                &json!(17_i32),
                &json!("SumTests.swift"),
                &json!(6_i32),
                &json!("Expectation failed: Sum.add(1, 2) == 4")
            )
        );
    }

    #[test]
    fn an_execs_results_come_from_its_runners_lines_and_a_panic_keeps_its_message() {
        let recs = exec_records;
        let exec = exec_target();
        let results =
            |records: &[(String, Record)]| Task.results(&exec, &Ctx::default(), records).unwrap();

        let cargo = include_str!("../../tests/fixtures/exec-cargo-test.txt");
        let cargo = recs(cargo);
        let panic = cargo
            .iter()
            .find(|(_, r)| r.line.starts_with("thread "))
            .map(|(_, r)| r)
            .unwrap();
        assert_eq!(
            (panic.level, panic.line.lines().count()),
            (Level::Error, 4),
            "the header with its message, not the note: {cargo:#?}"
        );
        let v = results(&cargo);
        assert_eq!(
            (&v["sep"], ids(&v)),
            (
                &json!("::"),
                vec![
                    pair("tests::passes", "passed"),
                    pair("tests::fails", "failed")
                ]
            )
        );
        let f = &v["tests"][1]["failure"];
        assert_eq!(
            (&f["file"], &f["line"], &f["message"]),
            (&json!("src/lib.rs"), &json!(15_i32), &json!("assertion `left == right` failed")),
            "from the joined record"
        );

        assert_xcodebuild_results();

        let tap = include_str!("../../tests/fixtures/exec-node-tap.txt");
        let tap_results = results(&recs(tap));
        assert_eq!(
            (&tap_results["sep"], ids(&tap_results)),
            (
                &json!(" > "),
                vec![
                    pair("adds", "passed"),
                    pair("parsing > handles an error", "passed"),
                    pair("parsing > fails", "failed")
                ]
            ),
            "not the suite"
        );
        let tap_failure = &tap_results["tests"][2]["failure"];
        assert_eq!(
            (
                &tap_failure["file"],
                &tap_failure["line"],
                &tap_failure["message"],
                &tap_results["tests"][0]["duration_ms"]
            ),
            (
                &json!("/w/x.test.js"),
                &json!(5_i32),
                &json!("Expected values to be strictly equal:"),
                &json!(1_i32)
            )
        );
        let swift = include_str!("../../tests/fixtures/exec-swift-testing.txt");
        let swift_results = results(&recs(swift));
        assert_eq!(
            ids(&swift_results),
            vec![
                pair("skippedWithReason()", "skipped"),
                pair("skipped()", "skipped"),
                pair("passes()", "passed")
            ]
        );
        assert_eq!(
            Task.results(&exec, &Ctx::default(), &recs("hello\nworld")),
            None,
            "no test lines: no results, the counts stand"
        );
    }
}

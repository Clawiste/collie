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
        .filter(|(_, record)| record.source != Source::Build)
        .map(|(cursor, record)| (cursor.as_str(), record.level, plain(&record.line)))
        .collect();
    let mut tests = vec![];
    for (_, _, line) in &lines {
        let first = line.lines().next().unwrap_or_default().trim();
        let Some(status) = xctest_outcome(first) else {
            continue;
        };
        let (id, name, needle, secs) = if let Some((case, after)) =
            first.strip_prefix("Test Case '").and_then(|rest| rest.split_once("' "))
        {
            let inner =
                case.strip_prefix("-[").and_then(|rest| rest.strip_suffix(']')).unwrap_or(case);
            let (class, method) =
                inner.split_once(' ').or_else(|| inner.rsplit_once('.')).unwrap_or(("", inner));
            let secs = after.split_once('(').and_then(|(_, rest)| rest.split(' ').next());
            (
                format!("{}/{method}()", class.replace('.', "/")),
                format!("{method}()"),
                case.to_owned(),
                secs,
            )
        } else {
            let rest = first.split_once(" Test ").map_or(first, |(_, rest)| rest);
            let ends = [" passed after ", " failed after ", " skipped: \""];
            let Some((printed, after)) = ends
                .iter()
                .find_map(|end| rest.split_once(end))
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
            .find(|(_, lv, text)| {
                *lv == Level::Error
                    && !text.trim_start().starts_with("Test Case '")
                    && text.contains(&needle)
            })
            .map(|(cursor, _, text)| {
                let head = text.lines().next().unwrap_or_default().trim();
                let (file, line_no, message) = if let Some((file, at_line, _, message)) =
                    head.split_once(" recorded an issue at ").and_then(|(_, at)| place(at))
                {
                    (file, Some(at_line), message)
                } else {
                    let (at, message) = head.split_once(": error: ").unwrap_or(("", head));
                    let (file, at_line) = at
                        .rsplit_once(':')
                        .map_or((at, None), |(file, n)| (file, n.parse::<u64>().ok()));
                    (
                        file,
                        at_line,
                        message
                            .strip_prefix(needle.as_str())
                            .map_or(message, |msg| msg.trim_start().trim_start_matches(':')),
                    )
                };
                json!({
                    "message": message.trim(),
                    "file": (!file.is_empty()).then_some(file),
                    "line": line_no,
                    "cursor": cursor
                })
            });
        let ms = secs
            .and_then(|text| text.parse::<f64>().ok())
            .and_then(|secs_f64| round_u64(secs_f64 * 1000.0));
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
        .filter(|(_, record)| record.source == Source::Stdout)
        .flat_map(|(cursor, record)| {
            plain(&record.line)
                .lines()
                .map(|line| (cursor.as_str(), line.to_owned()))
                .collect::<Vec<_>>()
        })
        .collect();
    let (mut path, mut tests): (Vec<(usize, String)>, Vec<Value>) = (vec![], vec![]);
    for (index, (cursor, line)) in lines.iter().enumerate() {
        let (indent, trimmed) = (line.len().saturating_sub(line.trim_start().len()), line.trim());
        if let Some(name) = trimmed.strip_prefix("# Subtest: ") {
            path.push((indent, name.into()));
            continue;
        }
        let Some(status) = tap_outcome(trimmed) else {
            continue;
        };
        path.retain(|(i, _)| *i <= indent);
        let own = path.pop_if(|(i, _)| *i == indent).map(|(_, n)| n);
        let name = own.unwrap_or_else(|| {
            trimmed
                .split_once(" - ")
                .map_or("", |(_, n)| n)
                .split(" # ")
                .next()
                .unwrap_or_default()
                .into()
        });
        let opened =
            lines.get(index.saturating_add(1)).is_some_and(|(_, next)| next.trim() == "---");
        let block: Vec<&str> = lines
            .iter()
            .skip(index.saturating_add(1))
            .map(|(_, below)| below.trim())
            .take_while(|below| opened && *below != "...")
            .collect();
        if block.contains(&"type: 'suite'") {
            continue;
        }
        let field = |key: &str| {
            block
                .iter()
                .find_map(|row| row.strip_prefix(key))
                .map(|value| value.trim_matches('\''))
        };
        let ms = field("duration_ms: ")
            .and_then(|value| value.parse::<f64>().ok())
            .and_then(round_u64);
        let failure = (status == "failed").then(|| {
            let at = field("location: ").and_then(place);
            // `error: |-` (an assertion's message) starts a block: its first line.
            let message = field("error: ").map(|value| {
                if value.starts_with(['|', '>']) {
                    block
                        .iter()
                        .skip_while(|row| !row.starts_with("error: "))
                        .nth(1)
                        .copied()
                        .unwrap_or_default()
                } else {
                    value
                }
            });
            json!({
                "message": message,
                "file": at.map(|(file, ..)| file),
                "line": at.map(|(_, line_no, ..)| line_no),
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
        let Some(root) = dir.ancestors().find(|ancestor| ancestor.join("collie.toml").is_file())
        else {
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
                profile: None,
            })
            .collect())
    }

    fn needs(&self, target: &Target) -> Vec<Resource> {
        port_need(target)
    }

    fn build(&self, _: &Target, _: &Ctx) -> Option<Command> {
        None
    }

    fn run(&self, target: &Target, ctx: &Ctx) -> Command {
        // The daemon appends the run args, which `sh` passes to the line as "$@": at its end, or as
        // exec's whole command.
        let resolved = match target.kind.as_str() {
            "exec" => Ok("exec".to_owned()),
            _ => config(&target.dir).and_then(|parsed| {
                parsed
                    .tasks
                    .get(&target.name)
                    .map(|task| task.cmd.trim_end().to_owned())
                    .with_context(|| format!("no task {} in collie.toml", target.name))
            }),
        };
        let line = match resolved {
            Ok(line) => line,
            Err(err) => return failing(&err),
        };
        let mut cmd = Command::new("sh");
        _ = cmd.args(["-c", &format!("{line} \"$@\""), "sh"]).current_dir(&target.dir);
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
    /// any compiler or bundler its code frame, and a Rust panic its message: to a blank line, its
    /// `note: …`, or what libtest prints next.
    // ponytail: a blank line inside a record is held back until the line after it, which is what
    // this sees; a binary's output after its second panic (which prints no `note:`) joins it until
    // 200 ms pass without a line.
    fn continues(&self, open: &str, line: &str) -> bool {
        let plain_text = plain(line);
        let text = plain_text.trim_start();
        let next = [
            "note: ",
            "---- ",
            "failures:",
            "successes:",
            "test result: ",
        ]
        .iter()
        .any(|prefix| text.starts_with(prefix))
            || libtest_outcome(text).is_some()
            || panicked(text);
        rustc_continues(line)
            || Xcode.continues(open, line)
            || (panicked(open) && !text.is_empty() && !next)
    }

    /// Used only by `--sim` and `--physical`, which lease iOS devices.
    fn platform(&self) -> Option<&'static dyn Platform> {
        Some(&Ios)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::group;
    use crate::eco::testkit::*;
    use crate::eco::{CargoTool, Node, XcodeTool, detect_all};
    use std::fs;

    #[test]
    fn tasks_pass_run_args_to_the_line_and_exec_runs_them_whole() {
        let lint = detect_all(&fixture("cargo-ws/alpha"))
            .unwrap()
            .into_iter()
            .find(|target| target.name == "lint")
            .unwrap();
        assert_eq!((lint.ecosystem.as_str(), lint.dir.clone()), ("task", fixture("cargo-ws")));
        let out = |target: &Target, args: &[&str]| {
            String::from_utf8(Task.run(target, &Ctx::default()).args(args).output().unwrap().stdout)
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
            ("\u{2714} Test adds() passed after 0.001 seconds.", Some("passed")),
            (
                "\u{2718} Test failsHere() failed after 0.002 seconds with 1 issue.",
                Some("failed"),
            ),
            ("\u{279c} Test later() skipped.", Some("skipped")),
            // Swift 6.4's `swift test` on macOS, piped.
            ("\u{10105b}  Test passes() passed after 0.001 seconds.", Some("passed")),
            ("\u{10065f}  Test skipped() skipped.", Some("skipped")),
            ("\u{10065f}  Test skippedWithReason() skipped: \"not yet\"", Some("skipped")),
            (
                "\u{10105b}  Test run with 3 tests in 0 suites passed after 0.001 seconds.",
                None,
            ),
            ("\u{1007c8}  Test run started.", None),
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
        for (line, want) in lines {
            for eco in all {
                assert_eq!(eco.outcome(line), want, "{line}");
            }
        }
    }

    fn exec_records(text: &str) -> Vec<(String, Record)> {
        let lines: Vec<&str> = text.lines().collect();
        let grouped = group(&lines, |holder, line| Task.continues(holder, line));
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
            profile: None,
        }
    }

    fn ids(results: &Value) -> Vec<(String, String)> {
        results["tests"]
            .as_array()
            .unwrap()
            .iter()
            .map(|test| {
                (
                    test["id"].as_str().unwrap().to_owned(),
                    test["status"].as_str().unwrap().to_owned(),
                )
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
        let xcode = exec_records(&fs::read_to_string(fixture("xcodebuild-test-fail.txt")).unwrap());
        let results = exec_results(&xcode);
        let want = [
            ("SumTests/SumXCTests/testAdds()", "passed"),
            ("SumTests/SumXCTests/testFails()", "failed"),
            ("addsSwiftTesting()", "passed"),
            ("failsSwiftTesting()", "failed"),
        ];
        assert_eq!(
            (&results["sep"], ids(&results)),
            (&json!("/"), want.map(|(i, status)| pair(i, status)).to_vec())
        );
        let by = |id: &str| {
            results["tests"]
                .as_array()
                .unwrap()
                .iter()
                .find(|test| test["id"] == id)
                .unwrap()
                .clone()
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
        let cargo_recs = recs(cargo);
        let panic = cargo_recs
            .iter()
            .find(|(_, record)| record.line.starts_with("thread "))
            .map(|(_, record)| record)
            .unwrap();
        assert_eq!(
            (panic.level, panic.line.lines().count()),
            (Level::Error, 4),
            "the header with its message, not the note: {cargo_recs:#?}"
        );
        let parsed = results(&cargo_recs);
        assert_eq!(
            (&parsed["sep"], ids(&parsed)),
            (
                &json!("::"),
                vec![
                    pair("tests::passes", "passed"),
                    pair("tests::fails", "failed")
                ]
            )
        );
        let failure = &parsed["tests"][1]["failure"];
        assert_eq!(
            (&failure["file"], &failure["line"], &failure["message"]),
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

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
use crate::daemon::At as _;
use crate::logs::{self, Record};
use anyhow::{Context as _, Result};
use serde_json::{Value, json};
use std::path::Path;
use std::process::Command;

/// `XCTest`'s `Test Case '-[Mod.Class test]' passed (0.001 seconds).` and Swift Testing's `✔ Test
/// adds() passed after 0.001 seconds.` lines (`xctest_outcome`), for a command with no result
/// bundle (an exec's `xcodebuild test`, `tuist test`). An `XCTest` case's id is `Mod/Class/test()`,
/// as the result bundle names it; a Swift Testing test's is its printed name, the console naming no
/// suite. A failure is the first other error record naming the test.
fn console_xctests(log: &Path) -> Vec<Value> {
    let lines = || {
        logs::records(log)
            .filter(|(_, record)| record.source != Source::Build)
            .map(|(cursor, record)| (cursor, record.level, plain(&record.line)))
    };
    let (mut tests, mut failed): (Vec<Value>, Vec<(usize, String)>) = (vec![], vec![]);
    for (_, _, line) in lines() {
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
        let ms = secs
            .and_then(|text| text.parse::<f64>().ok())
            .and_then(|secs_f64| round_u64(secs_f64 * 1000.0));
        if status == "failed" {
            failed.push((tests.len(), needle));
        }
        tests.push(json!({
            "id": id, "name": name, "status": status, "duration_ms": ms, "failure": null
        }));
    }
    let mut errors = lines().filter(|(_, lv, text)| {
        *lv == Level::Error && !text.trim_start().starts_with("Test Case '")
    });
    while !failed.is_empty()
        && let Some((cursor, _, text)) = errors.next()
    {
        failed.retain(|(index, needle)| {
            if !text.contains(needle) {
                return true;
            }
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
            if let Some(test) = tests.get_mut(*index) {
                *test.at_mut("failure") = json!({
                    "message": message.trim(),
                    "file": (!file.is_empty()).then_some(file),
                    "line": line_no,
                    "cursor": cursor
                });
            }
            false
        });
    }
    tests
}

/// node:test's TAP lines (`tap_outcome`), each test with the `duration_ms` and failure of the YAML
/// block under it; its id is its `# Subtest:` path, joined by ` > `. A suite's own line (`type:
/// 'suite'` in its block) is left out.
fn tap_tests(recs: impl Iterator<Item = (String, Record)>) -> Vec<Value> {
    let mut lines = recs
        .filter(|(_, record)| record.source == Source::Stdout)
        .flat_map(|(cursor, record)| {
            plain(&record.line)
                .lines()
                .map(|line| (cursor.clone(), line.to_owned()))
                .collect::<Vec<_>>()
        })
        .peekable();
    let mut path: Vec<(usize, String)> = vec![];
    let mut found: Vec<(Value, Vec<String>)> = vec![];
    let mut open: Vec<usize> = vec![];
    while let Some((cursor, line)) = lines.next() {
        let (indent, trimmed) = (line.len().saturating_sub(line.trim_start().len()), line.trim());
        if trimmed == "..." {
            open.clear();
        }
        for &index in &open {
            let Some((_, rows)) = found.get_mut(index) else {
                continue;
            };
            let error = rows.iter().position(|row| row.starts_with("error: "));
            if error.is_some_and(|at| at.saturating_add(1) == rows.len())
                || trimmed == "type: 'suite'"
                || ["duration_ms: ", "location: ", "error: "].iter().any(|key| {
                    trimmed.starts_with(key) && !rows.iter().any(|row| row.starts_with(key))
                })
            {
                rows.push(trimmed.to_owned());
            }
        }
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
        let id = path
            .iter()
            .map(|(_, n)| n.as_str())
            .chain([name.as_str()])
            .collect::<Vec<_>>()
            .join(" > ");
        if lines.peek().is_some_and(|(_, next)| next.trim() == "---") {
            open.push(found.len());
        }
        let failure = (status == "failed").then(|| json!({"cursor": cursor}));
        let test = json!({"id": id, "name": name, "status": status, "failure": failure});
        found.push((test, vec![]));
    }
    found.retain(|(_, block)| !block.iter().any(|row| row == "type: 'suite'"));
    for (test, block) in &mut found {
        let field = |key: &str| {
            block
                .iter()
                .find_map(|row| row.strip_prefix(key))
                .map(|value| value.trim_matches('\''))
        };
        let ms = field("duration_ms: ")
            .and_then(|value| value.parse::<f64>().ok())
            .and_then(round_u64);
        *test.at_mut("duration_ms") = json!(ms);
        if !test.at("failure").is_null() {
            let at = field("location: ").and_then(place);
            // `error: |-` (an assertion's message) starts a block: its first line.
            let message = field("error: ").map(|value| {
                if value.starts_with(['|', '>']) {
                    block
                        .iter()
                        .skip_while(|row| !row.starts_with("error: "))
                        .nth(1)
                        .map_or("", String::as_str)
                } else {
                    value
                }
            });
            let failure = test.at_mut("failure");
            *failure.at_mut("message") = json!(message);
            *failure.at_mut("file") = json!(at.map(|(file, ..)| file));
            *failure.at_mut("line") = json!(at.map(|(_, line_no, ..)| line_no));
        }
    }
    found.into_iter().map(|(test, _)| test).collect()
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
    fn results(&self, _: &Target, ctx: &Ctx) -> Option<Value> {
        let runs = [
            ("::", cargo_tests(logs::records(&ctx.log))),
            ("/", console_xctests(&ctx.log)),
            (" > ", tap_tests(logs::records(&ctx.log))),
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

    fn exec_records(text: &str) -> Vec<Record> {
        let lines: Vec<&str> = text.lines().collect();
        let grouped = group(&lines, |holder, line| Task.continues(holder, line));
        grouped
            .into_iter()
            .map(|line| Record {
                ts: 0,
                source: Source::Stdout,
                level: Task.classify(Source::Stdout, line.lines().next().unwrap_or_default()).0,
                line,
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

    fn exec_results(name: &str, recs: Vec<Record>) -> Option<Value> {
        let log = log_of(name, recs);
        Task.results(&exec_target(), &Ctx { log, ..Default::default() })
    }

    fn assert_xcodebuild_results() {
        let xcode = exec_records(&fs::read_to_string(fixture("xcodebuild-test-fail.txt")).unwrap());
        let results = exec_results("exec-xcodebuild", xcode).unwrap();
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
        let cargo = include_str!("../../tests/fixtures/exec-cargo-test.txt");
        let cargo_recs = exec_records(cargo);
        let panic = cargo_recs.iter().find(|record| record.line.starts_with("thread ")).unwrap();
        assert_eq!(
            (panic.level, panic.line.lines().count()),
            (Level::Error, 4),
            "the header with its message, not the note: {cargo_recs:#?}"
        );
        let parsed = exec_results("exec-cargo", cargo_recs).unwrap();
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
        let tap_results = exec_results("exec-tap", exec_records(tap)).unwrap();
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
        let swift_results = exec_results("exec-swift", exec_records(swift)).unwrap();
        assert_eq!(
            ids(&swift_results),
            vec![
                pair("skippedWithReason()", "skipped"),
                pair("skipped()", "skipped"),
                pair("passes()", "passed")
            ]
        );
        assert_eq!(
            exec_results("exec-none", exec_records("hello\nworld")),
            None,
            "no test lines: no results, the counts stand"
        );
    }

    #[test]
    fn a_failure_is_found_wherever_the_log_names_it() {
        let rec = |level, line: &str| Record {
            ts: 0,
            source: Source::Stdout,
            level,
            line: line.into(),
        };
        let recs = vec![
            rec(Level::Error, "/w/T.swift:3: error: -[Mod.Class testEarly] : too early"),
            rec(Level::Error, "Test Case '-[Mod.Class testEarly]' failed (0.1 seconds)."),
            rec(Level::Error, "Test Case '-[Mod.Class testLate]' failed (0.1 seconds)."),
            rec(Level::Error, "Test Case '-[Mod.Class testSilent]' failed (0.1 seconds)."),
            rec(Level::Info, "/w/T.swift:5: error: -[Mod.Class testLate] : not an error record"),
            rec(Level::Error, "/w/T.swift:9: error: -[Mod.Class testLate] : too late"),
            rec(Level::Error, "/w/T.swift:10: error: -[Mod.Class testLate] : a second one"),
            // A block that holds another test's, and one that never ends.
            rec(Level::Info, "not ok 1 - outer"),
            rec(Level::Info, "  ---\n  error: |-\n    error: its first line\n    more"),
            rec(Level::Error, "not ok 2 - inner"),
            rec(Level::Info, "  ---\n  error: 'of both'\n  duration_ms: 2\n  ..."),
            rec(Level::Info, "  error: 'of none'"),
            rec(Level::Error, "not ok 3 - open"),
            rec(Level::Info, "  ---\n  location: '/w/x.js:5:3'\n  error: >-"),
        ];
        let results = exec_results("exec-failures", recs).unwrap();
        let cursors: Vec<String> = logs::records(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("target/tmp/eco-logs/exec-failures.log"),
        )
        .map(|(cursor, _)| cursor)
        .collect();
        let found: Vec<_> = results["tests"]
            .as_array()
            .unwrap()
            .iter()
            .map(|test| {
                (test["name"].clone(), test["duration_ms"].clone(), test["failure"].clone())
            })
            .collect();
        let failure = |message: &str, file: Option<&str>, line: Option<u64>, at: usize| {
            let cursor = &cursors[at];
            json!({"message": message, "file": file, "line": line, "cursor": cursor})
        };
        let swift = Some("/w/T.swift");
        assert_eq!(
            found,
            [
                (json!("testEarly()"), json!(100_i32), failure("too early", swift, Some(3), 0)),
                (json!("testLate()"), json!(100_i32), failure("too late", swift, Some(9), 5)),
                (json!("testSilent()"), json!(100_i32), Value::Null),
                (json!("outer"), json!(2_i32), failure("error: its first line", None, None, 7)),
                (json!("inner"), json!(2_i32), failure("of both", None, None, 9)),
                (json!("open"), Value::Null, failure("", Some("/w/x.js"), Some(5), 12)),
            ]
        );
    }
}

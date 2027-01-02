use super::classify::{crash_line, failed_banner, plain, round_u64, test_failed, waits_for_lock};
use super::{Level, Progress, Targets};
use crate::daemon::At as _;
use crate::logs::Record;
use serde_json::{Value, json};
use std::borrow::Cow;

/// The level of an xcodebuild or tuist line (build, tests, or an Xcode target's lines outside its
/// log stream). Strict, so files and settings named after errors (`ErrorView.swift`,
/// `…_AS_ERROR=YES`) stay info, on stderr too.
pub(super) fn xcode_level(line: &str) -> Level {
    let plain_text = plain(line);
    let text = plain_text.trim();
    let lower = text.to_lowercase();
    // xcodebuild 27 also says this of a script phase that succeeded (seen building an app's tests).
    let quiet_success = lower.starts_with("error: ")
        && text.contains("failed with exit code 0 but produced no further output");
    // `path: error: …` from the compiler, a bare `error: …` from the build system; a Swift crash's
    // `File.swift:12: Fatal error: …`; tuist's `[x]`, `❌`, `✖`; `** BUILD FAILED **`, `** TEST
    // FAILED **`.
    let error = lower.contains(": error: ")
        || lower.starts_with("error: ")
        || lower.starts_with("fatal error: ")
        || lower.contains(": fatal error: ")
        || ["[x] ", "\u{274c} ", "\u{2716} "].iter().any(|mark| text.starts_with(mark))
        || failed_banner(text)
        || crash_line(text)
        || test_failed(line);
    let warning = lower.contains(": warning: ")
        || lower.starts_with("warning: ")
        || ["[!] ", "\u{26a0}\u{fe0f} ", "\u{26a0} "]
            .iter()
            .any(|mark| text.starts_with(mark));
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
pub(super) fn xcode_progress<'line>(
    line: &'line str,
    progress: &mut Option<Progress>,
) -> Option<Cow<'line, str>> {
    let new = || Progress { unit: "steps", ..Default::default() };
    if line.trim().is_empty() {
        if let Some(current) = progress {
            current.step = false;
        }
        return None;
    }
    let indented = line.starts_with([' ', '\t']);
    let graph = line
        .strip_prefix("note: Target dependency graph (")
        .and_then(|rest| rest.strip_suffix(" targets)").or_else(|| rest.strip_suffix(" target)")));
    if let Some(n) = graph.and_then(|n| n.parse().ok()) {
        let current = progress.get_or_insert_with(new);
        let started = u64::try_from(current.seen.len()).unwrap_or(u64::MAX);
        current.targets = Some(Targets { started, total: n });
        current.step = true;
        return Some(line.into());
    }
    if let Some(current) = progress.as_mut().filter(|current| current.step) {
        if indented {
            return None;
        }
        current.step = false;
    }
    // A rule name (`SwiftCompile`, `Ld`) first: a warning about a target ends in `(in target …)`
    // too.
    let rule = |head: &str| {
        head.split(' ').next().is_some_and(|w| {
            w.starts_with(|ch: char| ch.is_ascii_uppercase())
                && w.chars().all(|ch| ch.is_ascii_alphanumeric())
        })
    };
    let header = line
        .strip_suffix("')")
        .and_then(|located| located.rsplit_once(" (in target '"))
        .filter(|(head, _)| !indented && rule(head));
    let Some((target, _)) = header.and_then(|(_, rest)| rest.split_once("' from project '")) else {
        return Some(line.into());
    };
    let current = progress.get_or_insert_with(new);
    (current.done, current.step) = (current.done.saturating_add(1), true);
    _ = current.seen.insert(target.into());
    if let Some(targets) = &mut current.targets {
        targets.started = u64::try_from(current.seen.len()).unwrap_or(u64::MAX);
    }
    None
}

/// The test cases in `xcresulttool get test-results tests` output. A case's runnable id is its
/// nearest test bundle's name plus its `nodeIdentifier` (`SumTests/Outer/adds()`), never built from
/// depth: test plans with several configurations or repetitions may add levels (unverified).
pub(super) fn xcresult_tests(
    results: &Value,
    recs: impl Iterator<Item = (String, Record)>,
) -> Vec<Value> {
    fn walk(n: &Value, bundle: &str, out: &mut Vec<Value>) {
        let bundle_name =
            if n["nodeType"] == "Unit test bundle" || n["nodeType"] == "UI test bundle" {
                n["name"].as_str().unwrap_or(bundle)
            } else {
                bundle
            };
        let mut kids = n["children"].as_array().into_iter().flatten();
        if n["nodeType"] != "Test Case" {
            return kids.for_each(|child| walk(child, bundle_name, out));
        }
        let name = n["name"].as_str().unwrap_or_default();
        let status = match n["result"].as_str() {
            Some("Passed" | "Expected Failure") => "passed",
            Some("Skipped") => "skipped",
            _ => "failed",
        };
        let failure = kids.find(|child| child["nodeType"] == "Failure Message").map(|node| {
            let loc = &node["sourceLocation"];
            json!({
                "message": node["name"],
                "file": loc["filePath"],
                "line": loc["lineNumber"],
                "cursor": null
            })
        });
        out.push(json!({
            "id": format!("{bundle_name}/{}", n["nodeIdentifier"].as_str().unwrap_or(name)),
            "name": name,
            "status": status,
            "duration_ms":
                n["durationInSeconds"].as_f64().and_then(|secs| round_u64(secs * 1000.0)),
            "failure": failure,
        }));
    }
    let mut out = vec![];
    for n in results["testNodes"].as_array().into_iter().flatten() {
        walk(n, "", &mut out);
    }
    // ponytail: the first error record naming the case (`-[SumTests.SumXCTests testFails]`, `Test
    // failsHere() recorded an issue`); a display-named test or a shared name can miss or hit
    // another's.
    let mut failed: Vec<&mut Value> =
        out.iter_mut().filter(|test| !test.at("failure").is_null()).collect();
    let mut errors = recs.filter(|(_, record)| record.level == Level::Error);
    while !failed.is_empty()
        && let Some((cursor, record)) = errors.next()
    {
        failed.retain_mut(|test| {
            let name = test.at("name").as_str().unwrap_or_default();
            let named = record.line.contains(name.trim_end_matches("()"));
            if named {
                *test.at_mut("failure").at_mut("cursor") = cursor.as_str().into();
            }
            !named
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::group;
    use crate::eco::classify::heuristic;
    use crate::eco::testkit::*;
    use crate::eco::{Cargo, Ecosystem as _, Source, Xcode, XcodeTool, diagnostic};
    use std::fs;

    #[test]
    fn xcresult_tests_take_ids_from_the_bundle_and_node_identifier() {
        let results: Value =
            serde_json::from_str(&fs::read_to_string(fixture("xcresult-tests.json")).unwrap())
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
        let tests = xcresult_tests(&results, recs.into_iter());
        let ids: Vec<&str> = tests.iter().map(|test| test["id"].as_str().unwrap()).collect();
        for want in [
            "SumTests/Outer/adds()",
            "SumTests/Outer/Inner/nested()",
            "SumTests/SumXCTests/testFails()",
            "SumTests/topLevel()",
        ] {
            assert!(ids.contains(&want), "{want} in {ids:?}");
        }
        let by = |id: &str| tests.iter().find(|test| test["id"] == id).unwrap();
        assert_eq!(by("SumTests/Outer/adds()")["name"], "Adds with a display name");
        let fails = by("SumTests/SumXCTests/testFails()");
        assert_eq!(
            (&fails["status"], &fails["failure"]["line"], &fails["failure"]["cursor"]),
            (&"failed".into(), &6_i32.into(), &"p@1".into())
        );
        assert!(
            fails["failure"]["file"].as_str().unwrap().ends_with("T.swift")
                && fails["duration_ms"] == 101_i32
        );
        assert_eq!(
            by("SumTests/Outer/failsHere()")["failure"]["cursor"],
            Value::Null,
            "no error record names it"
        );
        assert_eq!(tests.iter().filter(|test| test["status"] == "passed").count(), 4);
    }

    #[test]
    fn xcodebuild_test_failures_are_errors_and_everything_else_info() {
        let levels = |name: &str| -> Vec<(Level, String)> {
            let text = fs::read_to_string(fixture(name)).unwrap();
            text.lines().map(|line| Xcode.classify(Source::Stdout, line)).collect()
        };
        // An app's test target on an iOS 26.5 simulator, all passing (trimmed to the test runner's
        // lines; names neutral).
        let pass = levels("xcodebuild-test-pass.txt");
        assert!(
            pass.iter().all(|(level, _)| *level == Level::Info),
            "{:#?}",
            pass.iter().filter(|(level, _)| *level != Level::Info).collect::<Vec<_>>()
        );
        // One failing XCTest and one failing Swift Testing test on an iOS simulator.
        let fail = levels("xcodebuild-test-fail.txt");
        let errors: Vec<&str> = fail
            .iter()
            .filter(|(level, _)| *level == Level::Error)
            .map(|(_, text)| text.as_str())
            .collect();
        assert_eq!(
            errors,
            [
                "/tmp/xfail/Tests/SumTests/SumTests.swift:10: error: -[SumTests.SumXCTests \
                testFails] :",
                "Test Case '-[SumTests.SumXCTests testFails]' failed (1.194 seconds).",
                "\u{2718} Test failsSwiftTesting() recorded an issue at SumTests.swift:6:34: \
                Expectation failed: Sum.add(1, 2) == 4",
                "\u{2718} Test failsSwiftTesting() failed after 0.017 seconds with 1 issue.",
                "\u{2718} Test run with 2 tests in 0 suites failed after 0.020 seconds with 1 \
                issue.",
            ]
        );
        assert!(fail.iter().all(|(level, _)| matches!(level, Level::Error | Level::Info)));
        let outcomes = |name: &str| {
            let text = fs::read_to_string(fixture(name)).unwrap();
            let all: Vec<_> = text.lines().filter_map(|line| Xcode.outcome(line)).collect();
            ["passed", "failed", "skipped"]
                .map(|outcome| all.iter().filter(|found| **found == outcome).count())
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
                "\u{2714} Test \"A decoding error maps to the empty feed\" passed after 0.001 \
                seconds."
            ),
            Level::Info
        );
        assert_eq!(
            heuristic(
                Source::Stdout,
                "\u{10105b} Test addsSwiftTesting() passed after 0.001 seconds."
            ),
            Level::Info,
            "macOS"
        );
        // XCTest's format, with "error" in passing names (made up; the captures had none).
        for line in [
            "Test Case '-[FeedTests testDecodingErrorMapsToEmpty]' started.",
            "Test Case '-[FeedTests testDecodingErrorMapsToEmpty]' passed (0.001 seconds).",
            "Test Suite 'ErrorHandlingTests' started at 2026-10-28 22:29:57.792.",
            "Test Suite 'ErrorHandlingTests' passed at 2026-10-28 22:29:58.995.",
        ] {
            assert_eq!(heuristic(Source::Stdout, line), Level::Info, "{line}");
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
            "    \u{2714} \"parse returns unknown route error for unsupported path\" (0.001 \
            seconds)",
            "LLVM Profile Error: Failed to write file \"default.profraw\": Operation not permitted",
            "   \u{25b8} If the error is actionable, address it",
            "Compiling Error+Extensions.swift",
        ];
        for line in infos {
            assert_eq!(xcode_level(line), Level::Info, "{line}");
        }
        assert_eq!(Xcode.classify(Source::Build, "Linting 'ErrorView.swift' (3/4)").0, Level::Info);
        assert_eq!(
            XcodeTool.classify(Source::Stderr, "Linting 'ErrorView.swift' (3/4)").0,
            Level::Info,
            "a tuist exec's stderr too"
        );
        let warns = [
            "[!]  /x/SpeechService.swift:132:20: Todo Violation: TODOs should be resolved \
            (Propagate error in\u{2026})",
            "/x/ProfileClient.swift:64:30: warning: Simplify error composition\u{2026}",
            "error: the following command failed with exit code 0 but produced no further output",
        ];
        for line in warns {
            assert_eq!(xcode_level(line), Level::Warn, "{line}");
        }
        let errors = [
            "[x] xcodebuild: error: The workspace named \"Demo\" does not contain a scheme named \
            \"Demo-Dev\".",
            "  xcodebuild: error: \u{2026}",
            "\u{2716} Error ",
            "  ** TEST FAILED ** ",
            "** BUILD FAILED **",
            "error: Build input files cannot be found: '\u{2026}'",
            "/tmp/xfail/Tests/SumTests/SumTests.swift:10: error: -[SumTests.SumXCTests \
            testFails] :",
            "\u{2718} Test failsSwiftTesting() recorded an issue at SumTests.swift:6:34: \
            Expectation failed",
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
        for line in errors {
            assert_eq!(xcode_level(line), Level::Error, "{line}");
        }
    }

    #[test]
    fn xcode_counts_steps_and_targets_and_keeps_diagnostics_inside_a_step() {
        let diag = fs::read_to_string(fixture("swiftc-diagnostic.txt")).unwrap();
        let header =
            "SwiftCompile normal arm64 /p/Sources/C/F.swift (in target 'C' from project 'Prog')";
        let mut lines = vec![
            "note: Building targets in dependency order",
            "note: Target dependency graph (4 targets)",
            "    Target 'C' in project 'Prog'",
            "        \u{279c} Explicit dependency on target 'A' in project 'Prog'",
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
        let mut progress = None;
        let kept: Vec<String> = lines
            .iter()
            .filter_map(|line| Xcode.progress(line, &mut progress).map(Cow::into_owned))
            .collect();
        let pr = progress.unwrap();
        assert_eq!(
            (pr.done, pr.total, pr.unit, pr.targets),
            (2, None, "steps", Some(Targets { started: 2, total: 4 })),
            "the warning ending `(in target \u{2026})` is no step"
        );
        let diag_lines: Vec<&str> = diag.lines().filter(|line| !line.trim().is_empty()).collect();
        let mut want: Vec<&str> = lines[..2].to_vec();
        want.extend(&diag_lines);
        want.extend(&lines[lines.len() - 2..]);
        assert_eq!(
            kept, want,
            "left out: blanks, the graph's target lines, step headers and their indented commands"
        );
        assert!(
            kept.iter().any(|line| line.starts_with(" 85 |")),
            "a diagnostic's indented excerpt stays"
        );
        let recs = |ls: &[&str]| group(ls, |head, line| Xcode.continues(head, line));
        let kept_strs: Vec<&str> = kept.iter().map(String::as_str).collect();
        assert!(
            recs(&kept_strs)
                .windows(recs(&diag_lines).len())
                .any(|w| w == recs(&diag_lines)),
            "problems read the diagnostic with its excerpt and note as before: {:#?}",
            recs(&kept_strs)
        );
        assert_eq!(
            recs(&kept_strs).iter().filter(|record| diagnostic(record).is_some()).count(),
            1 + recs(&diag_lines).iter().filter(|record| diagnostic(record).is_some()).count()
        );
    }
}

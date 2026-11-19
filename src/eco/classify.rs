use super::{Level, Source};
use serde_json::{Value, json};
use std::time::Duration;

/// `line` without ANSI colour codes, wherever they are: forced-colour pytest prints `FAILED\x1b[0m
/// tests/…`, and `CARGO_TERM_COLOR=always` colours `Blocking`.
pub(super) fn plain(line: &str) -> String {
    let (mut plain, mut rest) = (String::new(), line);
    while let Some((before, code)) = rest.split_once("\x1b[") {
        plain.push_str(before);
        rest = code
            .find(|ch: char| ('@'..='~').contains(&ch))
            .and_then(|end| code.get(end.saturating_add(1)..))
            .unwrap_or_default();
    }
    plain.push_str(rest);
    plain
}

/// `x` rounded to the nearest whole number; None when it is negative, NaN or past `u64::MAX`.
pub(super) fn round_u64(x: f64) -> Option<u64> {
    // Duration's checked float conversion: a whole number of seconds converts exactly, where `as`
    // would saturate.
    Duration::try_from_secs_f64(x.round()).ok().map(|dur| dur.as_secs())
}

/// Whether `line` says the tool waits on (or, for xcodebuild, failed on) a lock another build
/// holds: cargo's build directory or package cache, yarn 1's `--mutex`, xcodebuild's build
/// database. npm 10 and pnpm 10 print no such line.
pub(crate) fn waits_for_lock(line: &str) -> bool {
    let plain_text = plain(line);
    let text = plain_text.trim_start();
    text.starts_with("Blocking waiting for file lock on ")
        // From yarn 1.22's source (`waitingInstance`), not seen live.
        || text.contains("Waiting for the other yarn instance to finish")
        // From memory, unverified: `error: unable to attach DB: error: accessing build database
        // "…/build.db": database is locked …`
        || (text.contains("build database") && text.contains("database is locked"))
}

/// Whether `line` reports a failed test, from any runner a task may run; anchored to the line start
/// (past indentation and colour codes), so dev-server output that merely mentions a failure stays
/// safe.
pub(super) fn test_failed(line: &str) -> bool {
    let plain_text = plain(line);
    let text = plain_text.trim();
    // jest `✕`, vitest `×` and their `FAIL ` file lines and xcodebuild's `** TEST FAILED **` are
    // from memory or the brief, unverified here; node:test, libtest, pytest, go test and xcodebuild
    // 27's test-without-building lines were captured: Swift Testing prints `✘` for an iOS simulator
    // and SF Symbols' private-use `􀢄` for macOS.
    let starts = [
        "not ok ",
        "\u{2715} ",
        "\u{d7} ",
        "\u{2718} ",
        "\u{100884} ",
        "FAIL ",
        "FAIL\t",
        "--- FAIL:",
        "FAILED ",
        "test result: FAILED.",
        "** TEST FAILED **",
        "** TEST EXECUTE FAILED **",
    ];
    // pytest's summary: `==== 1 failed, 2 passed in 0.12s ====`.
    let pytest = || {
        text.starts_with('=')
            && text.trim_matches(|ch| ch == '=' || ch == ' ').split(", ").any(|part| {
                part.split_once(' ').is_some_and(|(n, w)| {
                    n.parse::<u32>().is_ok() && w.split(' ').next() == Some("failed")
                })
            })
    };
    starts.iter().any(|start| text.starts_with(start))
        || text == "FAIL"
        || (text.starts_with("test ") && text.ends_with(" ... FAILED"))
        || (text.starts_with("Test Case '") && text.contains("' failed"))
        || pytest()
}

/// xcodebuild's `** BUILD FAILED **`, `** TEST BUILD FAILED **`, `** TEST FAILED **` (past
/// indentation): a build can fail with no other error line.
pub(crate) fn failed_banner(line: &str) -> bool {
    let text = line.trim();
    text.starts_with("** ") && text.ends_with(" FAILED **")
}

/// The build problem a log record reports, as `{"kind": "error"|"warning"|"lint", "rule", "path",
/// "line", "col", "message"}` with `path` as printed. Tool formats, so any target's: swiftc/clang
/// `<path>:<line>:<col>: warning: …` (a column required: `XCTest`'s `File.swift:10: error: -[…]` is
/// a test result), `SwiftLint`'s `… Violation: … (rule)` and `SwiftFormat`'s `(rule)` as lint,
/// tuist's `[!]`/`[x]`, rustc's rendered `warning: …` with its `--> path:line:col`, tsc's
/// `path(line,col): error TS…` and `path:line:col - error TS…`. None for anything without a file.
pub(crate) fn diagnostic(record: &str) -> Option<Value> {
    let plain_text = plain(record);
    let first = plain_text.lines().next()?.trim();
    let (kind, path, line, col, message) = if let Some(at) = plain_text
        .lines()
        .find_map(|text_line| text_line.trim_start().strip_prefix("--> "))
    {
        // rustc: `error[E0425]: …` on the first line.
        let (kind, msg) = first.split_once(": ")?;
        let (path, line, col, _) = place(at.trim())?;
        (kind.split('[').next()?, path, line, col, msg)
    } else if let Some((tag, rest)) = first
        .strip_prefix("[!] ")
        .map(|rest| ("warning", rest))
        .or_else(|| first.strip_prefix("[x] ").map(|rest| ("error", rest)))
    {
        let (path, line, col, msg) = place(rest.trim_start())?;
        (tag, path, line, col, msg)
    } else {
        let (path, line, col, rest) = place(first).or_else(|| tsc_place(first))?;
        let (kind, msg) = rest.split_once(": ")?;
        // tsc: `error TS2322`.
        (kind.split(' ').next()?, path, line, col, msg)
    };
    if !matches!(kind, "warning" | "error")
        || path.is_empty()
        || path.starts_with("macro expansion")
    {
        return None;
    }
    // A rule is an identifier in parentheses: `(empty_string)` at the end, or SwiftFormat's
    // `(emptyBraces)` up front.
    let ident = |word: &str| {
        !word.is_empty() && word.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
    };
    let tail = message
        .trim_end()
        .strip_suffix(')')
        .and_then(|body| body.rsplit_once('('))
        .map(|(_, rule)| rule)
        .filter(|rule| ident(rule));
    let head = message
        .strip_prefix('(')
        .and_then(|body| body.split_once(')'))
        .map(|(rule, _)| rule)
        .filter(|rule| ident(rule));
    // Swift's diagnostic group, `… constant [#VariableNeverMutated]`, names the warning's rule;
    // still a warning, not lint.
    let group = message
        .trim_end()
        .strip_suffix(']')
        .and_then(|body| body.rsplit_once(" [#"))
        .filter(|(_, name)| ident(name));
    let is_lint = message.contains(" Violation: ") || head.is_some();
    let (rule, body) = match group {
        Some((text, name)) => (Some(name), text),
        None if message.contains(" Violation: ") => (tail, message),
        None => (head, message),
    };
    Some(json!({
        "kind": if is_lint { "lint" } else { kind }, "rule": rule, "path": path, "line": line,
        "col": col, "message": body.trim()
    }))
}

/// `<path>:<line>:<col>` at the start of `text`, and what follows it (after `: ` or ` - `, or
/// nothing).
pub(super) fn place(text: &str) -> Option<(&str, u64, u64, &str)> {
    fn num(text: &str) -> Option<(u64, &str)> {
        let n = text.find(|ch: char| !ch.is_ascii_digit()).unwrap_or(text.len());
        let (digits, rest) = text.split_at_checked(n)?;
        Some((digits.parse().ok()?, rest))
    }
    text.match_indices(':').find_map(|(i, _)| {
        let (path, rest) = text.split_at_checked(i)?;
        let (line, after_line) = num(rest.get(1..)?)?;
        let (col, after_col) = num(after_line.strip_prefix(':')?)?;
        let after = if after_col.is_empty() {
            Some("")
        } else {
            after_col.strip_prefix(": ").or_else(|| after_col.strip_prefix(" - "))
        };
        Some((path, line, col, after?))
    })
}

/// tsc's `<path>(<line>,<col>): …`.
fn tsc_place(text: &str) -> Option<(&str, u64, u64, &str)> {
    let (path, after_path) = text.split_once('(')?;
    let (at, rest) = after_path.split_once("): ")?;
    let (line, col) = at.split_once(',')?;
    Some((path, line.parse().ok()?, col.parse().ok()?, rest))
}

/// libtest's outcome line `test … ok` (`FAILED`, `ignored…`), `line` without colour codes
/// (`plain`). Anchored like `test_failed`; the run summary reports none.
pub(super) fn libtest_outcome(line: &str) -> Option<&'static str> {
    let (_, outcome) =
        line.trim().strip_prefix("test ").and_then(|rest| rest.rsplit_once(" ... "))?;
    match outcome {
        "ok" => Some("passed"),
        "FAILED" => Some("failed"),
        skipped if skipped.starts_with("ignored") => Some("skipped"),
        _ => None,
    }
}

/// `XCTest`'s `Test Case '…' passed (…)` and Swift Testing's `✔ Test … passed after …`, `➜ Test x()
/// skipped.` (`: "<reason>"`) (`􁁛`/`􀢄`/`􀙟` and two spaces on macOS, as Swift 6.4's `swift test`
/// prints them). Anchored like `test_failed`; suite and run summaries, and Swift Testing's
/// `recorded an issue`, report none.
pub(super) fn xctest_outcome(line: &str) -> Option<&'static str> {
    let plain_text = plain(line);
    let text = plain_text.trim();
    let words = [
        ("' passed (", "passed"),
        ("' failed (", "failed"),
        ("' skipped (", "skipped"),
    ];
    if text.starts_with("Test Case '") {
        return words.iter().find(|(w, _)| text.contains(w)).map(|(_, outcome)| *outcome);
    }
    let marked = [
        "\u{2714} ",
        "\u{2718} ",
        "\u{279c} ",
        "\u{10105b} ",
        "\u{100884} ",
        "\u{10065f} ",
    ]
    .iter()
    .find_map(|mark| text.strip_prefix(mark))?;
    let rest = marked
        .trim_start()
        .strip_prefix("Test ")
        .filter(|rest| !rest.starts_with("run with "))?;
    let skipped = rest.ends_with(" skipped.") || rest.contains(" skipped: \"");
    [(" passed after ", "passed"), (" failed after ", "failed")]
        .iter()
        .find(|(w, _)| rest.contains(w))
        .map(|(_, outcome)| *outcome)
        .or_else(|| skipped.then_some("skipped"))
}

/// TAP's `ok 1 - …` (`not ok`; `# SKIP`, `# TODO` skipped), as node:test prints it piped, `line`
/// without colour codes (`plain`); indented for a subtest. Anchored like `test_failed`. While a run
/// goes, a suite's own line counts as a test too (node:test prints it after its subtests');
/// `tap_tests` drops it from the results.
pub(super) fn tap_outcome(line: &str) -> Option<&'static str> {
    let text = line.trim();
    let (failed, body) = match text.strip_prefix("not ok ") {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix("ok ")?),
    };
    let (n, rest) = body.split_at(body.find(|ch: char| !ch.is_ascii_digit()).unwrap_or(body.len()));
    if n.is_empty() || !(rest.is_empty() || rest.starts_with(" - ") || rest.starts_with(" #")) {
        return None;
    }
    let lower = rest.to_lowercase();
    if lower.contains(" # skip") || lower.contains(" # todo") {
        Some("skipped")
    } else {
        Some(if failed { "failed" } else { "passed" })
    }
}

/// Whether `line` is part of the diagnostic above it in swiftc's (and `SwiftPM`'s) grouped format:
/// a numbered source line (` 85 | …`, `589 |`), a marker or macro-expansion line (``    |   `-
/// warning: …``, `    +--- macro expansion @X ---`), an elided-lines `   :`, a `` `- <path>: note:
/// … `` pointer, or a `<path>:<l>:<c>: note: …` header, which always belongs to a warning or error.
/// Clang's caret lines are left out: seen only in an app's run-time Metal output, and a caret
/// follows its code line, so it couldn't join the header anyway.
pub(super) fn swift_continues(line: &str) -> bool {
    let plain_text = plain(line);
    let text = plain_text.trim_start();
    let indented = text.len() < plain_text.len();
    let numbered = text
        .split_once(" |")
        .is_some_and(|(n, _)| !n.is_empty() && n.bytes().all(|byte| byte.is_ascii_digit()));
    let marker =
        indented && (text.starts_with('|') || text.starts_with("+---") || text.trim_end() == ":");
    let note = !indented && place(text).is_some_and(|(_, _, _, rest)| rest.starts_with("note: "));
    numbered || marker || text.starts_with("`- ") || note
}

/// Whether `line` is part of the rustc diagnostic above it in rustc's human-readable form (a task's
/// `cargo build`; Cargo targets read JSON instead): its `  --> path:l:c`, a `   =
/// note:`/`help:`/`warning:` line, or the `...` of elided source; its `  |` and `12 | …` lines are
/// swiftc's shapes too (`swift_continues`). An unindented `note: …` starts a record: rustc's
/// sub-notes look like xcodebuild's standalone `note: Removed stale file …`, far more common.
pub(super) fn rustc_continues(line: &str) -> bool {
    let plain_text = plain(line);
    let text = plain_text.trim_start();
    let indented = text.len() < plain_text.len();
    let sub = ["--> ", "= note: ", "= help: ", "= warning: "]
        .iter()
        .any(|prefix| text.starts_with(prefix));
    (indented && sub) || plain_text.trim_end() == "..."
}

// ponytail: regex heuristic, replace with per-adapter parsers when it misclassifies
pub(super) fn heuristic(src: Source, line: &str) -> Level {
    let lower = line.to_lowercase();
    // Progress lines of passing tests (seen from xcodebuild 27): Swift Testing's (the private-use
    // ones on macOS) and XCTest's `Test Case '…' started.`/`passed (…)` and `Test Suite '…' started
    // at`/`passed at`. A passing test named "… error …" mustn't read as a failure; nor a libtest or
    // TAP one (`test validation_error::x ... ok`, node:test's `# Subtest: …` before it).
    let plain_text = plain(line);
    let progress = || {
        let trimmed = plain_text.trim_start();
        let xctest = (trimmed.starts_with("Test Case '") || trimmed.starts_with("Test Suite '"))
            && (trimmed.contains("' started") || trimmed.contains("' passed"));
        let passed = libtest_outcome(&plain_text)
            .or_else(|| tap_outcome(&plain_text))
            .is_some_and(|outcome| outcome != "failed");
        let skipped = ["\u{279c}", "\u{10065f}"].iter().any(|mark| {
            trimmed
                .strip_prefix(mark)
                .is_some_and(|rest| rest.starts_with(' ') && rest.trim_start().starts_with("Test "))
        });
        xctest
            || passed
            || skipped
            || [
                "\u{2714} ",
                "\u{25c7} ",
                "\u{21b3} ",
                "\u{10105b} ",
                "\u{1007c8} ",
                "\u{100135} ",
                "# Subtest: ",
            ]
            .iter()
            .any(|mark| trimmed.starts_with(mark))
    };
    if waits_for_lock(line) || plain_text.trim_start().starts_with("[!] ") {
        Level::Warn
    } else if test_failed(line) {
        Level::Error
    } else if progress()
        || (src == Source::Stderr && (cargo_status(&plain_text) || swiftpm_status(&plain_text)))
    {
        Level::Info
    } else if crash_line(&plain_text) || failed_banner(&plain_text) || error_word(line) {
        Level::Error
    } else if lower.contains("warn") || src == Source::Stderr {
        Level::Warn
    } else {
        Level::Info
    }
}

/// Whether `line` has a word saying something failed: `error`, `errors`, `fatal`, `panic`,
/// `panicked`, or one ending in `error` right before a `:` (`TypeError:`,
/// `json.decoder.JSONDecodeError:`, `std::runtime_error:`). A word is a run of letters, digits and
/// `_`, so `ErrorView`, `YES_ERROR`, `nw_endpoint_flow_failed_with_error` and `-Werror` aren't one;
/// tokens with a `/` (paths, URLs) are skipped, and so is a bare word that `::`, `.` or `+` joins
/// to another: a name (`crate::error::Kind`, `self.error`, `Error+Extensions.swift`).
fn error_word(line: &str) -> bool {
    let in_word = |ch: char| ch.is_alphanumeric() || ch == '_';
    let joins = ["::", ".", "+"];
    line.split_whitespace().filter(|word| !word.contains('/')).any(|tok| {
        let lower = tok.to_lowercase();
        let mut at = 0;
        while let Some(start) = lower
            .get(at..)
            .and_then(|tail| tail.find(in_word))
            .map(|i| at.saturating_add(i))
            && let Some((before, rest)) = lower.split_at_checked(start)
        {
            let len = rest.find(|ch| !in_word(ch)).unwrap_or(rest.len());
            let end = start.saturating_add(len);
            let Some((word, after)) = rest.split_at_checked(len) else {
                break;
            };
            let named = joins.iter().any(|j| {
                after.strip_prefix(j).is_some_and(|tail| tail.starts_with(in_word))
                    || before.strip_suffix(j).is_some_and(|head| head.ends_with(in_word))
            });
            if (matches!(word, "error" | "errors" | "fatal" | "panic" | "panicked") && !named)
                || (word.ends_with("error") && after.starts_with(':') && !after.starts_with("::"))
            {
                return true;
            }
            at = end;
        }
        false
    })
}

/// Whether `line` (`plain`) is one of cargo's own `{verb:>12} …` status lines: of a build, a test
/// run, `cargo doc`/ `package`/`install`/`update`/`clean`/`fix`. Not `Blocking`, a warning
/// (`waits_for_lock`).
pub(super) fn cargo_status(line: &str) -> bool {
    let verbs = [
        "Finished",
        "Running",
        "Doc-tests",
        "Compiling",
        "Checking",
        "Documenting",
        "Scraping",
        "Generated",
        "Opening",
        "Executable",
        "Building",
        "Fresh",
        "Dirty",
        "Updating",
        "Locking",
        "Downloading",
        "Downloaded",
        "Unpacking",
        "Adding",
        "Removing",
        "Removed",
        "Upgrading",
        "Downgrading",
        "Unchanged",
        "Packaging",
        "Packaged",
        "Archiving",
        "Verifying",
        "Uploading",
        "Uploaded",
        "Waiting",
        "Published",
        "Installing",
        "Installed",
        "Replacing",
        "Replaced",
        "Ignored",
        "Summary",
        "Creating",
        "Cleaning",
        "Vendoring",
        "Fixing",
        "Fixed",
        "Migrating",
    ];
    let verb = line.get(..12).map(str::trim_start).unwrap_or_default();
    line.as_bytes().get(12) == Some(&b' ') && verbs.contains(&verb)
}

/// Whether `line` (`plain`) is one of `SwiftPM`'s own status lines: a build step `[25 / 36]
/// ProbeTests-product` (thin spaces, Swift 6.4; `[25/36] Compiling …` before) that carries no
/// diagnostic, `Building for debugging...`, `Build complete! (5,30 sec)`, or a dependency's
/// `Fetching https://…` (`Resolving`, `Computing version for`, …); the dependency lines are from
/// memory, unverified here.
fn swiftpm_status(line: &str) -> bool {
    let text = line.trim();
    let number = |word: &str| {
        !word.trim().is_empty() && word.trim().bytes().all(|byte| byte.is_ascii_digit())
    };
    let step = text
        .strip_prefix('[')
        .and_then(|rest| rest.split_once(']'))
        .and_then(|(counts, rest)| Some((counts.split_once('/')?, rest)));
    let is_step = step.is_some_and(|((n, total), rest)| {
        number(n) && number(total) && !error_word(rest) && !rest.to_lowercase().contains("warning:")
    });
    let builds = ["Building for ", "Build complete!", "Build of product '"]
        .iter()
        .any(|prefix| text.starts_with(prefix));
    let verbs = [
        "Fetching ",
        "Fetched ",
        "Updating ",
        "Updated ",
        "Resolving ",
        "Computing version for ",
        "Computed ",
        "Creating working copy for ",
        "Working copy of ",
    ];
    let package = verbs.iter().find_map(|verb| text.strip_prefix(verb)).is_some_and(|rest| {
        ["https://", "http://", "ssh://", "git@"]
            .iter()
            .any(|scheme| rest.starts_with(scheme))
    });
    is_step || builds || package || text == "[Planning deferred tasks]"
}

/// Whether an app's own stderr `line` says the process is crashing: the Swift runtime's
/// `[File.swift:12: ]Fatal error: …`, `Precondition failed: …`, `Assertion failed: …`, `ObjC`'s
/// `*** Terminating app due to uncaught exception …`, C++'s `libc++abi: terminating …`, Rust's
/// `thread 'main' (12) panicked at …`; or a crashing compiler's (swift-frontend's, clang's) `Stack
/// dump:` and `PLEASE submit a bug report to …`.
pub(super) fn crash_line(line: &str) -> bool {
    let text = line.trim();
    [
        "Fatal error: ",
        "Precondition failed: ",
        "Assertion failed: ",
    ]
    .iter()
    .any(|marker| text.starts_with(marker) || text.contains(&format!(": {marker}")))
        || text.starts_with("*** Terminating app due to uncaught exception")
        || text.starts_with("libc++abi: terminating")
        || panicked(text)
        || text == "Stack dump:"
        || text.starts_with("PLEASE submit a bug report")
}

/// Rust's panic header, `thread 'main' panicked at src/x.rs:3:5:` (`thread 'main' (12) …` since
/// 1.9x).
pub(super) fn panicked(line: &str) -> bool {
    line.trim_start()
        .strip_prefix("thread '")
        .is_some_and(|rest| rest.contains(" panicked at "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::group;
    use crate::eco::{Cargo, Ecosystem as _, Node, Task, Xcode, XcodeTool};

    const NOT_ERRORS: [(Source, &str); 11] = [
        (
            Source::Stderr,
            "2026-10-29 15:58:16.192767+0100 Demo_Dev[41709:12033784] [connection] \
            nw_endpoint_flow_failed_with_error [C5.1.1.1 \u{2026}]",
        ),
        (Source::Stdout, "/x/UI/Scenes/Error/ErrorView.swift"),
        // A file, a module path or a member named after errors (`swift build`; a passing cargo
        // test).
        (Source::Stdout, "[3/9] Compiling Feed Error+Extensions.swift"),
        (Source::Stdout, "Compiling Error+Extensions.swift"),
        (Source::Stdout, "test validation_error::rejects_empty ... ok"),
        (Source::Stdout, "test error::tests::maps_io ... ok"),
        (Source::Stdout, "test error::tests::slow ... ignored"),
        (Source::Stdout, "ok 3 - maps a decode error to the empty feed"),
        (Source::Stdout, "# Subtest: handles an error"),
        (Source::Stdout, "\u{10065f}  Test \"handles an error\" skipped."),
        (Source::Stdout, "loaded crate::error::Kind from self.error"),
    ];

    const CRASHES: [&str; 11] = [
        "thread 'tests::fails' panicked at src/lib.rs:15:9:",
        "thread 'main' panicked at src/x.rs:3:5:",
        "error: test failed, to rerun pass `-p collie --bin collie`",
        // swift-frontend crashing, under `swift build`.
        "Stack dump:",
        "PLEASE submit a bug report to https://github.com/swiftlang/swift/issues and include the \
        crash backtrace.",
        "error: compile command failed due to signal 6 (use -v to see invocation)",
        // A Swift test binary crashing.
        "Fatal error: Unexpectedly found nil while unwrapping an Optional value",
        "Swift/ContiguousArrayBuffer.swift:690: Fatal error: Index out of range",
        "** BUILD FAILED **",
        "** TEST BUILD FAILED **",
        "** TEST FAILED **",
    ];

    const QUALIFIED_ERRORS: [&str; 4] = [
        "json.decoder.JSONDecodeError: Expecting value: line 1 column 1 (char 0)",
        "requests.exceptions.HTTPError: 404 Client Error: Not Found for url",
        "Exception in thread \"main\" java.lang.OutOfMemoryError: Java heap space",
        "std::runtime_error: boom",
    ];

    const ERROR_WORDS: [&str; 5] = [
        "error[E0425]: cannot find value",
        "TypeError: x is undefined",
        "Underlying error: unexpected end of file",
        "Error: boom",
        "failed with an error.",
    ];

    #[test]
    fn the_heuristic_reads_error_words_not_substrings() {
        for (src, line) in NOT_ERRORS {
            assert_ne!(heuristic(src, line), Level::Error, "{line}");
        }
        assert_eq!(
            heuristic(Source::Stdout, "test validation_error::rejects_empty ... ok"),
            Level::Info,
            "a passing test"
        );
        for line in ERROR_WORDS.iter().chain(&CRASHES).chain(&QUALIFIED_ERRORS) {
            assert_eq!(heuristic(Source::Stdout, line), Level::Error, "{line}");
        }
        assert_eq!(heuristic(Source::Stdout, "[!] careful"), Level::Warn);
        // A wrapped cargo's (`sh -c 'cargo build'`, `mise run build`) status lines, named after
        // errors too.
        for line in [
            "   Compiling error-chain v0.12.4",
            "    Checking thiserror v2.0.12",
            "    Finished `dev` profile [unoptimized + debuginfo] target(s) in 4.20s",
        ] {
            assert_eq!(heuristic(Source::Stderr, line), Level::Info, "{line}");
        }
        // `swift test`'s (Swift 6.4, piped); SwiftPM's dependency lines from memory, unverified.
        let swiftpm = [
            "Building for debugging...",
            "[Planning deferred tasks]",
            "[25\u{2009}/\u{2009}36]",
            "[26\u{2009}/\u{2009}37] ProbeTests-product",
            "Build complete! (5,30 sec)",
            "[3/9] Compiling Feed Error+Extensions.swift",
            "Fetching https://github.com/apple/swift-argument-parser",
            "Computing version for https://github.com/apple/swift-argument-parser",
            "Resolving https://github.com/apple/swift-argument-parser at 1.5.0",
        ];
        for line in swiftpm {
            assert_eq!(heuristic(Source::Stderr, line), Level::Info, "{line}");
        }
        assert_eq!(
            heuristic(
                Source::Stderr,
                "/x/Sources/Probe/Probe.swift:3:9: warning: initialization of immutable value 'x' \
                was never used"
            ),
            Level::Warn
        );
        assert_eq!(
            heuristic(
                Source::Stderr,
                "/x/Sources/Probe/Probe.swift:3:9: error: cannot find 'y' in scope"
            ),
            Level::Error
        );
        assert_eq!(heuristic(Source::Stderr, "error: fatalError"), Level::Error);
        assert_eq!(
            heuristic(Source::Stderr, "[2/5] error: boom"),
            Level::Error,
            "a step's diagnostic"
        );
        assert_eq!(
            heuristic(Source::Stderr, "[2/5] /x/a.swift:3:9: warning: unused"),
            Level::Warn,
            "a step's diagnostic"
        );
        let records = group(
            &[
                "[3/9] Compiling x.swift",
                "/x/x.swift:3:9: error: cannot find 'y' in scope",
            ],
            |head, line| Task.continues(head, line),
        );
        let levels: Vec<_> = records
            .iter()
            .map(|record| Task.classify(Source::Stderr, record.lines().next().unwrap()).0)
            .collect();
        assert_eq!(
            levels,
            [Level::Info, Level::Error],
            "the diagnostic after a step is its own record: {records:?}"
        );
        assert_eq!(heuristic(Source::Stderr, "Updating the index"), Level::Warn, "not a package's");
        assert_eq!(
            heuristic(Source::Stderr, "  \u{279c}  Local:   http://localhost:5173/"),
            Level::Warn,
            "vite's, no skipped test"
        );
    }

    #[test]
    fn swiftc_excerpt_lines_continue_their_diagnostic() {
        // From two apps' xcodebuild logs.
        for yes in [
            " 85 |                 geometry.size.height * \
            (activity.ignoresVerticalContainerSafeArea",
            "589 | ",
            "588 | }",
            "    |                                    `- warning: main actor-isolated property \
            'isOnInnerDisplay' can not be referenced",
            "    |         `- note: property declared here",
            "   |   |           `- warning: type 'Status' does not conform to the 'Sendable' \
            protocol",
            "    +--- macro expansion @CasePathable ---------------------------------",
            "     +----------------------------------------------------------------",
            "   :",
            "`- /Users/dev/myapp/Projects/Settings/Sources/Settings.swift:29:29: note: expanded \
            code originates here",
            "/Users/dev/demo/Packages/StepFlow/Module/Sources/Views/StepPagerView.swift:587:9: \
            note: property declared here",
        ] {
            assert!(Xcode.continues("", yes), "{yes}");
            assert!(
                Task.continues("", yes) && XcodeTool.continues("", yes),
                "an exec's `swift build` too: {yes}"
            );
        }
        for no in [
            "/Users/dev/demo/Packages/StepFlow/Module/Sources/Views/StepContainerView.swift:85:95: \
            warning: main actor-isolated property",
            "/x/A.swift:3:9: error: cannot find 'x' in scope",
            "macro expansion @CasePathable:48:74: error: cannot find type 'ClientSequenceUpdate' \
            in scope",
            "SwiftCompile normal arm64 Compiling\\ StepContainerView.swift \
            /x/StepContainerView.swift (in target 'StepFlow' from project 'Demo')",
            "Compiling StepContainerView.swift",
            "** BUILD FAILED **",
            "",
            "note: Removed stale file '/x/build'",
            "[#DeprecatedDeclaration]: \
            <https://docs.swift.org/compiler/documentation/diagnostics/deprecated-declaration>",
            "Test Case '-[SumTests.SumXCTests testAdds]' passed (0.001 seconds).",
        ] {
            assert!(!Xcode.continues("", no), "{no}");
        }
        assert!(
            !Cargo.continues("", "  |") && !Node.continues("", " 85 | x"),
            "their own output is grouped already, or not swiftc's"
        );
        // A task's `cargo build`: rustc's human-readable block (from a backend task's log) is one
        // record; the next `warning:` header, and xcodebuild's own unindented notes, start their
        // own.
        let rustc = [
            "warning: variant `NotPremium` is never constructed",
            "  --> crates/rest/src/security.rs:69:5",
            "   |",
            "53 | pub enum AuthorizationError {",
            "   |          ------------------ variant in this enum",
            "...",
            "69 |     NotPremium,",
            "   |     ^^^^^^^^^^",
            "   |",
            "   = note: `AuthorizationError` has a derived impl for the trait `Debug`, but this is \
            intentionally ignored during dead code analysis",
            "   = help: remove it",
            "",
            "warning: `rest` (lib) generated 1 warning",
            "   Compiling items v0.26.1 (/x/crates/items)",
            "note: Removed stale file '/x/build'",
        ];
        let recs = group(&rustc, |head, line| Task.continues(head, line));
        assert_eq!(recs.len(), 4, "{recs:#?}");
        assert_eq!(recs[0].lines().count(), 11, "the whole block, its trailing blank trimmed");
        assert!(
            recs[1].starts_with("warning: `rest`")
                && recs[2].trim_start().starts_with("Compiling items")
        );
        assert!(
            !Task.continues("", "warning: unused variable: `x`")
                && !Task.continues("", "error[E0425]: cannot find value `x` in this scope")
        );
        assert!(
            !Task.continues("", "--> no indent")
                && !Task.continues("", "note: Removed stale file '/x/build'")
        );
    }

    const NOT_DIAGNOSTICS: [&str; 5] = [
        "macro expansion @Test:9:11: warning: unused",
        "/x/SumTests.swift:10: error: -[SumTests.SumXCTests testFails] :",
        "[x] xcodebuild: error: The workspace named \"Demo\" does not contain a scheme named \
        \"Demo-Dev\".",
        "error: could not compile `rest` (lib) due to 1 previous error",
        "2026-10-29 16:04:10.946737+0100 Demo_Dev[41709:12037739] [system] INFO: nav",
    ];

    fn is(text: &str, kind: &str, path: &str, line: u64, col: u64, rule: Option<&str>) {
        let parsed = diagnostic(text).map(|value| {
            (
                value["kind"].as_str().unwrap().to_owned(),
                value["path"].as_str().unwrap().to_owned(),
                value["line"].as_u64().unwrap(),
                value["col"].as_u64().unwrap(),
                value["rule"].as_str().map(String::from),
            )
        });
        assert_eq!(
            parsed,
            Some((kind.into(), path.into(), line, col, rule.map(String::from))),
            "{text}"
        );
    }

    #[test]
    fn diagnostics_are_read_from_each_tools_lines() {
        // Seen in two apps' builds.
        is(
            "/Users/dev/a/ProfileClient.swift:64:30: warning: Simplify error composition",
            "warning",
            "/Users/dev/a/ProfileClient.swift",
            64,
            30,
            None,
        );
        is(
            "/Users/dev/a/SettingsClientTests.swift:12:28: error: 'Cache' requires the types \
            'String' a",
            "error",
            "/Users/dev/a/SettingsClientTests.swift",
            12,
            28,
            None,
        );
        is(
            "/x/ApplyAPIKey.swift:24:46: warning: Empty String Violation: Prefer checking \
            `isEmpty` over comparing `string` to an empty string literal (empty_string)",
            "lint",
            "/x/ApplyAPIKey.swift",
            24,
            46,
            Some("empty_string"),
        );
        is(
            "/x/NetworkClientTests.swift:18:1: error: (emptyBraces)",
            "lint",
            "/x/NetworkClientTests.swift",
            18,
            1,
            Some("emptyBraces"),
        );
        is(
            "[!]  DemoSupport/TimelineManager.swift:94:33: 'difficulty' is deprecated: will be \
            removed in future [#DeprecatedDeclaration]",
            "warning",
            "DemoSupport/TimelineManager.swift",
            94,
            33,
            Some("DeprecatedDeclaration"),
        );
        let never = "/x/A.swift:3:9: warning: variable 'x' was never mutated; consider changing \
                    to 'let' constant [#VariableNeverMutated]";
        is(never, "warning", "/x/A.swift", 3, 9, Some("VariableNeverMutated"));
        assert_eq!(
            diagnostic(never).unwrap()["message"],
            "variable 'x' was never mutated; consider changing to 'let' constant",
            "the group off the message"
        );
        is(
            "[!]  /x/SpeechService.swift:132:20: Todo Violation: TODOs should be resolved \
            (Propagate error in\u{2026})",
            "lint",
            "/x/SpeechService.swift",
            132,
            20,
            None,
        );
        let rustc = "warning: struct `PremiumAuthentication` is never constructed\n  --> \
                    crates/rest/src/security.rs:45:12\n   |\n45 | struct PremiumAuthentication;";
        is(rustc, "warning", "crates/rest/src/security.rs", 45, 12, None);
        assert_eq!(
            diagnostic(rustc).unwrap()["message"],
            "struct `PremiumAuthentication` is never constructed"
        );
        // From tsc's docs, not seen live.
        is(
            "src/a.ts(12,5): error TS2322: Type 'string' is not assignable to type 'number'.",
            "error",
            "src/a.ts",
            12,
            5,
            None,
        );
        is(
            "src/a.ts:12:5 - error TS2322: Type 'string' is not assignable to type 'number'.",
            "error",
            "src/a.ts",
            12,
            5,
            None,
        );
        for none in NOT_DIAGNOSTICS {
            assert_eq!(diagnostic(none), None, "{none}");
        }
    }

    #[test]
    fn failed_tests_are_errors_and_lock_waits_warnings() {
        let level = |line: &str| heuristic(Source::Stdout, line);
        // Captured: node 22 `node --test` piped, libtest, pytest 9 (plain and --color=yes), go
        // 1.27.
        let captured = [
            "not ok 1 - fails",
            "    not ok 1 - sub fails",
            "test bad ... FAILED",
            "test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; \
            finished in 0.00s",
            "FAILED tests/test_x.py::test_bad - assert 1 == 2",
            "========================= 1 failed, 1 passed in 0.02s ==========================",
            "\x1b[31mFAILED\x1b[0m tests/test_x.py::\x1b[1mtest_bad\x1b[0m - assert 1 == 2",
            "\x1b[31m======================== \x1b[31m\x1b[1m1 failed\x1b[0m, \x1b[32m1 \
            passed\x1b[0m\x1b[31m in 0.03s\x1b[0m\x1b[31m ========================\x1b[0m",
            "--- FAIL: TestBad (0.00s)",
            "    --- FAIL: TestBad/sub (0.00s)",
            "FAIL\texample.com/gop\t0.227s",
            "FAIL",
            // xcodebuild 27 test-without-building, macOS destination (more in
            // xcodebuild-test-fail.txt).
            "\u{100884} Test failsSwiftTesting() recorded an issue at SumTests.swift:6:34: \
            Expectation failed: Sum.add(1, 2) == 4",
            "** TEST EXECUTE FAILED **",
        ];
        // From the brief or memory: jest, vitest, xcodebuild's `test` action.
        let recalled = [
            "  \u{2715} adds (3 ms)",
            " \u{d7} src/sum.test.ts > adds",
            " FAIL  src/sum.test.ts > adds",
            "** TEST FAILED **",
        ];
        for line in captured.iter().chain(&recalled) {
            assert_eq!(level(line), Level::Error, "{line:?}");
        }
        for line in [
            "ok 1 - passes",
            "test good ... ok",
            "==== 2 passed in 0.01s ====",
            "GET /tests/failed 200",
            "--- PASS: TestGood (0.00s)",
            "Failover to replica",
        ] {
            assert_eq!(level(line), Level::Info, "{line:?}");
        }
        let locks = [
            "    Blocking waiting for file lock on build directory",
            // `CARGO_TERM_COLOR=always`, captured from cargo 1.96.
            "\x1b[1m\x1b[92m    Blocking\x1b[0m waiting for file lock on package cache",
            "warning Waiting for the other yarn instance to finish (pid 4242, inside \"/r\")",
            concat!(
                "error: unable to attach DB: error: accessing build database ",
                r#""/d/XCBuildData/build.db": "#,
                "database is locked Possibly there are two concurrent builds running in the same \
                filesystem location."
            ),
        ];
        for line in locks {
            assert_eq!(heuristic(Source::Stderr, line), Level::Warn, "{line:?}");
        }
        assert_eq!(Xcode.classify(Source::Build, locks[3]).0, Level::Warn);
        assert!(
            !waits_for_lock("SQLite error: database is locked"),
            "an app's own lock error stays an error"
        );
    }
}

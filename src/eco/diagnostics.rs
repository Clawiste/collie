use super::classify::{place, plain};
use serde_json::{Value, json};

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

/// tsc's `<path>(<line>,<col>): …`.
fn tsc_place(text: &str) -> Option<(&str, u64, u64, &str)> {
    let (head, rest) = text.split_once("): ")?;
    let (path, at) = head.rsplit_once('(')?;
    let (line, col) = at.split_once(',')?;
    Some((path, line.parse().ok()?, col.parse().ok()?, rest))
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn a_tsc_path_with_parentheses_is_read_whole() {
        let route = "app/(auth)/page.tsx(12,5): error TS2322: Type '(a: string) => void' is not \
                    assignable (x): y.";
        is(route, "error", "app/(auth)/page.tsx", 12, 5, None);
        assert_eq!(
            diagnostic(route).unwrap()["message"],
            "Type '(a: string) => void' is not assignable (x): y."
        );
    }
}

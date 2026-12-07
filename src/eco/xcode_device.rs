use super::classify::crash_line;
use super::{Ctx, Ecosystem, Level, Platform, Resource, Source, Target, Xcode};
use anyhow::Result;
use std::ops::Range;
use std::path::Path;
use std::process::Command;

/// An Xcode app's run phase on a physical device, where the app's unified log arrives mirrored to
/// stderr as `<date> <time>.<µs><tz> <process>[<pid>:<tid>] <message>`, a message's further lines
/// unprefixed. Its own reader (as `XcodeTool` is) because only a run knows it is on a device:
/// simulator runs and xctest print prefixed `NSLog` lines that keep Xcode's rules.
pub(crate) struct XcodeDevice;

impl Ecosystem for XcodeDevice {
    fn id(&self) -> &'static str {
        Xcode.id()
    }

    fn detect(&self, dir: &Path) -> Result<Vec<Target>> {
        Xcode.detect(dir)
    }

    fn needs(&self, target: &Target) -> Vec<Resource> {
        Xcode.needs(target)
    }

    fn build(&self, target: &Target, ctx: &Ctx) -> Option<Command> {
        Xcode.build(target, ctx)
    }

    fn run(&self, target: &Target, ctx: &Ctx) -> Command {
        Xcode.run(target, ctx)
    }

    /// A mirrored line's level is the message's own (`message_level`), a crash line's Error;
    /// anything else, Xcode's rules.
    fn classify(&self, src: Source, line: &str) -> (Level, String) {
        match mirrored(line) {
            Some(at) => (message_level(line.get(at..).unwrap_or_default()), line.into()),
            None if crash_line(line) => (Level::Error, line.into()),
            None => Xcode.classify(src, line),
        }
    }

    fn launched(&self, src: Source, line: &str) -> bool {
        Xcode.launched(src, line)
    }

    /// An unprefixed line continues a mirrored message (error words and all: an app's error dump is
    /// one message), or a crash line with what follows it. A crash or abort line (`crash_line`)
    /// starts its own record, so it can't hide in the info record before it; devicectl's own lines
    /// and the app's prints start records too.
    fn continues(&self, open: &str, line: &str) -> bool {
        mirrored(line).is_none()
            && !crash_line(line)
            && (mirrored(open).is_some() || crash_line(open))
    }

    fn platform(&self) -> Option<&'static dyn Platform> {
        Xcode.platform()
    }
}

/// Where the message starts in a line the unified log mirrored to stderr
/// (`2026-10-29 15:58:06.441197+0100 Demo_Dev[41709:12033783] …`); None for any other line.
fn mirrored(line: &str) -> Option<usize> {
    let stamp = line.get(..31)?.as_bytes();
    let digits = |range: Range<usize>| {
        stamp.get(range).is_some_and(|digits| digits.iter().all(u8::is_ascii_digit))
    };
    let seps = [
        (4, b'-'),
        (7, b'-'),
        (10, b' '),
        (13, b':'),
        (16, b':'),
        (19, b'.'),
    ]
    .iter()
    .all(|&(i, byte)| stamp.get(i) == Some(&byte));
    let ok = seps
        && matches!(stamp.get(26), Some(b'+' | b'-'))
        && [0..4, 5..7, 8..10, 11..13, 14..16, 17..19, 20..26, 27..31]
            .into_iter()
            .all(digits);
    if !ok || line.as_bytes().get(31) != Some(&b' ') {
        return None;
    }
    // `<process>[<pid>:<tid>] `: the process name may hold spaces and brackets, so the first
    // `[digits:digits] `.
    line.get(32..)?.match_indices('[').find_map(|(i, _)| {
        let rest = line.get(i.saturating_add(32 + 1)..)?;
        let (ids, _) = rest.split_once("] ")?;
        let (pid, tid) = ids.split_once(':')?;
        let num = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
        (num(pid) && num(tid))
            .then_some(i.saturating_add(32 + 1).saturating_add(ids.len()).saturating_add(2))
    })
}

/// A mirrored message's level: its first word past any leading `[…]` tags (the category, Firebase's
/// `[I-ACS…]`) and emoji, `<>`/`[]`/`:` trimmed, when that is a level word in any case (`🐛 DEBUG:`,
/// `<Notice>`, `ERROR`); else Error when `error`, `fault` or `critical` is a word anywhere; else
/// Info.
// ponytail: a level word must lead the message (a passing "…to debug" doesn't count); per-app
// markers if one leads with something else.
fn message_level(message: &str) -> Level {
    let mut msg = message.trim_start();
    // Leading `[…]` groups, nested ones too (`[[FirebaseAnalytics]]`).
    while msg.starts_with('[') {
        let mut depth = 0_i32;
        let end = msg.char_indices().find_map(|(i, ch)| {
            depth = depth.saturating_add(match ch {
                '[' => 1_i32,
                ']' => -1_i32,
                _ => 0_i32,
            });
            (depth == 0_i32).then_some(i.saturating_add(1))
        });
        let Some(stop) = end else { break };
        msg = msg.get(stop..).unwrap_or_default().trim_start();
    }
    let lead = msg.split_whitespace().find(|w| w.chars().any(|ch| ch.is_ascii_alphabetic()));
    let lead_word = lead.map(|w| {
        w.trim_matches(|ch| matches!(ch, '<' | '>' | '[' | ']' | ':'))
            .to_ascii_lowercase()
    });
    match lead_word.as_deref() {
        Some("debug") => Level::Debug,
        Some("info" | "notice") => Level::Info,
        Some("warn" | "warning") => Level::Warn,
        Some("error" | "fault" | "critical") => Level::Error,
        _ if message
            .split(|ch: char| !ch.is_alphanumeric() && ch != '_')
            .any(|w| matches!(w.to_ascii_lowercase().as_str(), "error" | "fault" | "critical")) =>
        {
            Level::Error
        }
        _ => Level::Info,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::group;
    use crate::eco::testkit::*;
    use serde_json::json;
    use std::collections::HashMap;
    use std::fs;

    fn shape(ls: &[&str]) -> Vec<(Level, usize)> {
        let recs = group(ls, |head, line| XcodeDevice.continues(head, line));
        recs.iter()
            .map(|record| {
                (
                    XcodeDevice.classify(Source::Stderr, record.lines().next().unwrap()).0,
                    record.lines().count(),
                )
            })
            .collect()
    }

    #[test]
    fn a_device_apps_mirrored_log_keeps_its_level_and_its_lines() {
        // Real stderr of an app's run on a phone (names neutral): entries with their
        // `Time:`/`Details:`/… lines.
        let text = fs::read_to_string(fixture("device-stderr.txt")).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        let recs = group(&lines, |head, line| XcodeDevice.continues(head, line));
        assert_eq!(
            shape(&lines),
            [
                (Level::Info, 1),
                (Level::Info, 4),
                (Level::Info, 6),
                (Level::Warn, 7)
            ],
            "no level word reads as info: {recs:#?}"
        );
        assert_levels_of_app_lines();
        // A crash or abort line starts its own record, at error, and keeps the lines after it up to
        // the next mirrored one.
        assert_eq!(
            shape(&[lines[1], "X.swift:12: Fatal error: boom"]),
            [(Level::Info, 1), (Level::Error, 1)]
        );
        assert_eq!(
            shape(&[
                lines[1],
                "Precondition failed: bad state",
                "  at frame 1",
                lines[0]
            ]),
            [(Level::Info, 1), (Level::Error, 2), (Level::Info, 1)]
        );
        assert!(
            crash_line(
                "*** Terminating app due to uncaught exception 'NSInvalidArgumentException'"
            ) && crash_line("libc++abi: terminating due to uncaught exception")
        );
        assert!(
            !crash_line("Details: Error Domain=NSURLErrorDomain Code=-999")
                && !crash_line("  \"error\": .string(")
        );
        // An app's own multi-line error message (an app on a phone) is one record, error words and
        // all.
        let dump_text = fs::read_to_string(fixture("device-error-dump.txt")).unwrap();
        let dump: Vec<&str> = dump_text.lines().collect();
        assert_eq!(shape(&dump), [(Level::Error, dump.len() - 1), (Level::Debug, 1)]);
        // devicectl's own lines (stdout, before the app's) stay records of their own, as do the
        // app's prints.
        let devicectl = [
            "App installed:",
            "\u{2022} bundleID: com.example.demo.dev",
            "Launched application with com.example.demo.dev bundle identifier.",
            "Waiting for the application to terminate\u{2026}",
        ];
        assert_eq!(group(&devicectl, |head, line| XcodeDevice.continues(head, line)).len(), 4);
        assert_eq!(
            XcodeDevice
                .classify(Source::Stderr, "Waiting for the application to terminate\u{2026}")
                .0,
            Xcode
                .classify(Source::Stderr, "Waiting for the application to terminate\u{2026}")
                .0,
            "unprefixed: Xcode's rules"
        );
        assert!(XcodeDevice.launched(Source::Stdout, devicectl[2]));
        // Xcode's own rules are untouched: a simulator run's ndjson, and xctest's prefixed NSLog
        // lines in a test run.
        let ndjson =
            r#"{"eventMessage":"hello","messageType":"Debug","subsystem":"com.example.demo"}"#;
        assert_eq!(Xcode.classify(Source::Stdout, ndjson), (Level::Debug, "hello".into()));
        assert!(!Xcode.continues(lines[1], lines[2]), "only a device run joins unprefixed lines");
        let nslog = "2026-10-30 12:57:21.976292+0100 xctest[44560:63578734] [authentication] x";
        assert_eq!(mirrored(nslog).and_then(|at| nslog.get(at..)), Some("[authentication] x"));
        assert_eq!(mirrored("2026-10-30 12:57:21 xctest[44560:63578734] x"), None);
        assert_device_launch_env();
    }

    fn assert_levels_of_app_lines() {
        // Not seen from that app on a device yet (it logs debug only once this ships): a probe
        // app's line, and the app's own markers.
        let level = |line: &str| XcodeDevice.classify(Source::Stderr, line).0;
        let at = |msg: &str| {
            level(&format!("2026-10-30 16:45:41.006930+0100 Demo_Dev[41709:12033783] {msg}"))
        };
        assert_eq!(at("[system] DEBUG: probe"), Level::Debug);
        assert_eq!(
            level("2026-10-30 16:45:41.006930+0100 Demo Dev[1:2] [system] \u{1f41b} DEBUG: x"),
            Level::Debug,
            "a process name with a space"
        );
        assert_eq!(at("[system] \u{2139}\u{fe0f} INFO: x"), Level::Info);
        assert_eq!(at("[system] \u{26a0}\u{fe0f} WARN: x"), Level::Warn);
        assert_eq!(at("[system] \u{1f6a8} ERROR: x"), Level::Error);
        assert_eq!(
            at("<Notice> fault-tolerant"),
            Level::Info,
            "the leading word wins over one further on"
        );
        // From the device logs: a level word must lead; an error word anywhere still makes an
        // error.
        assert_eq!(
            at("CoreText performance note: Set a breakpoint on CTFontLogSuboptimalRequest to \
                debug."),
            Level::Info
        );
        assert_eq!(
            at(
                "[[FirebaseAnalytics]] 12.19.2 - [FirebaseAnalytics][I-ACS023008] To enable debug \
                logging set the following application argument: -FIRAnalyticsDebugEnabled"
            ),
            Level::Info
        );
        assert_eq!(
            at("[[GULNetwork]] 12.19.2 - [GULNetwork][I-NET000000] \
                <Google/Utilities/Network/ERROR> Encounter network error. Code, error: -1009"),
            Level::Error
        );
        assert_eq!(
            at("[connection] nw_endpoint_flow_failed_with_error [C3.1.1 ::.0 in_progress \
                channel-flow"),
            Level::Info,
            "`failed_with_error` is no whole word"
        );
    }

    fn assert_device_launch_env() {
        // A device launch asks for debug-level mirroring, over the caller's env.
        let target = Target {
            name: "A".into(),
            ecosystem: "xcode".into(),
            dir: "/w".into(),
            kind: "app".into(),
            package: None,
            needs_port: false,
            port: None,
            cargo_target_dir: None,
            offload: None,
            profile: None,
        };
        let settings = json!({
            "TARGET_BUILD_DIR": "/b",
            "WRAPPER_NAME": "A.app",
            "PRODUCT_BUNDLE_IDENTIFIER": "a.b"
        });
        let mut xb = Command::new("xcodebuild");
        _ = xb.env("DEVICECTL_CHILD_OS_ACTIVITY_MODE", "info");
        let env = |ctx: &Ctx| -> HashMap<String, String> {
            let cmd = Xcode::launch_script(&target, ctx, &settings, &xb);
            cmd.get_envs()
                .filter_map(|(key, value)| Some((key.to_str()?.into(), value?.to_str()?.into())))
                .collect()
        };
        let phone = env(&Ctx {
            device: Some("P".into()),
            ..Default::default()
        });
        assert_eq!(
            (
                phone["DEVICECTL_CHILD_OS_ACTIVITY_MODE"].as_str(),
                phone["DEVICECTL_CHILD_OS_ACTIVITY_DT_MODE"].as_str()
            ),
            ("debug", "enable")
        );
        assert_eq!(
            env(&Ctx {
                simulator: Some("U".into()),
                ..Default::default()
            })["DEVICECTL_CHILD_OS_ACTIVITY_MODE"],
            "info",
            "a simulator's: untouched"
        );
    }
}

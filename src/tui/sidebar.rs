use super::draw::{chip, fit_tabs, progress_text};
use super::fmt::{SEP, ago, level_style, text};
use super::state::inside;
use super::{Act, App, Focus, TABS};
use crate::daemon::{At as _, now_ms, quiet, who};
use crate::eco::Level;
use ratatui_core::layout::Rect;
use ratatui_core::style::{Style, Stylize as _};
use ratatui_core::terminal::Frame;
use ratatui_core::text::{Line, Span};
use ratatui_widgets::block::Block;
use serde_json::Value;
use std::fs;
use std::fs::DirEntry;
use std::path::Path;

/// A lease's index among the selectable ones, and its id.
type LeaseAt = (usize, u64);

impl App {
    /// Every live process, under section headers; the window follows the picked one, and the title
    /// counts what is out of view.
    pub(super) fn draw_running(&mut self, frame: &mut Frame<'_>, area: Rect) {
        let secs: Vec<&'static str> = self.running.iter().map(|(section, _)| *section).collect();
        let mut rows: Vec<(Option<usize>, &'static str)> = vec![];
        for (i, section) in secs.iter().enumerate() {
            if heads(&secs, i) {
                rows.push((None, section));
            }
            rows.push((Some(i), section));
        }
        let height = usize::from(area.height.saturating_sub(2));
        let sel = self.live_row();
        let at = rows.iter().position(|(row, _)| row.is_some() && *row == sel).unwrap_or(0);
        let first =
            window(&rows.iter().map(|(row, _)| row.is_none()).collect::<Vec<_>>(), at, height);
        let below = rows.len().saturating_sub(first.saturating_add(height));
        let mut title = format!("running {}", self.running.len());
        if first > 0 {
            title = format!("{title} \u{2191}{first}");
        }
        if below > 0 {
            title = format!("{title} \u{2193}{below}");
        }
        let block = Block::bordered().title(title).border_style(if self.focus == Focus::Running {
            Style::new().cyan()
        } else {
            Style::new()
        });
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let (me, now) = (crate::holder(), now_ms());
        for (row_index, (i, section)) in rows.into_iter().skip(first).take(height).enumerate() {
            let row_y = inner.y.saturating_add(u16::try_from(row_index).unwrap_or(u16::MAX));
            let row = Rect::new(inner.x, row_y, inner.width, 1);
            let Some(index) = i else {
                frame.render_widget(Line::from(section).dim().italic(), row);
                continue;
            };
            let Some((_, proc)) = self.running.get(index) else {
                continue;
            };
            let mut spans = vec![
                Span::raw(format!(
                    "{} {} ",
                    if sel == Some(index) { "\u{203a}" } else { " " },
                    text(&proc["target"])
                )),
                badge(proc),
            ];
            if let Some(progress) = progress_text(&proc["progress"], inner.width < 40) {
                spans.push(format!(" {progress}").dim());
            }
            if proc["kind"] == "exec" {
                spans.push(" (exec)".dim());
            }
            if proc["scope"] == "build-only" {
                spans.push(" (build only)".dim());
            }
            if let Some(quiet) = quiet_text(proc, now) {
                spans.push(format!(" {quiet}").yellow());
            }
            if text(&proc["holder"]) != me {
                spans
                    .push(format!(" {}", who(text(&proc["holder"]), proc["agent"].as_str())).dim());
            }
            if section.starts_with("other") {
                spans.push(
                    format!(
                        "{SEP}{}",
                        Path::new(text(&proc["dir"]))
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                    )
                    .dim(),
                );
            }
            spans.push(
                format!(" {}", ago(now.saturating_sub(proc["since"].as_u64().unwrap_or(now))))
                    .dim(),
            );
            let line = Line::from(spans);
            frame.render_widget(if sel == Some(index) { line.reversed() } else { line }, row);
            self.hits.push((row, Act::Live(index)));
        }
    }

    /// The tab strip over the block's top border, then the open tab inside it.
    pub(super) fn draw_tabs(&mut self, frame: &mut Frame<'_>, area: Rect) {
        let focused = self.focus == self.tab;
        let block = Block::bordered().border_style(if focused {
            Style::new().cyan()
        } else {
            Style::new()
        });
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let line = Rect {
            x: area.x.saturating_add(1),
            height: 1,
            width: area.width.saturating_sub(2),
            ..area
        };
        let failed = self
            .results
            .values()
            .flat_map(|(_, results)| results["tests"].as_array().into_iter().flatten())
            .filter(|test| test["status"] == "failed")
            .count();
        let chips_for = |counts: bool, short: bool| -> Vec<(Span<'static>, Option<Act>)> {
            let n = |tab| match tab {
                Focus::Dibs if self.leases() > 0 => (format!(" {}", self.leases()), Style::new()),
                Focus::Tests if failed > 0 => {
                    (format!(" \u{2717}{failed}"), level_style(Level::Error))
                }
                Focus::Dibs | Focus::Tests | Focus::Running | Focus::History | Focus::Logs => {
                    (String::new(), Style::new())
                }
            };
            TABS.iter()
                .map(|&(tab, label, short_label)| {
                    let (count, style) = n(tab);
                    let (span, act) = chip(
                        &format!(
                            "{}{}",
                            if short { short_label } else { label },
                            if counts { count.as_str() } else { "" }
                        ),
                        tab == self.tab,
                        Act::Tab(tab),
                    );
                    (span.patch_style(style), act)
                })
                .collect()
        };
        let chips = fit_tabs(line.width, chips_for);
        self.strip(frame, line, chips);
        match self.tab {
            Focus::History => self.draw_history(frame, inner),
            Focus::Dibs => self.draw_leases(frame, inner),
            Focus::Tests => self.draw_tests(frame, inner),
            Focus::Running | Focus::Logs => {}
        }
    }

    /// Every ended run, newest first; another worktree's dimmed, with its name.
    fn draw_history(&mut self, frame: &mut Frame<'_>, inner: Rect) {
        if self.runs.is_empty() {
            frame.render_widget(
                Line::from(" no ended runs").dim(),
                Rect { height: 1.min(inner.height), ..inner },
            );
            return;
        }
        let height = usize::from(inner.height);
        let at = self.run_row();
        // The window follows the picked run.
        let first = at.map_or(0, |index| index.saturating_add(1).saturating_sub(height));
        let now = now_ms();
        for (index, run) in self.runs.iter().enumerate().skip(first).take(height) {
            let dir = Path::new(text(&run["dir"]));
            let mut spans = vec![Span::raw(format!(
                "{} {} ",
                if at == Some(index) { "\u{203a}" } else { " " },
                text(&run["target"])
            ))];
            spans.extend(run_badge(run, now));
            if run["scope"] == "some-tests" {
                spans.push(" (only)".dim());
            } else if run["scope"] == "build-only" {
                spans.push(" (build only)".dim());
            }
            let here = inside(&self.root, dir);
            if !here {
                spans.push(
                    format!("{SEP}{}", dir.file_name().unwrap_or_default().to_string_lossy())
                        .into(),
                );
            }
            let line = Line::from(spans);
            let styled = if here { line } else { line.dim() };
            let row = Rect::new(
                inner.x,
                inner
                    .y
                    .saturating_add(u16::try_from(index.saturating_sub(first)).unwrap_or(u16::MAX)),
                inner.width,
                1,
            );
            frame.render_widget(if at == Some(index) { styled.reversed() } else { styled }, row);
            self.hits.push((row, Act::Past(index)));
        }
    }

    /// Leases, each selectable (one or two rows), then the dim queue; the window follows the
    /// selection.
    fn draw_leases(&mut self, frame: &mut Frame<'_>, inner: Rect) {
        let now = now_ms();
        let holder = |lease: &Value| who(text(&lease["holder"]), lease["agent"].as_str());
        let mut rows: Vec<(Line<'_>, Option<LeaseAt>)> = vec![];
        for (i, lease) in self.status.at("leases").as_array().into_iter().flatten().enumerate() {
            let age = ago(now.saturating_sub(lease["acquired_at"].as_u64().unwrap_or(now)));
            let sim = if lease["device"].is_object() {
                &lease["device"]
            } else {
                &lease["simulator"]
            };
            let what = match (sim["name"].as_str(), lease["service"].is_object()) {
                _ if lease["resource"] == "build" => {
                    format!("{} ", lease["name"].as_str().unwrap_or("build slot"))
                }
                (Some(name), _) => format!("{name} "),
                (None, true) => format!("{} :{} ", text(&lease["resource"]), lease["port"]),
                (None, false) => format!(":{} ", lease["port"]),
            };
            let line = Line::from(vec![
                what.bold(),
                Span::raw(holder(lease)),
                format!(" {age}").dim(),
            ]);
            let id = lease["id"].as_u64().map(|id| (i, id));
            rows.push((line, id));
            if sim.is_object() {
                let kind = format!("  {}{SEP}{}", text(&sim["device"]), text(&sim["runtime"]));
                rows.push((Line::from(kind).dim(), id));
            }
        }
        for w in self.status.at("queue").as_array().into_iter().flatten() {
            let want = match (w.at("device").at("name").as_str(), w.at("preferred").as_u64()) {
                _ if w.at("resource") == "build" => format!(
                    "a build slot{}",
                    w.at("name").as_str().map_or(String::new(), |n| format!(" ({n})"))
                ),
                (Some(name), _) => name.to_owned(),
                (None, Some(port)) => format!(":{port}"),
                (None, None) => "any port".into(),
            };
            let process = w.at("process").as_str().map_or(String::new(), |id| format!(" ({id})"));
            rows.push((
                Line::from(format!("\u{2026} {}{process} waits for {want}", holder(w))).dim(),
                None,
            ));
        }
        if let Some(there) = remote_slots(self.status.at("builds").at("remote")) {
            rows.push((Line::from(format!("\u{21c4} {there}")).dim(), None));
        }
        if rows.is_empty() {
            frame.render_widget(
                Line::from(" no dibs").dim(),
                Rect { height: 1.min(inner.height), ..inner },
            );
            return;
        }
        self.dibs_sel = self.dibs_sel.min(self.leases().saturating_sub(1));
        let height = usize::from(inner.height);
        let at = rows
            .iter()
            .rposition(|(_, lease)| lease.is_some_and(|(i, _)| i == self.dibs_sel))
            .unwrap_or(0);
        let first = at.saturating_add(1).saturating_sub(height);
        let focused = self.focus == Focus::Dibs;
        for (index, (line, lease)) in rows.into_iter().enumerate().skip(first).take(height) {
            let row = Rect::new(
                inner.x,
                inner
                    .y
                    .saturating_add(u16::try_from(index.saturating_sub(first)).unwrap_or(u16::MAX)),
                inner.width,
                1,
            );
            let on = focused && lease.is_some_and(|(i, _)| i == self.dibs_sel);
            frame.render_widget(if on { line.reversed() } else { line }, row);
            if let Some((_, id)) = lease {
                self.hits.push((row, Act::Lease(id)));
            }
        }
    }
}

/// The first of `height` rows to show so row `at` is in view, scrolling no further than it needs;
/// `header[i]` marks section headers. Back one row when that row is a header and `at` still fits,
/// so a section's first item keeps its header.
fn window(header: &[bool], at: usize, height: usize) -> usize {
    let first = at.saturating_add(1).saturating_sub(height);
    if let Some(prev) = first.checked_sub(1)
        && header.get(prev) == Some(&true)
        && at.saturating_add(1) < first.saturating_add(height)
    {
        prev
    } else {
        first
    }
}

/// Whether row `i` of rows in sections `secs` starts a section with a header: each non-empty one,
/// except `yours` when it is all there is.
pub(super) fn heads(secs: &[&str], i: usize) -> bool {
    let first = i == 0 || secs.get(i.saturating_sub(1)) != secs.get(i);
    first && secs.iter().any(|section| *section != "yours")
}

/// A history row's outcome and when it ended, then (dim) how long it ran: `✓ 4m ago`, `✗ 65 2h
/// ago`, `⏱ 1h ago` timed out, `■ 3m ago` stopped; ` · 1m12s`. Last, so a narrow row cuts the
/// duration first.
fn run_badge(run: &Value, now: u64) -> [Span<'static>; 2] {
    let end = run["ended_at"].as_u64().unwrap_or(now);
    let mark = outcome(run);
    [
        Span::styled(format!("{} {} ago", mark.content, ago(now.saturating_sub(end))), mark.style),
        format!("{SEP}{}", ago(end.saturating_sub(run["since"].as_u64().unwrap_or(end)))).dim(),
    ]
}

/// How an ended run ended: `✓`, `✗ 65`, `✗ sig 9`, `⏱` timed out, `■` stopped.
fn outcome(run: &Value) -> Span<'static> {
    match (text(&run["state"]), run["code"].as_i64(), run["signal"].as_i64()) {
        ("exited", ..) => "\u{2713}".green(),
        ("timed-out", ..) => "\u{23f1}".red(),
        ("stopped", ..) => "\u{25a0}".dim(),
        (_, Some(code), _) => format!("\u{2717} {code}").red(),
        (_, None, Some(signal)) => format!("\u{2717} sig {signal}").red(),
        (state, None, None) => format!("\u{2717} {state}").red(),
    }
}

/// A target's `last` run in the target list, and its age: `running · 12m`, `✗ 2 failed · 4m`,
/// `✓ built · 1d` when it only `builds`; `never run` for null.
pub(super) fn last_run(last: &Value, builds: bool, now: u64) -> Span<'static> {
    if last.is_null() {
        return "never run".dim();
    }
    let failed = last.at("tests").at("failed").as_u64().unwrap_or_default();
    let state = text(&last["state"]);
    let (what, since) = match last["ended_at"].as_u64() {
        None => (state.to_owned().dim(), &last["since"]),
        Some(_) if failed > 0 => (format!("\u{2717} {failed} failed").red(), &last["ended_at"]),
        Some(_) if state == "exited" && builds => ("\u{2713} built".dim(), &last["ended_at"]),
        Some(_) if state == "exited" => ("\u{2713}".dim(), &last["ended_at"]),
        Some(_) => (outcome(last), &last["ended_at"]),
    };
    let age = ago(now.saturating_sub(since.as_u64().unwrap_or(now)));
    Span::styled(format!("{}{SEP}{age}", what.content), what.style)
}

/// The `[remote]`'s slots from `builds.remote`, e.g. `macmini: 1 of 2 slots free`, or why it takes
/// no work; None without a `[remote]`.
fn remote_slots(remote: &Value) -> Option<String> {
    let host = remote["host"].as_str()?;
    if let Some(err) = remote["error"].as_str() {
        return Some(format!("{host}: {err}"));
    }
    let n = |key: &str| remote[key].as_u64().unwrap_or_default();
    let queued = if n("queued") > 0 {
        format!(", {} queued", n("queued"))
    } else {
        String::new()
    };
    Some(format!(
        "{host}: {} of {} slots free{queued}",
        n("cap").saturating_sub(n("running")),
        n("cap")
    ))
}

/// What else holds a build queued, from `builds`: a machine short of CPU or memory, and the
/// `[remote]`'s slots.
pub(super) fn queue_note(builds: &Value) -> String {
    let short = builds["short_of"]
        .as_str()
        .map_or(String::new(), |what| format!(", machine short of {what}"));
    let there = remote_slots(&builds["remote"]).map_or(String::new(), |slots| format!("; {slots}"));
    format!("{short}{there}")
}

pub(super) fn badge(proc: &Value) -> Span<'static> {
    let state = text(proc.at("state"));
    let code = match (proc.at("code").as_i64(), proc.at("signal").as_i64()) {
        (Some(code), _) => format!("({code})"),
        (None, Some(signal)) => format!("(sig {signal})"),
        (None, None) => String::new(),
    };
    let port = proc.at("port").as_u64().map_or(String::new(), |n| format!(" :{n}"));
    let sim = proc
        .at("simulator")
        .at("name")
        .as_str()
        .or_else(|| proc.at("device").at("name").as_str())
        .map_or(String::new(), |n| format!(" {n}"));
    let lock = if proc.at("blocked") == true {
        format!("{SEP}waiting for a lock")
    } else {
        String::new()
    };
    let on = match (proc.at("remote").at("name").as_str(), proc.at("remote").at("id").is_null()) {
        (Some(host), true) => format!(" \u{2192} {host}"),
        (Some(host), false) => format!(" @{host}"),
        (None, _) => String::new(),
    };
    let text = format!("[{state}{code}{port}{sim}{on}{lock}]");
    match state {
        "running" => text.green(),
        "building" | "queued" => text.yellow(),
        "crashed" | "timed-out" => text.red(),
        _ => text.dim(),
    }
}

/// `quiet 12m` while process `proc` has had no output for long enough, by `daemon::quiet`'s rule,
/// at `now`; None otherwise.
pub(crate) fn quiet_text(proc: &Value, now: u64) -> Option<String> {
    let since = proc["since"].as_u64().unwrap_or(now);
    let silent = now.saturating_sub(proc["output_at"].as_u64().unwrap_or(since));
    quiet(text(&proc["state"]), text(&proc["kind"]), silent)
        .then(|| format!("quiet {}", ago(silent)))
}

/// What the header and the target list say when `targets` found none in `dir`, `err` being what it
/// answered with instead (empty for nothing): that error, else a Tuist manifest still to generate.
pub(super) fn no_targets(dir: &Path, err: &str) -> String {
    if !err.is_empty() {
        return format!("no targets found in {}: {err}", dir.display());
    }
    let xcode = |entry: DirEntry| {
        entry.path().extension().is_some_and(|x| x == "xcodeproj" || x == "xcworkspace")
    };
    let generated = fs::read_dir(dir).into_iter().flatten().flatten().any(xcode);
    let manifests = ["Workspace.swift", "Project.swift"];
    match manifests.into_iter().find(|manifest| dir.join(manifest).is_file()) {
        Some(manifest) if !generated => format!("{manifest} found, run `tuist generate`"),
        _ => format!("no targets found in {}", dir.display()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui_core::backend::TestBackend;
    use ratatui_core::style::{Color, Modifier};
    use ratatui_core::terminal::Terminal;
    use serde_json::json;
    use std::sync::mpsc;

    #[test]
    fn the_target_window_follows_the_selection() {
        // header, a, b, header, c, d
        let header = [true, false, false, true, false, false];
        assert_eq!(window(&header, 1, 3), 0, "fits from the top");
        assert_eq!(window(&header, 5, 3), 3, "the last item, with its header above it");
        assert_eq!(window(&header, 4, 3), 2, "c's header stays: b, header, c");
        assert_eq!(window(&header, 4, 1), 4, "one row: only the selection");
    }

    #[test]
    fn a_silent_build_or_test_run_says_how_long_it_has_been_quiet() {
        let min = 60_000;
        let make_proc = |state: &str, kind: &str, at: Option<u64>| {
            json!({
                "state": state, "kind": kind, "since": 0_i32, "output_at": at
            })
        };
        assert_eq!(
            quiet_text(&make_proc("building", "app", Some(min)), 13 * min).as_deref(),
            Some("quiet 12m")
        );
        assert_eq!(
            quiet_text(&make_proc("running", "test", None), 5 * min).as_deref(),
            Some("quiet 5m"),
            "no output yet counts from the start"
        );
        assert_eq!(
            quiet_text(&make_proc("running", "test", Some(min)), 5 * min),
            None,
            "4m is not yet"
        );
        assert_eq!(
            quiet_text(&make_proc("running", "app", Some(0)), 60 * min),
            None,
            "an app may idle"
        );
        assert_eq!(quiet_text(&make_proc("exited", "test", Some(0)), 60 * min), None);
    }

    #[test]
    fn a_running_row_shows_a_build_only_run_and_its_quiet_time() {
        let mut app = App::new(mpsc::channel().0, "/w".into());
        let (min, now) = (60_000, now_ms());
        app.running = vec![(
            "yours",
            json!({
                "id": "1", "target": "app", "dir": "/w", "kind": "app", "state": "building",
                "scope": "build-only", "holder": crate::holder(), "since": now - 13 * min,
                "output_at": now - 12 * min - 1000
            }),
        )];
        let mut term = Terminal::new(TestBackend::new(60, 3)).unwrap();
        _ = term.draw(|frame| app.draw_running(frame, frame.area())).unwrap();
        let row: String = (0..60).map(|x| term.backend().buffer()[(x, 1)].symbol()).collect();
        assert!(row.contains("app [building] (build only) quiet 12m 13m"), "{row}");
    }

    #[test]
    fn an_empty_target_list_says_why() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/tmp/no-targets");
        drop(fs::remove_dir_all(&dir));
        fs::create_dir_all(&dir).unwrap();
        let shown = dir.display();
        assert_eq!(no_targets(&dir, ""), format!("no targets found in {shown}"));
        fs::write(dir.join("Project.swift"), "").unwrap();
        assert_eq!(no_targets(&dir, ""), "Project.swift found, run `tuist generate`");
        assert_eq!(
            no_targets(&dir, "collie.toml: bad"),
            format!("no targets found in {shown}: collie.toml: bad"),
            "the error detection gave comes first"
        );
        fs::create_dir_all(dir.join("App.xcworkspace")).unwrap();
        assert_eq!(
            no_targets(&dir, ""),
            format!("no targets found in {shown}"),
            "generated, but without schemes"
        );
    }

    #[test]
    fn a_last_run_is_red_only_when_it_failed() {
        let min = 60_000;
        let shown = |run: Value, builds: bool| {
            let span = last_run(&run, builds, 10 * min);
            (span.content.to_string(), span.style.fg == Some(Color::Red))
        };
        let ended = |state: &str, signal: Option<i32>| -> Value {
            json!({"state": state, "signal": signal, "since": 0_i32, "ended_at": 6 * min})
        };
        assert_eq!(shown(ended("timed-out", None), false), ("\u{23f1} \u{b7} 4m".into(), true));
        assert_eq!(
            shown(ended("crashed", Some(9_i32)), false),
            ("\u{2717} sig 9 \u{b7} 4m".into(), true)
        );
        assert_eq!(
            shown(ended("stopped", Some(15_i32)), false),
            ("\u{25a0} \u{b7} 4m".into(), false)
        );
        assert_eq!(shown(ended("exited", None), false), ("\u{2713} \u{b7} 4m".into(), false));
        assert_eq!(shown(ended("exited", None), true), ("\u{2713} built \u{b7} 4m".into(), false));
    }

    #[test]
    fn a_history_row_says_when_a_run_ended_and_how_long_it_took() {
        let min = 60_000;
        let text = |run: Value| {
            run_badge(&run, 10 * min)
                .iter()
                .map(|span| span.content.to_string())
                .collect::<String>()
        };
        assert_eq!(
            text(json!({"state": "exited", "since": 4 * min, "ended_at": 6 * min})),
            "\u{2713} 4m ago \u{b7} 2m"
        );
        assert_eq!(
            text(json!({
                "state": "crashed", "code": 65_i32, "since": 0_i32, "ended_at": 9 * min + 48_000
            })),
            "\u{2717} 65 12s ago \u{b7} 9m"
        );
        assert_eq!(
            run_badge(&json!({"state": "exited", "since": 0_i32, "ended_at": 0_i32}), 0)[0]
                .style
                .fg,
            Some(Color::Green)
        );
        let stopped = run_badge(
            &json!({"state": "stopped", "signal": 15_i32, "since": 4 * min, "ended_at": 7 * min}),
            10 * min,
        );
        assert_eq!(
            (stopped[0].content.as_ref(), stopped[0].style.fg),
            ("\u{25a0} 3m ago", None),
            "not a red sig 15"
        );
        assert!(stopped[0].style.add_modifier.contains(Modifier::DIM));
    }
}

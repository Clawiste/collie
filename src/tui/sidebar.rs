use super::draw::{chip, fit_tabs, progress_text};
use super::fmt::{SEP, ago, elide, text};
use super::{Act, App, Focus, RunRow, TABS};
use crate::daemon::{At as _, now_ms, quiet, who};
use ratatui_core::layout::Rect;
use ratatui_core::style::{Style, Stylize as _};
use ratatui_core::terminal::Frame;
use ratatui_core::text::{Line, Span};
use ratatui_widgets::block::Block;
use serde_json::Value;
use std::fs;
use std::fs::DirEntry;
use std::path::Path;

/// From this many columns the running block has room for more words in a row.
const ROOMY: usize = 40;

/// A lease's index among the selectable ones, and its id.
type LeaseAt = (usize, u64);

impl App {
    /// `running`'s rows; the window follows the picked one, with the line of "recent" when that
    /// comes next, or shows `recent_from`; the title counts the live runs and what is out of view.
    pub(super) fn draw_running(&mut self, frame: &mut Frame<'_>, area: Rect) {
        let height = usize::from(area.height.saturating_sub(2));
        let sel = self.run_row();
        let at = sel.map_or(0, |row| {
            let next = row.saturating_add(1);
            let recent = |kind| matches!(kind, &RunRow::Folded(..) | &RunRow::Unfolded { .. });
            if height > 1 && self.running.get(next).is_some_and(recent) {
                next
            } else {
                row
            }
        });
        let headers: Vec<bool> = self
            .running
            .iter()
            .map(|row| matches!(row, RunRow::Section(_) | RunRow::Unfolded { .. }))
            .collect();
        let opened = self.running.iter().position(|row| matches!(row, RunRow::Unfolded { .. }));
        let first = match (self.recent_from, opened) {
            (Some(from), Some(line)) => {
                line.saturating_add(from).min(self.running.len().saturating_sub(height))
            }
            (None, _) | (_, None) => window(&headers, at, height),
        };
        let below = self.running.len().saturating_sub(first.saturating_add(height));
        let mut title = format!("running {}", self.live_runs());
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
        let (now, width) = (now_ms(), usize::from(inner.width));
        let in_view = || self.running.iter().enumerate().skip(first).take(height);
        let columns = in_view()
            .filter_map(|(_, row)| match row {
                RunRow::RecentRun(run, _) => Some((result(run).width(), ended_ago(run, now).len())),
                RunRow::Section(_)
                | RunRow::Run(..)
                | RunRow::Folded(..)
                | RunRow::Unfolded { .. } => None,
            })
            .fold((0, 0), |most, one| (most.0.max(one.0), most.1.max(one.1)));
        for (row_index, (index, kind)) in in_view().enumerate() {
            let row_y = inner.y.saturating_add(u16::try_from(row_index).unwrap_or(u16::MAX));
            let row = Rect::new(inner.x, row_y, inner.width, 1);
            let line = match kind {
                RunRow::Section(section) => Line::from(*section).dim().italic(),
                RunRow::Run(section, proc) => live_line(section, proc, width < ROOMY, now),
                RunRow::Folded(run, label) => folded_line(run, label, width, now),
                RunRow::Unfolded { older } => {
                    let more = if *older { "\u{2193} more" } else { "" };
                    let room = width.saturating_sub(9);
                    Line::from(format!(" \u{25be} recent{more:>room$}")).dim()
                }
                RunRow::RecentRun(run, label) => recent_line(run, label, columns, width, now),
            };
            frame.render_widget(line, row);
            match kind {
                RunRow::Run(_, run) | RunRow::RecentRun(run, _) => {
                    if sel == Some(index) {
                        frame.render_widget("\u{203a}", row);
                        frame.buffer_mut().set_style(row, Style::new().reversed());
                    }
                    self.hits.push((row, Act::Show(text(&run["id"]).to_owned())));
                }
                RunRow::Folded(..) => self.hits.push((row, Act::Recent)),
                RunRow::Unfolded { older } => {
                    self.hits.push((row, Act::Recent));
                    if *older {
                        let more = row.width.min(6);
                        let x = row.right().saturating_sub(more);
                        self.hits.push((Rect { x, width: more, ..row }, Act::Older));
                    }
                }
                RunRow::Section(_) => {}
            }
        }
    }

    pub(super) fn live_runs(&self) -> usize {
        self.running.iter().filter(|row| matches!(row, RunRow::Run(..))).count()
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
        let chips_for = |counts: bool, short: bool| -> Vec<(Span<'static>, Option<Act>)> {
            let n = |tab| match tab {
                Focus::Dibs if self.leases() > 0 => format!(" {}", self.leases()),
                Focus::Dibs | Focus::Running | Focus::Logs => String::new(),
            };
            TABS.iter()
                .map(|&(tab, label, short_label)| {
                    let count = n(tab);
                    chip(
                        &format!(
                            "{}{}",
                            if short { short_label } else { label },
                            if counts { count.as_str() } else { "" }
                        ),
                        tab == self.tab,
                        Act::Tab(tab),
                    )
                })
                .collect()
        };
        let chips = fit_tabs(line.width, chips_for);
        self.strip(frame, line, chips);
        match self.tab {
            Focus::Dibs => self.draw_leases(frame, inner),
            Focus::Running | Focus::Logs => {}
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

fn live_line(section: &str, proc: &Value, narrow: bool, now: u64) -> Line<'static> {
    let mut spans = vec![
        Span::raw(format!("  {} ", text(&proc["target"]))),
        badge(proc),
    ];
    if let Some(progress) = progress_text(&proc["progress"], narrow) {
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
    if text(&proc["holder"]) != crate::holder() {
        spans.push(format!(" {}", who(text(&proc["holder"]), proc["agent"].as_str())).dim());
    }
    if section.starts_with("other") {
        let dir = Path::new(text(&proc["dir"])).file_name().unwrap_or_default();
        spans.push(format!("{SEP}{}", dir.to_string_lossy()).dim());
    }
    spans
        .push(format!(" {}", ago(now.saturating_sub(proc["since"].as_u64().unwrap_or(now)))).dim());
    Line::from(spans)
}

/// "recent" folded: `▸ recent  last: core ✗ 2 failed · 4m`, without `last:` and the dot below
/// `ROOMY`. The name is cut to fit.
fn folded_line(run: &Value, label: &str, width: usize, now: u64) -> Line<'static> {
    let (last, dot) = if width < ROOMY { ("", " ") } else { ("last: ", SEP) };
    let (how, age) = (result(run), ended_ago(run, now));
    let lead = format!(" \u{25b8} recent  {last}");
    let taken = [
        lead.chars().count(),
        1,
        how.width(),
        dot.chars().count(),
        age.len(),
    ];
    let room = width.saturating_sub(taken.iter().sum());
    let name = cut(label, room);
    let partial = only(run, room.saturating_sub(name.chars().count()));
    Line::from(vec![
        format!("{lead}{name}{partial} ").dim(),
        how,
        format!("{dot}{age}").dim(),
    ])
}

/// A finished run's row; `columns` are the widths of the results and the ages, which line up on
/// the right. The name is cut to fit.
fn recent_line(
    run: &Value,
    label: &str,
    columns: (usize, usize),
    width: usize,
    now: u64,
) -> Line<'static> {
    let gap = if width < ROOMY { 1 } else { 2 };
    let (how, age) = (result(run), ended_ago(run, now));
    let taken = [2, gap, columns.0, gap, columns.1];
    let room = width.saturating_sub(taken.iter().sum());
    let name = cut(label, room);
    let left = room.saturating_sub(name.chars().count());
    let partial = only(run, left);
    let blank = left.saturating_sub(partial.len()).saturating_add(gap);
    let pad = columns
        .0
        .saturating_sub(how.width())
        .saturating_add(gap)
        .saturating_add(columns.1);
    Line::from(vec![
        format!("  {name}").into(),
        partial.dim(),
        " ".repeat(blank).into(),
        how,
        format!("{age:>pad$}").dim(),
    ])
}

/// What follows the name of a `run` of only some of its target's tests, if `room` holds it.
fn only(run: &Value, room: usize) -> &'static str {
    let mark = " (only)";
    if run["scope"] == "some-tests" && mark.len() <= room {
        mark
    } else {
        ""
    }
}

fn cut(label: &str, max: usize) -> String {
    elide(label, max).chars().take(max).collect()
}

fn ended_ago(run: &Value, now: u64) -> String {
    ago(now.saturating_sub(run["ended_at"].as_u64().unwrap_or(now)))
}

/// `outcome` in words where there are any: `✗ 2 failed`, `✓ built`, `■ stopped`.
fn result(run: &Value) -> Span<'static> {
    let failed = run.at("tests").at("failed").as_u64().unwrap_or_default();
    match text(&run["state"]) {
        "stopped" => "\u{25a0} stopped".dim(),
        "timed-out" => outcome(run),
        _ if failed > 0 => format!("\u{2717} {failed} failed").red(),
        "exited" if run["scope"] == "build-only" || run["kind"] == "build" => {
            "\u{2713} built".green()
        }
        _ => outcome(run),
    }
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
    use ratatui_core::style::Color;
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
        app.running = vec![RunRow::Run(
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
    fn a_recent_run_says_how_it_ended() {
        let (red, green, dim) = (Style::new().red(), Style::new().green(), Style::new().dim());
        for (run, said, style) in [
            (json!({"state": "exited"}), "\u{2713}", green),
            (json!({"state": "exited", "kind": "build"}), "\u{2713} built", green),
            (json!({"state": "exited", "scope": "build-only"}), "\u{2713} built", green),
            (json!({"state": "failed", "code": 65_i32}), "\u{2717} 65", red),
            (
                json!({"state": "failed", "code": 101_i32, "tests": {"failed": 2_i32}}),
                "\u{2717} 2 failed",
                red,
            ),
            (json!({"state": "crashed", "signal": 9_i32}), "\u{2717} sig 9", red),
            (json!({"state": "stopped", "signal": 15_i32}), "\u{25a0} stopped", dim),
            (json!({"state": "stopped", "tests": {"failed": 2_i32}}), "\u{25a0} stopped", dim),
            (json!({"state": "timed-out", "tests": {"failed": 2_i32}}), "\u{23f1}", red),
        ] {
            let how = result(&run);
            assert_eq!((how.content.as_ref(), how.style), (said, style), "{run}");
        }
    }

    #[test]
    fn a_narrow_recent_row_cuts_the_name_and_never_the_result_or_the_age() {
        let run = json!({"state": "crashed", "signal": 9_i32, "ended_at": 0_i32});
        let label = "api feature/export-everything-at-once";
        for width in [24, 34, 60] {
            let columns = (result(&run).width(), ended_ago(&run, 180_000).len());
            let row = recent_line(&run, label, columns, width, 180_000).to_string();
            assert!(row.ends_with('m') && row.contains(" \u{2717} sig 9 "), "{width}: {row}");
            assert_eq!(row.chars().count(), width, "{row}");
            let line = folded_line(&run, label, width, 180_000).to_string();
            assert!(line.contains(" \u{2717} sig 9 ") && line.ends_with("3m"), "{width}: {line}");
            assert!(line.chars().count() <= width, "{width}: {line}");
        }
    }

    #[test]
    fn a_partial_test_run_says_only_where_the_row_has_room_for_it() {
        let run = json!({"state": "exited", "scope": "some-tests", "ended_at": 0_i32});
        for (width, fits) in [(18, false), (19, true), (60, true)] {
            let row = recent_line(&run, "tests", (1, 2), width, 180_000).to_string();
            assert!(row.contains(" \u{2713} ") && row.ends_with(" 3m"), "{width}: {row}");
            assert_eq!(row.contains("tests (only) "), fits, "{width}: {row}");
            assert_eq!(row.chars().count(), width, "{row}");
        }
        for (width, fits) in [(27, false), (28, true), (60, true)] {
            let line = folded_line(&run, "tests", width, 180_000).to_string();
            assert_eq!(line.contains("tests (only) \u{2713}"), fits, "{width}: {line}");
            assert!(line.contains("tests") && line.ends_with("3m"), "{width}: {line}");
        }
        let whole = json!({"state": "exited", "scope": "all", "ended_at": 0_i32});
        let row = recent_line(&whole, "tests", (1, 2), 60, 180_000).to_string();
        assert!(!row.contains("(only)"), "{row}");
    }
}

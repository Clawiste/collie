use super::draw::progress_text;
use super::fmt::{SEP, ago, elide, text};
use super::{Act, App, Focus, RunRow, WIDE};
use crate::daemon::{At as _, now_ms, quiet};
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

impl App {
    /// `running`'s rows (those `visible` here); the window follows the selected one, with what
    /// belongs to it and the line of "recent" when that comes next, or shows `recent_from`; the
    /// title counts the live runs and what is out of view. Folded, or without the room for a row
    /// in a border, one line that counts them.
    pub(super) fn draw_running(&mut self, frame: &mut Frame<'_>, area: Rect) {
        let wide = frame.area().width >= WIDE;
        let waiting = self
            .running
            .iter()
            .filter(|row| matches!(row, RunRow::Run(_, proc) if proc["state"] == "queued"))
            .count();
        let mut title = vec![Span::raw(format!("running {}", self.live_runs()))];
        if waiting > 0 && !wide {
            title.extend([SEP.into(), format!("{waiting} waiting").yellow()]);
        }
        let nothing = Line::from(" nothing running").dim();
        if area.height < 3 {
            if self.running.is_empty() {
                frame.render_widget(nothing, area);
            } else {
                title.insert(0, "\u{25b8} ".into());
                frame.render_widget(Line::from(title), area);
                self.hits.push((area, Act::Sidebar));
            }
            return;
        }
        let height = usize::from(area.height.saturating_sub(2));
        let shown = self.visible(wide);
        let kind_at = |index: &usize| self.running.get(*index);
        let sel = self.sel_row();
        let at = shown.iter().position(|index| Some(*index) == sel).map_or(0, |row| {
            let belongs = |index: &&usize| {
                matches!(
                    kind_at(index),
                    Some(
                        RunRow::About(_)
                            | RunRow::Slot(..)
                            | RunRow::Dib(Some(_), _)
                            | RunRow::Gap
                            | RunRow::Folded(..)
                            | RunRow::Unfolded { .. }
                    )
                )
            };
            let held = shown.iter().skip(row.saturating_add(1)).take_while(belongs).count();
            row.saturating_add(held.min(height.saturating_sub(1)))
        });
        let headers: Vec<bool> = shown
            .iter()
            .map(|index| {
                matches!(
                    kind_at(index),
                    Some(RunRow::Section(_) | RunRow::HeldAlone | RunRow::Unfolded { .. })
                )
            })
            .collect();
        let opened = shown
            .iter()
            .position(|index| matches!(kind_at(index), Some(RunRow::Unfolded { .. })));
        let first = match (self.recent_from, opened) {
            (Some(from), Some(line)) => {
                line.saturating_add(from).min(shown.len().saturating_sub(height))
            }
            (None, _) | (_, None) => window(&headers, at, height),
        };
        let out_of_view = match (first, shown.len().saturating_sub(first.saturating_add(height))) {
            (0, 0) => String::new(),
            (above, 0) => format!("\u{2191} {above} more"),
            (0, below) => format!("\u{2193} {below} more"),
            (above, below) => format!("\u{2191} {above}  \u{2193} {below} more"),
        };
        let block = Block::bordered()
            .title(Line::from(title))
            .title_top(Line::from(out_of_view).right_aligned())
            .border_style(if self.focus == Focus::Running {
                Style::new().cyan()
            } else {
                Style::new()
            });
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if self.running.is_empty() {
            frame.render_widget(nothing, Rect { height: 1, ..inner });
        }
        self.draw_rows(frame, inner, shown.get(first..).unwrap_or_default());
    }

    /// The rows of `running` with these indexes, as many as fit `inner`.
    fn draw_rows(&mut self, frame: &mut Frame<'_>, inner: Rect, shown: &[usize]) {
        let (now, width, sel) = (now_ms(), usize::from(inner.width), self.sel_row());
        let wide = frame.area().width >= WIDE;
        let height = usize::from(inner.height);
        let in_view = || {
            let row = |index: &usize| Some((*index, self.running.get(*index)?));
            shown.iter().take(height).filter_map(row)
        };
        let columns = in_view()
            .filter_map(|(_, row)| match row {
                RunRow::RecentRun(run, _) => Some((result(run).width(), ended_ago(run, now).len())),
                RunRow::Section(_)
                | RunRow::Gap
                | RunRow::Run(..)
                | RunRow::About(_)
                | RunRow::Slot(..)
                | RunRow::Dib(..)
                | RunRow::HeldAlone
                | RunRow::Alone(_)
                | RunRow::Folded(..)
                | RunRow::Unfolded { .. } => None,
            })
            .fold((0, 0), |most, one| (most.0.max(one.0), most.1.max(one.1)));
        for (row_index, (index, kind)) in in_view().enumerate() {
            let row_y = inner.y.saturating_add(u16::try_from(row_index).unwrap_or(u16::MAX));
            let row = Rect::new(inner.x, row_y, inner.width, 1);
            let line = match kind {
                RunRow::Section(section) => Line::from(*section).dim().italic(),
                RunRow::Gap => Line::default(),
                RunRow::Run(section, proc) => live_line(section, proc, wide, width, now),
                RunRow::About(about) => {
                    let above = index.checked_sub(1).and_then(|run| self.running.get(run));
                    let folder = if let Some(RunRow::Run(section, proc)) = above {
                        folder_elsewhere(section, proc)
                    } else {
                        None
                    };
                    about_line(about, folder.as_deref(), width)
                }
                RunRow::Slot(_, slot) => Line::from(vec!["   holds ".dim(), slot.as_str().into()]),
                RunRow::Dib(run, lease) => dib_line(run.is_some(), lease, now),
                RunRow::HeldAlone => Line::from("held without a run").dim().italic(),
                RunRow::Alone(waiter) => Line::from(format!(" {waiter}")).dim(),
                RunRow::Folded(run, label) => folded_line(run, label, width, now),
                RunRow::Unfolded { older } => {
                    let more = if *older { "\u{2193} more" } else { "" };
                    let room = width.saturating_sub(8);
                    Line::from(format!("\u{25be} recent{more:>room$}")).dim()
                }
                RunRow::RecentRun(run, label) => recent_line(run, label, columns, width, now),
            };
            let taken = line.width();
            frame.render_widget(line, row);
            if sel == Some(index) {
                frame.render_widget("\u{203a}", row);
                frame.buffer_mut().set_style(row, Style::new().reversed());
            }
            match kind {
                RunRow::Run(_, run) | RunRow::RecentRun(run, _) => {
                    self.hits.push((row, Act::Show(text(&run["id"]).to_owned())));
                }
                RunRow::Dib(_, lease) => {
                    let Some(id) = lease["id"].as_u64() else {
                        continue;
                    };
                    self.hits.push((row, Act::Lease(id)));
                    let keys = self.dib_keys(id, lease);
                    let labels = keys.iter().map(|(label, _)| label.width());
                    if sel == Some(index) && labels.chain([taken, 3]).sum::<usize>() <= width {
                        let mut right = row.right();
                        for (label, act) in keys {
                            let len = u16::try_from(label.width()).unwrap_or(u16::MAX);
                            let button = Rect {
                                x: right.saturating_sub(len),
                                width: len,
                                ..row
                            };
                            frame.render_widget(label.blue(), button);
                            self.hits.push((button, act));
                            right = button.x.saturating_sub(2);
                        }
                    }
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
                RunRow::Section(_)
                | RunRow::Gap
                | RunRow::About(_)
                | RunRow::Slot(..)
                | RunRow::HeldAlone
                | RunRow::Alone(_) => {}
            }
        }
    }

    pub(super) fn live_runs(&self) -> usize {
        self.running.iter().filter(|row| matches!(row, RunRow::Run(..))).count()
    }

    /// The indexes of the rows of `running` that show: all when `wide`, else no headers, and what
    /// a run holds only under the selected dib's run, else the run on show.
    pub(super) fn visible(&self, wide: bool) -> Vec<usize> {
        let selected = self.sel_row().and_then(|row| self.running.get(row));
        let open = if let Some(RunRow::Dib(Some(run), _)) = selected {
            Some(run.as_str())
        } else {
            self.shown().and_then(|run| run["id"].as_str())
        };
        let shows = |row: &RunRow| match row {
            RunRow::Section(_) | RunRow::Gap | RunRow::About(_) => wide,
            RunRow::Slot(run, _) | RunRow::Dib(Some(run), _) => wide || Some(run.as_str()) == open,
            RunRow::Run(..)
            | RunRow::Dib(None, _)
            | RunRow::HeldAlone
            | RunRow::Alone(_)
            | RunRow::Folded(..)
            | RunRow::Unfolded { .. }
            | RunRow::RecentRun(..) => true,
        };
        self.running
            .iter()
            .enumerate()
            .filter(|(_, row)| shows(row))
            .map(|(index, _)| index)
            .collect()
    }
}

/// What a lease holds: `port 8080`, `postgres :54320`, `iPhone 17 Pro · 26.5`, `build slot api`.
pub(super) fn dib_label(lease: &Value) -> String {
    let (sim, port) = (&lease["simulator"], &lease["port"]);
    if lease["resource"] == "build" {
        let name = lease["name"].as_str().map_or(String::new(), |name| format!(" {name}"));
        format!("build slot{name}")
    } else if let Some(name) = lease["device"].at("name").as_str() {
        name.to_owned()
    } else if sim.is_object() {
        let runtime = text(&sim["runtime"]);
        let version = runtime.strip_prefix("iOS ").unwrap_or(runtime);
        format!("{}{SEP}{version}", text(&sim["device"]))
    } else if lease["service"].is_object() {
        format!("{} :{port}", text(&lease["resource"]))
    } else {
        format!("port {port}")
    }
}

/// A lease under the run that holds it (`of_run`), else with its holder and age.
fn dib_line(of_run: bool, lease: &Value, now: u64) -> Line<'static> {
    let label = dib_label(lease);
    if of_run {
        return Line::from(vec!["   holds ".dim(), label.into()]);
    }
    let whose = lease["agent"].as_str().unwrap_or_else(|| text(&lease["holder"]));
    let age = ago(now.saturating_sub(lease["acquired_at"].as_u64().unwrap_or(now)));
    Line::from(vec![format!(" {label}").into(), format!(" {whose} {age}").dim()])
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

/// A live run's row. When `wide`, `about` has a row of its own, and the progress stands instead of
/// the age.
fn live_line(section: &str, proc: &Value, wide: bool, width: usize, now: u64) -> Line<'static> {
    let state = text(&proc["state"]);
    let port = proc["port"].as_u64().map_or(String::new(), |port| format!(" :{port}"));
    let waits = state == "queued";
    let badge = format!("[{}{port}]", if waits { "waiting" } else { state });
    let mut spans = vec![
        Span::raw(format!(" {} ", text(&proc["target"]))),
        if state == "running" {
            badge.green()
        } else {
            badge.yellow()
        },
    ];
    let progress = progress_text(&proc["progress"], true);
    if let Some(done) = &progress {
        let (count, unit) = done.split_once(' ').unwrap_or((done, ""));
        let short = if count.contains('/') || unit.is_empty() {
            count
        } else {
            done
        };
        spans.push(format!(" {short}").dim());
    }
    if proc["kind"] == "exec" {
        spans.push(" (exec)".dim());
    }
    if proc["scope"] == "build-only" {
        spans.push(" (build only)".dim());
    }
    let tail = match (quiet_text(proc, now), wide && progress.is_some()) {
        (Some(quiet), _) => Some(format!(" {quiet}").yellow()),
        (None, true) => None,
        (None, false) => Some(
            format!(" {}", ago(now.saturating_sub(proc["since"].as_u64().unwrap_or(now)))).dim(),
        ),
    };
    let more = if wide {
        String::new()
    } else {
        about(section, proc, false).concat()
    };
    if !more.is_empty() {
        let taken: usize = spans.iter().chain(&tail).map(Span::width).sum();
        let room = width.saturating_sub(taken.saturating_add(1));
        let mut fits: String = more.chars().take(room).collect();
        if fits.len() < more.len() && fits.pop().is_some() {
            fits.push('\u{2026}');
        }
        spans.push(format!(" {fits}").dim());
    }
    spans.extend(tail);
    let line = Line::from(spans);
    if waits { line.yellow() } else { line }
}

/// A line of `about` under a live run, cut to fit: at its end when it starts with `folder`, which
/// stays whole or else fills the line, and at its start without one.
fn about_line(about: &str, folder: Option<&str>, width: usize) -> Line<'static> {
    let room = width.saturating_sub(3);
    let cut_end = folder.is_some_and(|name| name.chars().count().saturating_add(2) <= room);
    let shown = if about.chars().count() <= room {
        about.to_owned()
    } else if cut_end {
        let start: String = about.chars().take(room.saturating_sub(1)).collect();
        format!("{start}\u{2026}")
    } else {
        let part = folder.unwrap_or(about);
        let over = part.chars().count().saturating_sub(room);
        let end: String = part.chars().skip(over.saturating_add(1)).collect();
        if over == 0 {
            part.to_owned()
        } else {
            format!("\u{2026}{end}")
        }
    };
    Line::from(format!("   {shown}")).dim()
}

/// The folder a live run's row names: its worktree's, when that is another.
fn folder_elsewhere(section: &str, run: &Value) -> Option<String> {
    section.starts_with("other").then(|| worktree_folder(run))
}

/// The name of the folder of the worktree `run` belongs to, else of its dir.
pub(super) fn worktree_folder(run: &Value) -> String {
    let dir = run["worktree"].as_str().unwrap_or_else(|| text(&run["dir"]));
    Path::new(dir).file_name().unwrap_or_default().to_string_lossy().into_owned()
}

/// What a live run's row says besides its state: its worktree's folder when that is another, the
/// Mac it runs on, whose it is, and what it waits for, which comes before the Mac when not `wide`.
/// One line, but when `wide` the folder of a run that waits has a line of its own.
pub(super) fn about(section: &str, proc: &Value, wide: bool) -> Vec<String> {
    let dir = folder_elsewhere(section, proc);
    let remote = &proc["remote"];
    let host = remote["name"]
        .as_str()
        .map(|host| format!("{} {host}", if remote["id"].is_null() { "moving to" } else { "on" }));
    let holder = text(&proc["holder"]);
    let whose =
        (holder != crate::holder()).then(|| proc["agent"].as_str().unwrap_or(holder).to_owned());
    let waits = if proc["awaits_slot"] == true {
        Some("waits for a build slot".to_owned())
    } else if proc["blocked"] == true {
        Some("waits for a lock".to_owned())
    } else if proc["state"] == "queued" {
        proc["device"].at("name").as_str().map(|name| format!("waits for {name}"))
    } else {
        None
    };
    let lines = if !wide {
        vec![vec![dir, waits, host, whose]]
    } else if waits.is_some() {
        vec![vec![dir], vec![host, whose, waits]]
    } else {
        vec![vec![dir, host, whose]]
    };
    lines
        .into_iter()
        .map(|parts| parts.into_iter().flatten().collect::<Vec<_>>().join(SEP))
        .filter(|line| !line.is_empty())
        .collect()
}

/// "recent" folded: `▸ recent  last: core ✗ 2 failed · 4m`, without `last:` and the dot below
/// `ROOMY`. The name is cut to fit.
fn folded_line(run: &Value, label: &str, width: usize, now: u64) -> Line<'static> {
    let (last, dot) = if width < ROOMY { ("", " ") } else { ("last: ", SEP) };
    let (how, mut age) = (result(run), ended_ago(run, now));
    if !age.is_empty() {
        age.insert_str(0, dot);
    }
    let lead = format!("\u{25b8} recent  {last}");
    let taken = [lead.chars().count(), 1, how.width(), age.chars().count()];
    let room = width.saturating_sub(taken.iter().sum());
    let name = cut(label, room);
    let partial = only(run, room.saturating_sub(name.chars().count()));
    Line::from(vec![format!("{lead}{name}{partial} ").dim(), how, age.dim()])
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
    let taken = [1, gap, columns.0, gap, columns.1];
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
        format!(" {name}").into(),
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

/// Empty when the pane doesn't know when `run` ended.
fn ended_ago(run: &Value, now: u64) -> String {
    let ended = run["ended_at"].as_u64();
    ended.map_or(String::new(), |at| ago(now.saturating_sub(at)))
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
    let (what, since) = match Some(&last["ended_at"]).filter(|at| !at.is_null()) {
        None => (state.to_owned().dim(), &last["since"]),
        Some(_) if failed > 0 => (format!("\u{2717} {failed} failed").red(), &last["ended_at"]),
        Some(_) if state == "exited" && builds => ("\u{2713} built".dim(), &last["ended_at"]),
        Some(_) if state == "exited" => ("\u{2713}".dim(), &last["ended_at"]),
        Some(_) => (outcome(last), &last["ended_at"]),
    };
    let Some(at) = since.as_u64() else {
        return what;
    };
    let age = ago(now.saturating_sub(at));
    Span::styled(format!("{}{SEP}{age}", what.content), what.style)
}

/// The `[remote]`'s slots from `builds.remote`, e.g. `macmini: 1 of 2 slots free`, or why it takes
/// no work; None without a `[remote]`.
pub(super) fn remote_slots(remote: &Value) -> Option<String> {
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
        assert!(row.contains("app [building] (build only) quiet 12m "), "{row}");
        assert!(!row.contains("13m"), "the quiet time stands instead of the age: {row}");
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
    fn a_last_run_whose_end_is_unknown_has_no_age() {
        let run = json!({"state": "stopped", "since": 0_i32, "ended_at": "unknown"});
        assert_eq!(last_run(&run, false, 600_000).content, "\u{25a0}");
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
        for (width, fits) in [(17, false), (18, true), (60, true)] {
            let row = recent_line(&run, "tests", (1, 2), width, 180_000).to_string();
            assert!(row.contains(" \u{2713} ") && row.ends_with(" 3m"), "{width}: {row}");
            assert_eq!(row.contains("tests (only) "), fits, "{width}: {row}");
            assert_eq!(row.chars().count(), width, "{row}");
        }
        for (width, fits) in [(26, false), (27, true), (60, true)] {
            let line = folded_line(&run, "tests", width, 180_000).to_string();
            assert_eq!(line.contains("tests (only) \u{2713}"), fits, "{width}: {line}");
            assert!(line.contains("tests") && line.ends_with("3m"), "{width}: {line}");
        }
        let whole = json!({"state": "exited", "scope": "all", "ended_at": 0_i32});
        let row = recent_line(&whole, "tests", (1, 2), 60, 180_000).to_string();
        assert!(!row.contains("(only)"), "{row}");
    }
}

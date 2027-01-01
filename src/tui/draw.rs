use super::fmt::{SEP, ago, level_style, text};
use super::sidebar::{badge, queue_note, quiet_text};
use super::{
    Act, App, ContainerTab, Focus, Input, Item, MSG_FOR, NARROW, Prompt, RunSel, TestRow, WIDE,
};
use crate::daemon::{At as _, now_ms, who};
use crate::eco::{Level, Source};
use ratatui_core::layout::{Constraint, Layout, Rect};
use ratatui_core::style::{Style, Stylize as _};
use ratatui_core::terminal::Frame;
use ratatui_core::text::Span;
use serde_json::Value;
use std::sync::PoisonError;
use std::time::Instant;

/// The container's rows that the running list below it leaves: its border, two rows of chips and a
/// log line.
const CONTENT_ROWS: u16 = 5;

impl App {
    /// Lays `spans` out left to right in `area`; spans with an action become click targets.
    pub(super) fn strip(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        spans: Vec<(Span<'static>, Option<Act>)>,
    ) {
        let mut x = area.x;
        for (span, act) in spans {
            if span.width() == 0 {
                continue;
            }
            let w = u16::try_from(span.width())
                .unwrap_or(u16::MAX)
                .min(area.right().saturating_sub(x));
            if w == 0 {
                break;
            }
            let cell = Rect::new(x, area.y, w, 1);
            frame.render_widget(span, cell);
            if let Some(hit) = act {
                self.hits.push((cell, hit));
            }
            x = x.saturating_add(w);
        }
    }

    pub(super) fn draw(&mut self, frame: &mut Frame<'_>) {
        self.hits.clear();
        let area = frame.area();
        let narrow = area.width < NARROW;
        let [main, bottom] =
            Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(area);
        let header_rows: u16 = if self.sim_choice().is_some() { 3 } else { 2 };
        let spare = main.height.saturating_sub(header_rows.saturating_add(CONTENT_ROWS));
        self.list_room = if area.width >= WIDE {
            main.height
        } else {
            spare.min(main.height.div_euclid(2))
        };
        if self.list_room < 3 {
            self.run_sel = RunSel::Shown;
        }
        let [running_area, right] = if area.width >= WIDE {
            let left = if self.sidebar { 36 } else { 0 };
            Layout::horizontal([Constraint::Length(left), Constraint::Min(1)]).areas(main)
        } else {
            let rows = if self.sidebar && !self.running.is_empty() {
                let rows = self.visible(false).len().saturating_add(2);
                u16::try_from(rows).unwrap_or(u16::MAX).min(self.list_room)
            } else {
                1
            };
            let list = if rows < 3 { spare.min(1) } else { rows };
            let [right, below] =
                Layout::vertical([Constraint::Min(1), Constraint::Length(list)]).areas(main);
            [below, right]
        };
        let [header, logs_area] =
            Layout::vertical([Constraint::Length(header_rows), Constraint::Min(1)]).areas(right);
        self.logs_area = logs_area;

        self.running_area = running_area;
        if !running_area.is_empty() {
            self.draw_running(frame, running_area);
        }
        self.draw_header(frame, header, narrow);
        self.draw_container(frame, logs_area, narrow);
        self.draw_bottom(frame, bottom);
        self.draw_list(frame, bottom.y);
        self.draw_meta(frame, bottom.y);
        self.draw_help(frame, bottom.y);
    }

    fn draw_header(&mut self, frame: &mut Frame<'_>, area: Rect, narrow: bool) {
        let mut first: Vec<(Span<'static>, Option<Act>)> = vec![];
        let Some(it) = self.current() else {
            first.push((self.no_targets.clone().dim(), Some(Act::Targets)));
            first.push((" \u{25be}".blue(), Some(Act::Targets)));
            self.strip(frame, Rect { height: 1, ..area }, first);
            return;
        };
        let shown = self.picked().or_else(|| self.proc_of(&it)).cloned();
        first.extend(self.target_button(&it));
        let mut info = vec![" ".into()];
        match &shown {
            Some(proc) => {
                info.push(badge(proc));
                if let Some(progress) = progress_text(proc.at("progress"), narrow) {
                    info.push(format!(" {progress}").dim());
                }
                if proc.at("scope") == "build-only" {
                    info.push(" (build only)".dim());
                }
                if let Some(quiet) = quiet_text(proc, now_ms()) {
                    info.push(format!(" {quiet}").yellow());
                }
                let holder = text(proc.at("holder"));
                info.push(if holder == crate::holder() {
                    "  you".into()
                } else {
                    format!("  {}", who(holder, proc.at("agent").as_str())).into()
                });
                let since = proc.at("since").as_u64().unwrap_or_default();
                if let Some(end) = proc.at("ended_at").as_u64() {
                    info.push(format!("  took {}", ago(end.saturating_sub(since))).dim());
                } else if proc.at("ended_at").is_null() {
                    info.push(format!("  up {}", ago(now_ms().saturating_sub(since))).dim());
                }
                // A run sent there as it starts doesn't await a slot here, but is moving while its
                // copy syncs.
                if let (Some(remote), true) = (
                    proc.at("remote").at("name").as_str(),
                    proc.at("awaits_slot") == true || proc.at("remote").at("id").is_null(),
                ) {
                    let doing = if proc.at("remote").at("id").is_null() {
                        "moving to"
                    } else {
                        "queued for a build slot on"
                    };
                    info.push(format!("  {doing} {remote}").yellow());
                } else if proc.at("awaits_slot") == true {
                    let builds = self.status.at("builds");
                    let busy = builds["running"].as_array().map_or(0, Vec::len);
                    let note = queue_note(builds);
                    info.push(
                        format!(
                            "  queued for a build slot ({busy} of {} busy{note})",
                            builds["cap"]
                        )
                        .yellow(),
                    );
                } else if proc.at("state") == "queued" {
                    let udid = proc.at("device").at("udid");
                    let lease = self
                        .status
                        .at("leases")
                        .as_array()
                        .into_iter()
                        .flatten()
                        .find(|lease| lease.at("device").at("udid") == udid);
                    let behind = lease.map_or(String::new(), |held| {
                        format!(
                            " behind {}",
                            who(text(held.at("holder")), held.at("agent").as_str())
                        )
                    });
                    info.push(
                        format!("  queued for {}{behind}", text(proc.at("device").at("name")))
                            .yellow(),
                    );
                }
            }
            None => info.push("not running".dim()),
        }
        if !it.local {
            info.push(format!("  {}", it.dir.display()).dim());
        }
        first.extend(info.into_iter().map(|span| (span, None)));
        self.strip(frame, Rect { height: 1, ..area }, first);

        let buttons = self.header_buttons(shown.as_ref(), narrow);
        let (y1, y2) = (area.y.saturating_add(1), area.y.saturating_add(2));
        self.strip(frame, Rect { y: y1, height: 1, ..area }, buttons);
        if let Some((_, cur)) = self.sim_choice().filter(|_| area.height > 2) {
            self.draw_sim(frame, Rect { y: y2, height: 1, ..area }, narrow, &cur, shown.as_ref());
        }
    }

    /// The header's name of `it`, which opens the target list, after the star of a target here.
    fn target_button(&self, it: &Item) -> Vec<(Span<'static>, Option<Act>)> {
        let mut spans = vec![];
        if it.local {
            let star = if self.pins.contains(it) {
                "\u{2605} ".yellow()
            } else {
                "\u{2606} ".dim()
            };
            spans.push((star, Some(Act::Pin(it.clone()))));
        }
        spans.push((it.name.clone().bold(), Some(Act::Targets)));
        spans.push((" \u{25be}".blue(), Some(Act::Targets)));
        spans
    }

    /// The header's button line; the shown process is `current`.
    fn header_buttons(
        &self,
        current: Option<&Value>,
        narrow: bool,
    ) -> Vec<(Span<'static>, Option<Act>)> {
        let running = self.live();
        let has_port = current.is_some_and(|proc| proc["port"].is_u64());
        let button = |icon: &str, word: &str, key: &str| {
            let label = if narrow {
                format!(" {icon} ")
            } else {
                format!(" {icon} {word} ({key}) ")
            };
            Span::styled(label, Style::new().reversed())
        };
        let mut buttons = vec![];
        if let Some((words, only)) = self.r_runs() {
            let icon = if self.r_restarts() { "\u{27f3}" } else { "\u{25b6}" };
            buttons.push((button(icon, &words, "r"), Some(Act::Run(only))));
            buttons.push((" ".into(), None));
        }
        let failed = self.f_reruns();
        if !failed.is_empty() {
            buttons.push((button("\u{21bb}", "failed", "F"), Some(Act::Run(failed))));
            buttons.push((" ".into(), None));
        }
        if running {
            buttons.push((button("\u{25a0}", "stop", "s"), Some(Act::Stop)));
            buttons.push((" ".into(), None));
        }
        if has_port || running && current.is_some_and(|proc| proc["simulator"].is_object()) {
            buttons.push((button("\u{2197}", "open", "o"), Some(Act::Open)));
            buttons.push((" ".into(), None));
        }
        buttons.push((button("\u{2691}", "mark", "m"), Some(Act::Mark)));
        buttons
    }

    /// The runtime and device fields (each opens its list), then notes; `current` is the target's
    /// latest process, for `running:`. iOS's: `sims` lists iOS runtimes and device types only; a
    /// second `eco::Platform` would give it a `platform` param.
    fn draw_sim(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        narrow: bool,
        cur: &Value,
        current: Option<&Value>,
    ) {
        let mut spans: Vec<(Span<'static>, Option<Act>)> =
            if narrow { vec![] } else { vec![("sim  ".dim(), None)] };
        let ph = &cur["physical"];
        match &self.runtimes {
            _ if ph.is_object() => {
                spans.push((
                    format!("{} \u{25be}", text(&ph["name"])).into(),
                    Some(Act::Edit(Input::Runtime)),
                ));
                spans.push((
                    format!("  {}{SEP}{}", text(&ph["model"]), text(&ph["state"])).into(),
                    None,
                ));
            }
            Some(rts) if rts.is_empty() || cur.is_null() => {
                let pick = (!self.physical.is_empty()).then_some(Act::Edit(Input::Runtime));
                spans.push((
                    format!(
                        "no iOS runtimes installed{}",
                        if pick.is_some() { " \u{25be}" } else { "" }
                    )
                    .dim(),
                    pick,
                ));
            }
            None if cur.is_null() => spans.push(("loading simulators\u{2026}".dim(), None)),
            _ => {
                let rt = text(&cur["runtime_name"]);
                let rt_label = if narrow { rt.trim_start_matches("iOS ") } else { rt };
                let field = if cur["installed"] == false {
                    format!("{rt_label} (not installed) \u{25be}").red()
                } else {
                    format!("{rt_label} \u{25be}").into()
                };
                spans.push((field, Some(Act::Edit(Input::Runtime))));
                spans.push(("  ".into(), None));
                spans.push((
                    format!("{} \u{25be}", text(&cur["device_name"])).into(),
                    Some(Act::Edit(Input::Device)),
                ));
            }
        }
        if cur["default"] == true && !ph.is_object() {
            spans.push((" default".dim(), None));
        }
        if cur["template"] == true && !ph.is_object() {
            spans.push((format!("{SEP}template").dim(), None));
        }
        let live = current
            .filter(|proc| matches!(text(&proc["state"]), "running" | "building" | "queued"));
        let (live_sim, dev) = (live.map(|run| &run["simulator"]), live.map(|run| &run["device"]));
        if let Some(device) =
            dev.filter(|device| device.is_object() && device["udid"] != ph["udid"])
        {
            spans.push((format!("{SEP}running: {}", text(&device["name"])).dim(), None));
        } else if let Some(sim) = live_sim.filter(|sim| {
            sim.is_object()
                && (ph.is_object()
                    || sim["device"] != cur["device_name"]
                    || sim["runtime"] != cur["runtime_name"])
        }) {
            spans.push((
                format!(
                    "{SEP}running: {}{SEP}{}",
                    text(&sim["device"]),
                    text(&sim["runtime"]).trim_start_matches("iOS ")
                )
                .dim(),
                None,
            ));
        }
        // What runs, apart from the stored setting below: its device's verified state.
        if live_sim.is_some_and(|sim| sim["slim"].is_array()) {
            spans.push((format!("{SEP}running slim").dim(), None));
        }
        if !cur.is_null() && !ph.is_object() {
            let on = cur["head"] == true;
            spans.push(("  head".dim(), None));
            spans.push(chip("off", !on, Act::Head(false)));
            spans.push(chip("on", on, Act::Head(true)));
            let stored_slim = cur["slim"].as_array();
            spans.push(("  slim".dim(), None));
            spans.push(chip("off", stored_slim.is_none(), Act::Slim(false)));
            spans.push(chip("on", stored_slim.is_some(), Act::Slim(true)));
            if let Some(keep) = stored_slim.filter(|kept| !kept.is_empty()) {
                let keep_names: Vec<&str> = keep.iter().filter_map(Value::as_str).collect();
                spans.push((format!(" except {}", keep_names.join(",")).dim(), None));
            }
        }
        if !narrow {
            spans.push((if ph.is_object() { "   (i)" } else { "   (d / i / h)" }.dim(), None));
        }
        self.strip(frame, area, spans);
    }

    pub(super) fn draw_chips(&mut self, frame: &mut Frame<'_>, area: Rect, narrow: bool) {
        let caret = |i| if self.input == Some(i) { "\u{258f}" } else { "" };
        let mut spans: Vec<(Span<'static>, Option<Act>)> = vec![
            ("filter ".dim(), Some(Act::Edit(Input::Filter))),
            (
                format!("{}{} ", self.filter, caret(Input::Filter)).into(),
                Some(Act::Edit(Input::Filter)),
            ),
            (" search ".dim(), Some(Act::Edit(Input::Search))),
            (
                format!("{}{} ", self.search, caret(Input::Search)).into(),
                Some(Act::Edit(Input::Search)),
            ),
        ];
        let (mut errors, mut warnings) = (0_usize, 0_usize);
        for record in self.view.iter().flatten() {
            match record.level {
                Level::Error => errors = errors.saturating_add(1),
                Level::Warn => warnings = warnings.saturating_add(1),
                Level::Info | Level::Debug => {}
            }
        }
        let chips_for = |numbers: bool| -> Vec<(Span<'static>, Option<Act>)> {
            let mut chips: Vec<(Span<'static>, Option<Act>)> = vec![("level".dim(), None)];
            for (label, level) in [
                ("all", None),
                ("err", Some(Level::Error)),
                ("warn", Some(Level::Warn)),
                ("info", Some(Level::Info)),
            ] {
                let n = match level {
                    Some(Level::Error) => errors,
                    Some(Level::Warn) => warnings,
                    _ => 0,
                };
                let numbered = if n > 0 && numbers {
                    format!("{label} {n}")
                } else {
                    label.to_owned()
                };
                let (span, act) = chip(&numbered, self.level == level, Act::Level(level));
                let style = level.filter(|_| n > 0).map_or(Style::new(), level_style);
                chips.push((span.patch_style(style), act));
            }
            chips.push((" source".dim(), None));
            for (label, source) in [
                ("all", None),
                ("build", Some(Source::Build)),
                ("out", Some(Source::Stdout)),
                ("err", Some(Source::Stderr)),
            ] {
                chips.push(chip(label, self.source == source, Act::Source(source)));
            }
            chips.push(("  ".into(), None));
            chips.push((" meta \u{25be} ".reversed(), Some(Act::Edit(Input::Meta))));
            chips
        };
        let width = |chips: &[(Span<'_>, Option<Act>)]| {
            chips.iter().map(|(span, _)| span.width()).sum::<usize>()
        };
        let lead = if narrow { 0 } else { width(&spans).saturating_add(2) };
        let full = chips_for(true);
        let chips = if lead.saturating_add(width(&full)) <= usize::from(area.width) {
            full
        } else {
            chips_for(false)
        };
        if narrow {
            self.strip(frame, Rect { height: 1, ..area }, spans);
            self.strip(
                frame,
                Rect {
                    y: area.y.saturating_add(1),
                    height: 1,
                    ..area
                },
                chips,
            );
        } else {
            spans.push(("  ".into(), None));
            spans.extend(chips);
            self.strip(frame, area, spans);
        }
    }

    fn draw_bottom(&mut self, frame: &mut Frame<'_>, area: Rect) {
        match &self.msg_since {
            Some((msg, at)) if *msg == self.msg => {
                if at.elapsed() >= MSG_FOR {
                    self.msg.clear();
                }
            }
            _ => self.msg_since = Some((self.msg.clone(), Instant::now())),
        }
        let key = |label: &str| Span::styled(format!(" {label} "), Style::new().reversed());
        let keys: Span<'static> = "  ? keys".dim();
        let spans: Vec<(Span<'static>, Option<Act>)> = match &self.prompt {
            Some(Prompt::Take(it, by, only)) => vec![
                (format!("{} is held by {by}. Take it over? ", it.name).yellow(), None),
                (key("y take over"), Some(Act::Take(it.clone(), only.clone()))),
                (" ".into(), None),
                (key("n cancel"), Some(Act::Cancel)),
            ],
            None => {
                let msg = (!self.msg.is_empty())
                    .then(|| (format!("{}  \u{2502}  ", self.msg).into(), None));
                let stale =
                    crate::STALE.lock().unwrap_or_else(PoisonError::into_inner).is_some().then(
                        || ("\u{26a0} the daemon is an older build  \u{2502}  ".yellow(), None),
                    );
                let gone = self.status.is_null().then(|| {
                    ("daemon gone \u{2014} reconnecting\u{2026}  \u{2502}  ".yellow(), None)
                });
                let held =
                    self.held_runs().map(|runs| (format!("{runs}  \u{2502}  ").yellow(), None));
                self.failed.retain_mut(|(_, shown)| {
                    shown.get_or_insert_with(Instant::now).elapsed() < MSG_FOR
                });
                let failed = self.failed.iter().map(|(why, _)| why.clone());
                let said = failed.chain(self.slow_actions());
                let actions = said.map(|note| (format!("{note}  \u{2502}  ").yellow(), None));
                let notes: Vec<(Span<'static>, Option<Act>)> =
                    gone.into_iter().chain(stale).chain(held).chain(actions).chain(msg).collect();
                let dib = match (self.focus, self.run_sel) {
                    (Focus::Running, RunSel::Dib(id)) if self.input.is_none() => {
                        self.lease(id).map(|lease| self.dib_keys(id, lease))
                    }
                    _ => None,
                };
                if let Some([(release, x_act), (renew, n_act)]) = dib {
                    let gap = if notes.is_empty() { "  " } else { "  \u{2502}  " };
                    let first = [(release.dim(), Some(x_act)), (gap.into(), None)];
                    let next = if self.running.iter().any(|row| row.run().is_some()) {
                        "  4 next dib  \u{2191}/\u{2193} select"
                    } else {
                        "  4 next dib"
                    };
                    let rest = [(renew.dim(), Some(n_act)), (next.dim(), None)];
                    first.into_iter().chain(notes).chain(rest).collect()
                } else {
                    let taken: usize = notes.iter().map(|(note, _)| note.width()).sum();
                    let used = taken.saturating_add(keys.width());
                    let room = usize::from(area.width).saturating_sub(used);
                    let hint = (self.hint(room).dim(), None);
                    notes.into_iter().chain([hint]).collect()
                }
            }
        };
        let mut line = area;
        if self.prompt.is_none() && self.input.is_none() {
            let w = u16::try_from(keys.width()).unwrap_or(u16::MAX).min(area.width);
            line.width = line.width.saturating_sub(w);
            let at = Rect { x: line.right(), width: w, ..area };
            self.strip(frame, at, vec![(keys, Some(Act::Edit(Input::Help)))]);
        }
        self.strip(frame, line, spans);
    }

    /// Ends handling an event or a key, begun by taking `msg` as `before`: `before` again when it
    /// set no message, else the new one, its `MSG_FOR` started over even when the text is the same.
    /// Asks the next question of `asked` once nothing else is open.
    pub(super) fn settle_msg(&mut self, before: String) {
        if self.msg.is_empty() {
            self.msg = before;
        } else {
            self.msg_since = None;
        }
        if self.prompt.is_none() && self.input.is_none() && !self.asked.is_empty() {
            self.prompt = Some(self.asked.remove(0));
        }
    }

    /// The bottom line's keys for where the focus is: the five most used there; `?` lists all.
    /// `width` is the room they have.
    fn hint(&self, width: usize) -> String {
        let run = self.r_runs().map_or(String::new(), |(words, _)| format!("r {words}  "));
        let ended = self.shown().is_some_and(|proc| !proc["ended_at"].is_null());
        match self.input {
            Some(Input::Targets { .. }) => "type to filter  enter choose  esc close".into(),
            Some(Input::Runtime) => "\u{2191}/\u{2193} move  enter pick  esc close".into(),
            Some(Input::Device) => {
                "type to filter  \u{2191}/\u{2193} move  enter pick  esc close".into()
            }
            Some(Input::Meta) => "\u{2191}/\u{2193} move  space toggle  esc close".into(),
            Some(Input::Help) => "\u{2191}/\u{2193} scroll  ? / esc close".into(),
            _ if self.focus == Focus::Logs
                && matches!(self.container, ContainerTab::Problems { .. }) =>
            {
                "\u{2191}/\u{2193} move  enter edit  b all/new  u rescan  p back".into()
            }
            _ if self.focus == Focus::Logs && self.container == ContainerTab::Tests => {
                let rows = self.test_rows();
                let selected = self.test_at(&rows).and_then(|at| rows.get(at));
                let enter = match (self.enter_opens(&rows), selected) {
                    (Some(Act::Failure(id, _)), _) if self.log_id() == Some(&id) => {
                        "enter open in logs"
                    }
                    (_, Some((TestRow::Group(_), _))) => "enter fold",
                    _ => "",
                };
                let keys: Vec<&str> = [
                    if rows.is_empty() { "" } else { "\u{2191}/\u{2193} test" },
                    enter,
                    if selected.is_some() { "space mark" } else { "" },
                    run.trim_end(),
                ]
                .into_iter()
                .filter(|key| !key.is_empty())
                .collect();
                let line = keys.join("  ");
                let with_failed = format!("{line}  F rerun failed  t logs");
                if keys.len() < 4
                    && !self.f_reruns().is_empty()
                    && Span::raw(&with_failed).width() <= width
                {
                    with_failed
                } else if keys.is_empty() {
                    "t logs".into()
                } else {
                    format!("{line}  t logs")
                }
            }
            _ if self.focus == Focus::Logs => {
                let back = match (self.sidebar, self.can_select()) {
                    (false, _) => "  z running",
                    (true, true) => "  esc back",
                    (true, false) => "",
                };
                let stop = if ended { "" } else { "s stop" };
                let keys = format!("\u{2191}/\u{2193} line  enter expand  {run}{stop}");
                format!("{}{back}", keys.trim_end())
            }
            _ => {
                let change = match self.sim_choice() {
                    _ if ended => "",
                    Some((_, choice)) if choice.at("physical").is_object() => "i device  ",
                    Some(_) => "d device  ",
                    None => "1 target  ",
                };
                let moves = if self.running.iter().any(|row| row.run().is_some()) {
                    "\u{2191}/\u{2193} run  \u{2190}/\u{2192} section  "
                } else {
                    ""
                };
                format!("{moves}{run}{change}tab next")
            }
        }
    }
}

pub(super) fn chip(label: &str, on: bool, act: Act) -> (Span<'static>, Option<Act>) {
    let padded = format!(" {label} ");
    (if on { padded.reversed() } else { padded.into() }, Some(act))
}

/// The chips `tabs(counts, short)` that fit `width`: counts go first, then the long labels, so
/// every tab stays clickable.
pub(super) fn fit_tabs(
    width: u16,
    tabs: impl Fn(bool, bool) -> Vec<(Span<'static>, Option<Act>)>,
) -> Vec<(Span<'static>, Option<Act>)> {
    let fits = |chips: &Vec<(Span<'static>, Option<Act>)>| {
        chips.iter().map(|(span, _)| span.width()).sum::<usize>() <= usize::from(width)
    };
    [(true, false), (false, false), (true, true)]
        .into_iter()
        .map(|(counts, short)| tabs(counts, short))
        .find(fits)
        .unwrap_or_else(|| tabs(false, true))
}

/// A build's `progress`: `▓▓░░░░░░ 31/126 crates`, `target 2/4 · ~210/323 steps` (`~`: the last
/// build's count), `target 2/4 · 57 steps` with no total, or past an estimated one; `narrow`, the
/// count alone. None without progress.
pub(crate) fn progress_text(pr: &Value, narrow: bool) -> Option<String> {
    let (done, unit) = (pr.at("done").as_u64()?, pr.at("unit").as_str()?);
    let est = if pr.at("estimated") == true { "~" } else { "" };
    let total = pr.at("total").as_u64().filter(|&count| est.is_empty() || done <= count);
    let count = total
        .map_or_else(|| format!("{done} {unit}"), |count| format!("{est}{done}/{count} {unit}"));
    let targets = pr.at("targets");
    let lead = match (narrow, targets.is_object(), total) {
        (false, true, _) => {
            format!("target {}/{}{SEP}", targets.at("started"), targets.at("total"))
        }
        (false, false, Some(goal)) if est.is_empty() => {
            let n =
                usize::try_from(done.saturating_mul(8).div_euclid(goal.max(1)).min(8)).unwrap_or(8);
            format!("{}{} ", "\u{2593}".repeat(n), "\u{2591}".repeat(8_usize.saturating_sub(n)))
        }
        _ => String::new(),
    };
    Some(format!("{lead}{count}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::Recent;
    use ratatui_core::backend::TestBackend;
    use ratatui_core::terminal::Terminal;
    use std::mem;
    use std::sync::mpsc;

    #[test]
    fn a_message_clears_itself_msg_for_after_it_shows() {
        let mut app = App::new(mpsc::channel().0, "/w".into());
        let mut term = Terminal::new(TestBackend::new(80, 1)).unwrap();
        let mut bottom = |pane: &mut App| {
            _ = term.draw(|frame| pane.draw_bottom(frame, frame.area())).unwrap();
        };
        app.msg = "stopped dev".into();
        bottom(&mut app);
        assert_eq!(app.msg, "stopped dev");
        app.msg_since =
            app.msg_since.take().map(|(msg, at)| (msg, at.checked_sub(MSG_FOR).unwrap()));
        bottom(&mut app);
        assert_eq!(app.msg, "", "gone once MSG_FOR has passed");
        app.msg = "started dev".into();
        bottom(&mut app);
        assert_eq!(app.msg, "started dev", "a new message starts the time over");
    }

    #[test]
    fn a_message_set_again_shows_for_msg_for_again() {
        let mut app = App::new(mpsc::channel().0, "/w".into());
        let mut term = Terminal::new(TestBackend::new(80, 1)).unwrap();
        let mut bottom = |pane: &mut App| {
            _ = term.draw(|frame| pane.draw_bottom(frame, frame.area())).unwrap();
        };
        app.msg = "no further match".into();
        bottom(&mut app);
        app.msg_since =
            app.msg_since.take().map(|(msg, at)| (msg, at.checked_sub(MSG_FOR).unwrap()));
        let said = mem::take(&mut app.msg);
        app.msg = "no further match".into();
        app.settle_msg(said);
        bottom(&mut app);
        assert_eq!(app.msg, "no further match", "the same text, set again, starts over");
        let quiet = mem::take(&mut app.msg);
        app.settle_msg(quiet);
        assert!(app.msg_since.is_some() && app.msg == "no further match", "nothing set: kept");
    }

    #[test]
    fn a_gone_daemon_says_so_until_its_next_status() {
        let mut app = App::new(mpsc::channel().0, "/w".into());
        let mut term = Terminal::new(TestBackend::new(100, 1)).unwrap();
        let mut bottom = |pane: &mut App| {
            _ = term.draw(|frame| pane.draw_bottom(frame, frame.area())).unwrap();
            (0..100).map(|x| term.backend().buffer()[(x, 0)].symbol()).collect::<String>()
        };
        app.on_event(&serde_json::json!({"event": "gone"}));
        assert!(bottom(&mut app).starts_with("daemon gone \u{2014} reconnecting\u{2026}"));
        app.msg_since = Some((String::new(), Instant::now().checked_sub(MSG_FOR).unwrap()));
        assert!(bottom(&mut app).starts_with("daemon gone"), "doesn't fade");
        app.status = serde_json::json!({"processes": []});
        assert!(!bottom(&mut app).contains("daemon gone"));
    }

    #[test]
    fn the_header_says_why_there_are_no_targets() {
        let mut app = App::new(mpsc::channel().0, "/w".into());
        app.no_targets = "Project.swift found, run `tuist generate`".into();
        let mut term = Terminal::new(TestBackend::new(100, 2)).unwrap();
        let mut header = |pane: &mut App| {
            _ = term.draw(|frame| pane.draw_header(frame, frame.area(), false)).unwrap();
            (0..100).map(|x| term.backend().buffer()[(x, 0)].symbol()).collect::<String>()
        };
        assert!(header(&mut app).contains("Project.swift found"));
    }

    #[test]
    fn the_header_says_you_for_a_run_of_this_pane() {
        let mut app = App::new(mpsc::channel().0, "/w".into());
        app.run = Some("1".into());
        let mut term = Terminal::new(TestBackend::new(100, 2)).unwrap();
        for (holder, shows) in [
            (crate::holder(), "  you  up "),
            ("probe".into(), "  probe  up "),
        ] {
            app.status = serde_json::json!({"processes": [{
                "id": "1", "target": "app", "dir": "/w", "state": "running", "holder": holder,
                "since": now_ms()
            }]});
            _ = term.draw(|frame| app.draw_header(frame, frame.area(), false)).unwrap();
            let line: String = (0..100).map(|x| term.backend().buffer()[(x, 0)].symbol()).collect();
            assert!(line.contains(shows), "{line}");
        }
    }

    #[test]
    fn the_header_of_a_picked_run_says_build_only_and_quiet() {
        let mut app = App::new(mpsc::channel().0, "/w".into());
        let (min, now) = (60_000, now_ms());
        app.status = serde_json::json!({"processes": [{
            "id": "1", "target": "app", "dir": "/w", "kind": "app", "state": "building",
            "scope": "build-only", "holder": "probe", "since": now - 13 * min,
            "output_at": now - 12 * min - 1000
        }]});
        app.run = Some("1".into());
        let mut term = Terminal::new(TestBackend::new(100, 2)).unwrap();
        _ = term.draw(|frame| app.draw_header(frame, frame.area(), false)).unwrap();
        let line: String = (0..100).map(|x| term.backend().buffer()[(x, 0)].symbol()).collect();
        assert!(line.starts_with("app \u{25be} [building] (build only) quiet 12m  "), "{line}");
    }

    #[test]
    fn the_hint_line_shows_at_most_five_keys() {
        let mut app = App::new(mpsc::channel().0, "/w".into());
        for focus in [Focus::Running, Focus::Logs] {
            app.focus = focus;
            let hint = app.hint(112);
            assert!(hint.split("  ").count() <= 5, "{hint}");
        }
        let run = serde_json::json!({"id": "e1", "target": "api", "dir": "/w", "ended_at": 1_i32});
        (app.history, app.recent) = (vec![run], Recent::Open(1));
        app.rebuild_items();
        (app.run, app.focus) = (Some("e1".into()), Focus::Running);
        let ended = app.hint(112);
        assert!(ended.split("  ").count() <= 5 && ended.contains("  \u{2190}/\u{2192} section  "));
        app.focus = Focus::Logs;
        let logs = app.hint(112);
        assert!(!logs.contains("s stop"), "a finished run can't be stopped: {logs}");
        (app.focus, app.container) = (Focus::Logs, ContainerTab::Problems { from_tests: false });
        let problems = app.hint(112);
        assert!(problems.split("  ").count() <= 5 && problems.ends_with("p back"), "{problems}");
        app.container = ContainerTab::Tests;
        let tests = app.hint(112);
        assert!(tests.split("  ").count() <= 5 && tests.ends_with("t logs"), "{tests}");
    }
}

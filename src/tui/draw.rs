use super::fmt::{ago, level_style, text};
use super::sidebar::{badge, heads, quiet_text, remote_slots};
use super::{Act, App, Focus, Input, Item, MSG_FOR, NARROW, Prompt, WIDE};
use crate::daemon::{At as _, now_ms, who};
use crate::eco::{Level, Source};
use ratatui_core::layout::{Constraint, Layout, Rect};
use ratatui_core::style::{Style, Stylize as _};
use ratatui_core::terminal::Frame;
use ratatui_core::text::{Line, Span};
use ratatui_widgets::block::Block;
use serde_json::Value;
use std::time::Instant;

impl App {
    /// Lays `spans` out left to right in `area`; spans with an action become click targets.
    pub(super) fn strip(
        &mut self,
        f: &mut Frame<'_>,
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
            let r = Rect::new(x, area.y, w, 1);
            f.render_widget(span, r);
            if let Some(a) = act {
                self.hits.push((r, a));
            }
            x = x.saturating_add(w);
        }
    }

    pub(super) fn draw(&mut self, f: &mut Frame<'_>) {
        self.hits.clear();
        let area = f.area();
        let narrow = area.width < NARROW;
        let [main, bottom] =
            Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(area);
        let secs: Vec<&str> = self.running.iter().map(|(s, _)| *s).collect();
        let running_rows = u16::try_from(if secs.is_empty() {
            0
        } else {
            secs.len()
                .saturating_add((0..secs.len()).filter(|&i| heads(&secs, i)).count())
                .saturating_add(2)
        })
        .unwrap_or(u16::MAX);
        let (running_area, tabs_area, right) = if !self.sidebar {
            (Rect::default(), Rect::default(), main)
        } else if area.width >= WIDE {
            let [left, right] =
                Layout::horizontal([Constraint::Length(36), Constraint::Min(1)]).areas(main);
            let [t, r] = Layout::vertical([
                Constraint::Min(1),
                Constraint::Length(running_rows.min(left.height.saturating_mul(2).div_euclid(5))),
            ])
            .areas(left);
            (r, t, right)
        } else {
            let tab_rows = u16::try_from(match self.tab {
                Focus::Targets => self.items.len(),
                Focus::History => self.runs.len(),
                Focus::Dibs => self
                    .leases()
                    .saturating_add(self.status.at("queue").as_array().map_or(0, Vec::len)),
                Focus::Running | Focus::Tests | Focus::Problems | Focus::Logs => 1,
            })
            .unwrap_or(u16::MAX);
            let band = running_rows
                .max(tab_rows.saturating_add(2))
                .max(5)
                .min(main.height.saturating_mul(2).div_euclid(5));
            let [top, right] =
                Layout::vertical([Constraint::Length(band), Constraint::Min(1)]).areas(main);
            let [t, r] = match running_rows {
                0 => [top, Rect::default()],
                _ => Layout::horizontal([Constraint::Percentage(55), Constraint::Percentage(45)])
                    .areas(top),
            };
            (r, t, right)
        };
        let chip_rows = if narrow { 2 } else { 1 };
        let header_rows = if self.sim_choice().is_some() { 3 } else { 2 };
        let [header, chips, logs_area] = Layout::vertical([
            Constraint::Length(header_rows),
            Constraint::Length(chip_rows),
            Constraint::Min(1),
        ])
        .areas(right);
        self.logs_area = logs_area;

        self.running_area = running_area;
        self.tabs_area = tabs_area;
        if !running_area.is_empty() {
            self.draw_running(f, running_area);
        }
        if !tabs_area.is_empty() {
            self.draw_tabs(f, tabs_area);
        }
        self.draw_header(f, header, narrow);
        self.draw_chips(f, chips, narrow);
        if self.report_on() {
            self.draw_report(f, logs_area);
        } else {
            self.draw_logs(f, logs_area);
        }
        self.draw_bottom(f, bottom);
        self.draw_list(f, bottom.y);
        self.draw_meta(f, bottom.y);
        self.draw_help(f, bottom.y);
    }

    /// The open runtime or device list, as a popup under its field that ends above `bottom_y`.
    /// Drawn last: the full-frame Cancel hit it pushes, then its rows, win every click while it's
    /// open.
    fn draw_list(&mut self, f: &mut Frame<'_>, bottom_y: u16) {
        let Some(input) = self.input.filter(|_| self.list_open()) else {
            return;
        };
        if self.sim_choice().is_none() {
            self.input = None;
            return;
        }
        let anchor = self
            .hits
            .iter()
            .find(|(_, a)| matches!(a, Act::Edit(i) if *i == input))
            .map(|(r, _)| *r);
        let (labels, now) = self.list();
        let n = labels.len();
        self.pick = self.pick.min(n.saturating_sub(1));
        let title = match input {
            Input::Device => {
                format!(
                    " {}▏ {}/{n} ",
                    self.device,
                    if n == 0 { 0 } else { self.pick.saturating_add(1) }
                )
            }
            Input::Filter | Input::Search | Input::Runtime | Input::Meta | Input::Help => {
                String::new()
            }
        };
        let screen = f.area();
        let inner_w = labels
            .iter()
            .map(|l| l.chars().count().saturating_add(4))
            .max()
            .unwrap_or(0)
            .max(title.chars().count())
            .max(10);
        let w = u16::try_from(inner_w).unwrap_or(u16::MAX).saturating_add(2).min(screen.width);
        // No anchor: the pane is too short to draw the selector line at all.
        let anchor = anchor.unwrap_or_else(|| Rect { y: bottom_y, ..Rect::default() });
        let left = anchor.x.min(screen.right().saturating_sub(w));
        let top = anchor.y.saturating_add(1);
        let room = bottom_y.saturating_sub(top);
        if room < 3 {
            self.input = None;
            self.msg = "pane too short for the list".into();
            return;
        }
        let h = u16::try_from(n.max(1)).unwrap_or(u16::MAX).saturating_add(2).min(room);
        let area = Rect::new(left, top, w, h);
        let shown = usize::from(h.saturating_sub(2));
        // The window follows the highlight, centred where possible, so the wheel needs no scroll
        // offset of its own.
        let start = self.pick.saturating_sub(shown.div_euclid(2)).min(n.saturating_sub(shown));
        f.render_widget(ratatui_widgets::clear::Clear, area);
        let block = Block::bordered().title(title);
        let inner = block.inner(area);
        f.render_widget(block, area);
        self.hits.push((screen, Act::Cancel));
        if n == 0 {
            f.render_widget(Line::from(" no match").dim(), Rect { height: 1, ..inner });
        }
        for (k, (i, name)) in labels.iter().enumerate().skip(start).take(shown).enumerate() {
            let row_y = inner.y.saturating_add(u16::try_from(k).unwrap_or(u16::MAX));
            let row = Rect::new(inner.x, row_y, inner.width, 1);
            let label = format!(
                " {} {name:<width$}",
                if now == Some(i) { "•" } else { " " },
                width = usize::from(inner.width)
            );
            let mut line = Line::from(label);
            if self.physical_row(i).is_some_and(|d| d["state"] == "unavailable") {
                line = line.dim();
            }
            f.render_widget(if i == self.pick { line.reversed() } else { line }, row);
            self.hits.push((row, Act::Pick(i)));
        }
    }

    fn draw_header(&mut self, f: &mut Frame<'_>, area: Rect, narrow: bool) {
        let mut first: Vec<(Span<'static>, Option<Act>)> = vec![];
        if !self.sidebar {
            first.push((" ☰ ".reversed(), Some(Act::Sidebar)));
            first.push((" ".into(), None));
            let n = self.running.len();
            first.push((
                if n > 0 {
                    format!(" ⟳ {n} running ").reversed()
                } else {
                    "nothing running".dim()
                },
                Some(Act::Sidebar),
            ));
            first.push(("  ".into(), None));
        }
        let Some(it) = self.current() else {
            if !self.sidebar || self.tab != Focus::Targets {
                first.push((self.no_targets.clone().dim(), None));
            }
            self.strip(f, Rect { height: 1, ..area }, first);
            return;
        };
        let p = self.pinned().or_else(|| self.proc_of(&it)).cloned();
        let mut info = vec![it.name.clone().bold(), " ".into()];
        match &p {
            Some(p) => {
                info.push(badge(p));
                if let Some(s) = progress_text(p.at("progress"), narrow) {
                    info.push(format!(" {s}").dim());
                }
                if p.at("scope") == "build-only" {
                    info.push(" (build only)".dim());
                }
                if let Some(q) = quiet_text(p, now_ms()) {
                    info.push(format!(" {q}").yellow());
                }
                info.push(
                    format!("  {}", who(text(p.at("holder")), p.at("agent").as_str())).into(),
                );
                let since = p.at("since").as_u64().unwrap_or_default();
                info.push(p.at("ended_at").as_u64().map_or_else(
                    || format!("  up {}", ago(now_ms().saturating_sub(since))).dim(),
                    |end| format!("  took {}", ago(end.saturating_sub(since))).dim(),
                ));
                // A run sent there as it starts doesn't await a slot here, but is moving while its
                // copy syncs.
                if let (Some(h), true) = (
                    p.at("remote").at("name").as_str(),
                    p.at("awaits_slot") == true || p.at("remote").at("id").is_null(),
                ) {
                    let doing = if p.at("remote").at("id").is_null() {
                        "moving to"
                    } else {
                        "queued for a build slot on"
                    };
                    info.push(format!("  {doing} {h}").yellow());
                } else if p.at("awaits_slot") == true {
                    let b = self.status.at("builds");
                    let busy = b["running"].as_array().map_or(0, Vec::len);
                    let there =
                        remote_slots(&b["remote"]).map_or(String::new(), |r| format!("; {r}"));
                    info.push(
                        format!("  queued for a build slot ({busy} of {} busy{there})", b["cap"])
                            .yellow(),
                    );
                } else if p.at("state") == "queued" {
                    let udid = p.at("device").at("udid");
                    let lease = self
                        .status
                        .at("leases")
                        .as_array()
                        .into_iter()
                        .flatten()
                        .find(|l| l.at("device").at("udid") == udid);
                    let behind = lease.map_or(String::new(), |l| {
                        format!(" behind {}", who(text(l.at("holder")), l.at("agent").as_str()))
                    });
                    info.push(
                        format!("  queued for {}{behind}", text(p.at("device").at("name")))
                            .yellow(),
                    );
                }
            }
            None => info.push("not running".dim()),
        }
        if !it.local {
            info.push(format!("  {}", it.dir.display()).dim());
        }
        first.extend(info.into_iter().map(|s| (s, None)));
        self.strip(f, Rect { height: 1, ..area }, first);

        let buttons = self.header_buttons(&it, p.as_ref(), narrow);
        let (y1, y2) = (area.y.saturating_add(1), area.y.saturating_add(2));
        self.strip(f, Rect { y: y1, height: 1, ..area }, buttons);
        if let Some((_, cur)) = self.sim_choice().filter(|_| area.height > 2) {
            self.draw_sim(f, Rect { y: y2, height: 1, ..area }, narrow, &cur, p.as_ref());
        }
    }

    /// The header's button line for `it`, whose shown process is `p`.
    fn header_buttons(
        &self,
        it: &Item,
        p: Option<&Value>,
        narrow: bool,
    ) -> Vec<(Span<'static>, Option<Act>)> {
        let running =
            p.is_some_and(|p| matches!(text(&p["state"]), "running" | "building" | "queued"));
        let has_port = p.is_some_and(|p| p["port"].is_u64());
        let button = |icon: &str, word: &str, key: &str| {
            let label = if narrow {
                format!(" {icon} ")
            } else {
                format!(" {icon} {word} ({key}) ")
            };
            Span::styled(label, Style::new().reversed())
        };
        let mut buttons = vec![];
        let marked = self.marked();
        if !marked.is_empty() {
            buttons.push((
                button("▶", &format!("run {} marked", marked.len()), "r"),
                Some(Act::Run(marked)),
            ));
            buttons.push((" ".into(), None));
        } else if p.is_none_or(|p| p["kind"] != "exec") {
            let (icon, word) = match (running, self.only_builds(it)) {
                (true, _) => ("⟳", "restart"),
                (false, true) => ("▶", "build"),
                (false, false) => ("▶", "run"),
            };
            buttons.push((button(icon, word, "r"), Some(Act::Run(vec![]))));
            buttons.push((" ".into(), None));
        }
        let failed = self.failed_ids();
        if !failed.is_empty() && !running {
            buttons.push((button("↻", "failed", "F"), Some(Act::Run(failed))));
            buttons.push((" ".into(), None));
        }
        if running {
            buttons.push((button("■", "stop", "s"), Some(Act::Stop)));
            buttons.push((" ".into(), None));
        }
        if has_port || running && p.is_some_and(|p| p["simulator"].is_object()) {
            buttons.push((button("↗", "open", "o"), Some(Act::Open)));
            buttons.push((" ".into(), None));
        }
        buttons.push((button("⚑", "mark", "m"), Some(Act::Mark)));
        if p.is_some_and(|p| p["kind"] == "test" || !p["tests"].is_null()) {
            let on = self.report_on();
            buttons.push(("  ".into(), None));
            buttons.push(chip("logs", !on, Act::View(false)));
            buttons.push(chip("report", on, Act::View(true)));
            if !narrow {
                buttons.push((" (t)".dim(), None));
            }
        }
        buttons
    }

    /// The runtime and device fields (each opens its list), then notes; `p` is the target's latest
    /// process, for `running:`. iOS's: `sims` lists iOS runtimes and device types only; a second
    /// `eco::Platform` would give it a `platform` param.
    fn draw_sim(
        &mut self,
        f: &mut Frame<'_>,
        area: Rect,
        narrow: bool,
        cur: &Value,
        p: Option<&Value>,
    ) {
        let mut spans: Vec<(Span<'static>, Option<Act>)> =
            if narrow { vec![] } else { vec![("sim  ".dim(), None)] };
        let ph = &cur["physical"];
        match &self.runtimes {
            _ if ph.is_object() => {
                spans.push((
                    format!("{} ▾", text(&ph["name"])).into(),
                    Some(Act::Edit(Input::Runtime)),
                ));
                spans.push((
                    format!("  {} · {}", text(&ph["model"]), text(&ph["state"])).into(),
                    None,
                ));
            }
            Some(rts) if rts.is_empty() || cur.is_null() => {
                let pick = (!self.physical.is_empty()).then_some(Act::Edit(Input::Runtime));
                spans.push((
                    format!("no iOS runtimes installed{}", if pick.is_some() { " ▾" } else { "" })
                        .dim(),
                    pick,
                ));
            }
            None if cur.is_null() => spans.push(("loading simulators…".dim(), None)),
            _ => {
                let rt = text(&cur["runtime_name"]);
                let rt = if narrow { rt.trim_start_matches("iOS ") } else { rt };
                let field = if cur["installed"] == false {
                    format!("{rt} (not installed) ▾").red()
                } else {
                    format!("{rt} ▾").into()
                };
                spans.push((field, Some(Act::Edit(Input::Runtime))));
                spans.push(("  ".into(), None));
                spans.push((
                    format!("{} ▾", text(&cur["device_name"])).into(),
                    Some(Act::Edit(Input::Device)),
                ));
            }
        }
        if cur["default"] == true && !ph.is_object() {
            spans.push((" default".dim(), None));
        }
        if cur["template"] == true && !ph.is_object() {
            spans.push((" · template".dim(), None));
        }
        let live = p.filter(|p| matches!(text(&p["state"]), "running" | "building" | "queued"));
        let (sim, dev) = (live.map(|run| &run["simulator"]), live.map(|run| &run["device"]));
        if let Some(d) = dev.filter(|d| d.is_object() && d["udid"] != ph["udid"]) {
            spans.push((format!(" · running: {}", text(&d["name"])).dim(), None));
        } else if let Some(s) = sim.filter(|s| {
            s.is_object()
                && (ph.is_object()
                    || s["device"] != cur["device_name"]
                    || s["runtime"] != cur["runtime_name"])
        }) {
            spans.push((
                format!(
                    " · running: {} · {}",
                    text(&s["device"]),
                    text(&s["runtime"]).trim_start_matches("iOS ")
                )
                .dim(),
                None,
            ));
        }
        // What runs, apart from the stored setting below: its device's verified state.
        if sim.is_some_and(|s| s["slim"].is_array()) {
            spans.push((" · running slim".dim(), None));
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
            if let Some(keep) = stored_slim.filter(|k| !k.is_empty()) {
                let keep: Vec<&str> = keep.iter().filter_map(Value::as_str).collect();
                spans.push((format!(" except {}", keep.join(",")).dim(), None));
            }
        }
        if !narrow {
            spans.push((if ph.is_object() { "   (i)" } else { "   (d / i / h)" }.dim(), None));
        }
        self.strip(f, area, spans);
    }

    fn draw_chips(&mut self, f: &mut Frame<'_>, area: Rect, narrow: bool) {
        let caret = |i| if self.input == Some(i) { "▏" } else { "" };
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
        for r in self.view.iter().flatten() {
            match r.level {
                Level::Error => errors = errors.saturating_add(1),
                Level::Warn => warnings = warnings.saturating_add(1),
                Level::Info | Level::Debug => {}
            }
        }
        let chips = |numbers: bool| -> Vec<(Span<'static>, Option<Act>)> {
            let mut chips: Vec<(Span<'static>, Option<Act>)> = vec![("level".dim(), None)];
            for (label, l) in [
                ("all", None),
                ("err", Some(Level::Error)),
                ("warn", Some(Level::Warn)),
                ("info", Some(Level::Info)),
            ] {
                let n = match l {
                    Some(Level::Error) => errors,
                    Some(Level::Warn) => warnings,
                    _ => 0,
                };
                let label = if n > 0 && numbers {
                    format!("{label} {n}")
                } else {
                    label.to_owned()
                };
                let (span, act) = chip(&label, self.level == l, Act::Level(l));
                let style = l.filter(|_| n > 0).map_or(Style::new(), level_style);
                chips.push((span.patch_style(style), act));
            }
            chips.push((" source".dim(), None));
            for (label, s) in [
                ("all", None),
                ("build", Some(Source::Build)),
                ("out", Some(Source::Stdout)),
                ("err", Some(Source::Stderr)),
            ] {
                chips.push(chip(label, self.source == s, Act::Source(s)));
            }
            chips.push(("  ".into(), None));
            chips.push((" meta ▾ ".reversed(), Some(Act::Edit(Input::Meta))));
            chips
        };
        let width = |c: &[(Span<'_>, Option<Act>)]| c.iter().map(|(s, _)| s.width()).sum::<usize>();
        let lead = if narrow { 0 } else { width(&spans).saturating_add(2) };
        let full = chips(true);
        let chips = if lead.saturating_add(width(&full)) <= usize::from(area.width) {
            full
        } else {
            chips(false)
        };
        if narrow {
            self.strip(f, Rect { height: 1, ..area }, spans);
            self.strip(
                f,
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
            self.strip(f, area, spans);
        }
    }

    fn draw_bottom(&mut self, f: &mut Frame<'_>, area: Rect) {
        match &self.msg_since {
            Some((m, at)) if *m == self.msg => {
                if at.elapsed() >= MSG_FOR {
                    self.msg.clear();
                }
            }
            _ => self.msg_since = Some((self.msg.clone(), Instant::now())),
        }
        let key = |s: &str| Span::styled(format!(" {s} "), Style::new().reversed());
        let spans: Vec<(Span<'static>, Option<Act>)> = match &self.prompt {
            Some(Prompt::Take(it, by, only)) => vec![
                (format!("{} is held by {by}. Take it over? ", it.name).yellow(), None),
                (key("y take over"), Some(Act::Take(only.clone()))),
                (" ".into(), None),
                (key("n cancel"), Some(Act::Cancel)),
            ],
            Some(Prompt::Lease(id)) => vec![
                (format!("dibs {id}: ").into(), None),
                (key("x release"), Some(Act::Release(*id))),
                (" ".into(), None),
                (key("n renew 2h"), Some(Act::Renew(*id))),
                (" ".into(), None),
                (key("esc cancel"), Some(Act::Cancel)),
            ],
            None => {
                let msg =
                    (!self.msg.is_empty()).then(|| (format!("{}  │  ", self.msg).into(), None));
                let stale = crate::STALE
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .is_some()
                    .then(|| ("⚠ the daemon is an older build  │  ".yellow(), None));
                let gone = self
                    .status
                    .is_null()
                    .then(|| ("daemon gone — reconnecting…  │  ".yellow(), None));
                gone.into_iter()
                    .chain(stale)
                    .chain(msg)
                    .chain([(self.hint().dim(), None)])
                    .collect()
            }
        };
        let mut line = area;
        if self.prompt.is_none() && self.input.is_none() {
            let keys: Span<'static> = "  ? keys".dim();
            let w = u16::try_from(keys.width()).unwrap_or(u16::MAX).min(area.width);
            line.width = line.width.saturating_sub(w);
            let at = Rect { x: line.right(), width: w, ..area };
            self.strip(f, at, vec![(keys, Some(Act::Edit(Input::Help)))]);
        }
        self.strip(f, line, spans);
    }

    /// Ends handling an event or a key, begun by taking `msg` as `before`: `before` again when it
    /// set no message, else the new one, its `MSG_FOR` started over even when the text is the same.
    pub(super) fn settle_msg(&mut self, before: String) {
        if self.msg.is_empty() {
            self.msg = before;
        } else {
            self.msg_since = None;
        }
    }

    /// The bottom line's keys for where the focus is: the five most used there; `?` lists all.
    fn hint(&self) -> String {
        let builds = self.current().is_some_and(|it| self.only_builds(&it));
        let run = match (self.shown_exec(), builds) {
            (true, _) => "",
            (false, true) => "r build  ",
            (false, false) => "r run  ",
        };
        match self.input {
            Some(Input::Runtime) => "↑/↓ move  enter pick  esc close".into(),
            Some(Input::Device) => "type to filter  ↑/↓ move  enter pick  esc close".into(),
            Some(Input::Meta) => "↑/↓ move  space toggle  esc close".into(),
            Some(Input::Help) => "↑/↓ scroll  ? / esc close".into(),
            _ if self.focus == Focus::Logs && self.report_on() => {
                let r = if self.report_failures().is_empty() {
                    run
                } else {
                    "r rerun it  "
                };
                format!("↑/↓ failure  enter open in logs  {r}t logs  s stop")
            }
            _ if self.focus == Focus::Logs => {
                let back = if self.sidebar { "esc back" } else { "z sidebar" };
                format!("↑/↓ line  enter expand  {run}s stop  {back}")
            }
            _ if self.focus == Focus::Running => {
                format!("↑/↓ select  {run}s stop  o open  tab next")
            }
            _ if self.focus == Focus::History => format!("↑/↓ run  ←/→ section  {run}tab next"),
            _ if self.focus == Focus::Dibs => "↑/↓ select  enter release/renew  tab next".into(),
            _ if self.focus == Focus::Problems => {
                "↑/↓ move  ←/→ fold  enter edit  b all/new  u rescan".into()
            }
            _ if self.focus == Focus::Tests => {
                let r = if self.marked().is_empty() {
                    "r run it  F rerun failed"
                } else {
                    "r run marked  esc unmark"
                };
                format!("↑/↓ select  enter fold/open failure  space mark  {r}")
            }
            _ => {
                let sim = match self.sim_choice() {
                    Some((_, c)) if c.at("physical").is_object() => "i destination  tab next",
                    Some(_) => "d device  i runtime",
                    None => "o open  tab next",
                };
                format!("↑/↓ select  {run}s stop  {sim}")
            }
        }
    }
}

pub(super) fn chip(label: &str, on: bool, a: Act) -> (Span<'static>, Option<Act>) {
    let s = format!(" {label} ");
    (if on { s.reversed() } else { s.into() }, Some(a))
}

/// A build's `progress`: `▓▓░░░░░░ 31/126 crates`, `target 2/4 · ~210/323 steps` (`~`: the last
/// build's count), `target 2/4 · 57 steps` with no total, or past an estimated one; `narrow`, the
/// count alone. None without progress.
pub(crate) fn progress_text(pr: &Value, narrow: bool) -> Option<String> {
    let (done, unit) = (pr.at("done").as_u64()?, pr.at("unit").as_str()?);
    let est = if pr.at("estimated") == true { "~" } else { "" };
    let total = pr.at("total").as_u64().filter(|&t| est.is_empty() || done <= t);
    let count =
        total.map_or_else(|| format!("{done} {unit}"), |t| format!("{est}{done}/{t} {unit}"));
    let targets = pr.at("targets");
    let lead = match (narrow, targets.is_object(), total) {
        (false, true, _) => format!("target {}/{} · ", targets.at("started"), targets.at("total")),
        (false, false, Some(t)) if est.is_empty() => {
            let n =
                usize::try_from(done.saturating_mul(8).div_euclid(t.max(1)).min(8)).unwrap_or(8);
            format!("{}{} ", "▓".repeat(n), "░".repeat(8_usize.saturating_sub(n)))
        }
        _ => String::new(),
    };
    Some(format!("{lead}{count}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui_core::backend::TestBackend;
    use ratatui_core::terminal::Terminal;
    use std::sync::mpsc;

    #[test]
    fn a_message_clears_itself_msg_for_after_it_shows() {
        let mut app = App::new(mpsc::channel().0, "/w".into());
        let mut term = Terminal::new(TestBackend::new(80, 1)).unwrap();
        let mut bottom = |pane: &mut App| {
            _ = term.draw(|f| pane.draw_bottom(f, f.area())).unwrap();
        };
        app.msg = "stopped dev".into();
        bottom(&mut app);
        assert_eq!(app.msg, "stopped dev");
        app.msg_since = app.msg_since.take().map(|(m, at)| (m, at.checked_sub(MSG_FOR).unwrap()));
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
            _ = term.draw(|f| pane.draw_bottom(f, f.area())).unwrap();
        };
        app.msg = "no further match".into();
        bottom(&mut app);
        app.msg_since = app.msg_since.take().map(|(m, at)| (m, at.checked_sub(MSG_FOR).unwrap()));
        let said = std::mem::take(&mut app.msg);
        app.msg = "no further match".into();
        app.settle_msg(said);
        bottom(&mut app);
        assert_eq!(app.msg, "no further match", "the same text, set again, starts over");
        let quiet = std::mem::take(&mut app.msg);
        app.settle_msg(quiet);
        assert!(app.msg_since.is_some() && app.msg == "no further match", "nothing set: kept");
    }

    #[test]
    fn a_gone_daemon_says_so_until_its_next_status() {
        let mut app = App::new(mpsc::channel().0, "/w".into());
        let mut term = Terminal::new(TestBackend::new(100, 1)).unwrap();
        let mut bottom = |pane: &mut App| {
            _ = term.draw(|f| pane.draw_bottom(f, f.area())).unwrap();
            (0..100).map(|x| term.backend().buffer()[(x, 0)].symbol()).collect::<String>()
        };
        app.on_event(&serde_json::json!({"event": "gone"}));
        assert!(bottom(&mut app).starts_with("daemon gone — reconnecting…"));
        app.msg_since = Some((String::new(), Instant::now().checked_sub(MSG_FOR).unwrap()));
        assert!(bottom(&mut app).starts_with("daemon gone"), "doesn't fade");
        app.status = serde_json::json!({"processes": []});
        assert!(!bottom(&mut app).contains("daemon gone"));
    }

    #[test]
    fn the_header_says_why_there_are_no_targets_unless_the_targets_tab_does() {
        let mut app = App::new(mpsc::channel().0, "/w".into());
        app.no_targets = "Project.swift found, run `tuist generate`".into();
        let mut term = Terminal::new(TestBackend::new(100, 2)).unwrap();
        let mut header = |pane: &mut App| {
            _ = term.draw(|f| pane.draw_header(f, f.area(), false)).unwrap();
            (0..100).map(|x| term.backend().buffer()[(x, 0)].symbol()).collect::<String>()
        };
        assert!(!header(&mut app).contains("Project.swift"), "the targets tab says it");
        app.tab = Focus::History;
        assert!(header(&mut app).contains("Project.swift found"), "another tab is open");
        (app.tab, app.sidebar) = (Focus::Targets, false);
        assert!(header(&mut app).contains("Project.swift found"), "the sidebar is hidden");
    }

    #[test]
    fn the_header_of_a_pinned_run_says_build_only_and_quiet() {
        let mut app = App::new(mpsc::channel().0, "/w".into());
        let (min, now) = (60_000, now_ms());
        app.status = serde_json::json!({"processes": [{
            "id": "1", "target": "app", "dir": "/w", "kind": "app", "state": "building",
            "scope": "build-only", "holder": "probe", "since": now - 13 * min,
            "output_at": now - 12 * min - 1000
        }]});
        app.run = Some("1".into());
        let mut term = Terminal::new(TestBackend::new(100, 2)).unwrap();
        _ = term.draw(|f| app.draw_header(f, f.area(), false)).unwrap();
        let line: String = (0..100).map(|x| term.backend().buffer()[(x, 0)].symbol()).collect();
        assert!(line.starts_with("app [building] (build only) quiet 12m  "), "{line}");
    }

    #[test]
    fn the_hint_line_shows_at_most_five_keys() {
        let mut app = App::new(mpsc::channel().0, "/w".into());
        for f in [
            Focus::Running,
            Focus::Targets,
            Focus::Tests,
            Focus::History,
            Focus::Dibs,
            Focus::Problems,
            Focus::Logs,
        ] {
            app.focus = f;
            let hint = app.hint();
            assert!(hint.split("  ").count() <= 5, "{hint}");
        }
    }
}

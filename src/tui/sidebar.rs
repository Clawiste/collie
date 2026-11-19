use super::draw::{chip, progress_text};
use super::fmt::{ago, level_style, text};
use super::state::inside;
use super::{Act, App, Focus, TABS};
use crate::daemon::{now_ms, who};
use crate::eco::Level;
use ratatui::prelude::*;
use ratatui::widgets::Block;
use serde_json::Value;
use std::fmt::Write as _;
use std::path::Path;

/// A lease's index among the selectable ones, and its id.
type LeaseAt = (usize, u64);

impl App {
    /// Every live process, under section headers; the window follows the pinned one, and the title
    /// counts what is out of view.
    pub(super) fn draw_running(&mut self, f: &mut Frame<'_>, area: Rect) {
        let secs: Vec<&'static str> = self.running.iter().map(|(s, _)| *s).collect();
        let mut rows: Vec<(Option<usize>, &'static str)> = vec![];
        for (i, s) in secs.iter().enumerate() {
            if heads(&secs, i) {
                rows.push((None, s));
            }
            rows.push((Some(i), s));
        }
        let h = usize::from(area.height.saturating_sub(2));
        let sel = self.live_row();
        let at = rows.iter().position(|(r, _)| r.is_some() && *r == sel).unwrap_or(0);
        let first = window(&rows.iter().map(|(r, _)| r.is_none()).collect::<Vec<_>>(), at, h);
        let below = rows.len().saturating_sub(first + h);
        let mut title = format!("running {}", self.running.len());
        if first > 0 {
            let _ = write!(title, " ↑{first}");
        }
        if below > 0 {
            let _ = write!(title, " ↓{below}");
        }
        let block = Block::bordered().title(title).border_style(if self.focus == Focus::Running {
            Style::new().cyan()
        } else {
            Style::new()
        });
        let inner = block.inner(area);
        f.render_widget(block, area);
        let (me, now) = (crate::holder(), now_ms());
        for (k, (i, section)) in rows.into_iter().skip(first).take(h).enumerate() {
            let row =
                Rect::new(inner.x, inner.y + u16::try_from(k).unwrap_or(u16::MAX), inner.width, 1);
            let Some(i) = i else {
                f.render_widget(Line::from(section).dim().italic(), row);
                continue;
            };
            let p = &self.running[i].1;
            let mut spans = vec![
                Span::raw(format!(
                    "{} {} ",
                    if sel == Some(i) { "›" } else { " " },
                    text(&p["target"])
                )),
                badge(p),
            ];
            if let Some(s) = progress_text(&p["progress"], inner.width < 40) {
                spans.push(format!(" {s}").dim());
            }
            if p["kind"] == "exec" {
                spans.push(" (exec)".dim());
            }
            if text(&p["holder"]) != me {
                spans.push(format!(" {}", who(text(&p["holder"]), p["agent"].as_str())).dim());
            }
            if section.starts_with("other") {
                spans.push(
                    format!(
                        " · {}",
                        Path::new(text(&p["dir"]))
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                    )
                    .dim(),
                );
            }
            spans.push(
                format!(" {}", ago(now.saturating_sub(p["since"].as_u64().unwrap_or(now)))).dim(),
            );
            let line = Line::from(spans);
            f.render_widget(if sel == Some(i) { line.reversed() } else { line }, row);
            self.hits.push((row, Act::Live(i)));
        }
    }

    /// The tab strip over the block's top border, then the open tab inside it.
    pub(super) fn draw_tabs(&mut self, f: &mut Frame<'_>, area: Rect) {
        let focused = self.focus == self.tab;
        let block = Block::bordered().border_style(if focused {
            Style::new().cyan()
        } else {
            Style::new()
        });
        let inner = block.inner(area);
        f.render_widget(block, area);
        let line = Rect {
            x: area.x + 1,
            height: 1,
            width: area.width.saturating_sub(2),
            ..area
        };
        let failed = self
            .results
            .values()
            .flat_map(|(_, v)| v["tests"].as_array().into_iter().flatten())
            .filter(|t| t["status"] == "failed")
            .count();
        let total = |k: &str| self.problems["totals"][k].as_u64().unwrap_or_default();
        let (errors, warnings) = (total("error"), total("warning"));
        let added = self.problems["new_totals"].as_object();
        let new_else_all = |k: &str| {
            added.map_or_else(|| total(k), |t| t.get(k).and_then(Value::as_u64).unwrap_or_default())
        };
        let new = added.map_or(0, |_| new_else_all("error") + new_else_all("warning"));
        let chips = |counts: bool, short: bool| -> Vec<(Span<'static>, Option<Act>)> {
            let n = |t| match t {
                Focus::Dibs if self.leases() > 0 => (format!(" {}", self.leases()), Style::new()),
                Focus::Tests if failed > 0 => (format!(" ✗{failed}"), level_style(Level::Error)),
                Focus::Problems => (
                    [(errors, "✗"), (warnings, "⚠")]
                        .iter()
                        .filter(|(c, _)| *c > 0)
                        .map(|(c, g)| format!(" {g}{c}"))
                        .chain((new > 0).then(|| format!(" (+{new})")))
                        .collect(),
                    if new_else_all("error") > 0 {
                        level_style(Level::Error)
                    } else if new_else_all("warning") > 0 {
                        level_style(Level::Warn)
                    } else {
                        Style::new()
                    },
                ),
                _ => (String::new(), Style::new()),
            };
            TABS.iter()
                .map(|&(t, label, s)| {
                    let (count, style) = n(t);
                    let (span, act) = chip(
                        &format!(
                            "{}{}",
                            if short { s } else { label },
                            if counts { count.as_str() } else { "" }
                        ),
                        t == self.tab,
                        Act::Tab(t),
                    );
                    (span.patch_style(style), act)
                })
                .collect()
        };
        // Counts go first, then the long labels, so every tab stays clickable.
        let width = |c: &[(Span<'_>, Option<Act>)]| c.iter().map(|(s, _)| s.width()).sum::<usize>();
        let tiers = [(true, false), (false, false), (true, true)];
        let (counts, short) = tiers
            .into_iter()
            .find(|&(c, s)| width(&chips(c, s)) <= usize::from(line.width))
            .unwrap_or((false, true));
        let chips = chips(counts, short);
        self.strip(f, line, chips);
        match self.tab {
            Focus::History => self.draw_history(f, inner),
            Focus::Dibs => self.draw_leases(f, inner),
            Focus::Tests => self.draw_tests(f, inner),
            Focus::Problems => self.draw_problems(f, inner),
            _ => self.draw_targets(f, inner),
        }
    }

    /// This worktree's targets; the window follows the selection.
    fn draw_targets(&mut self, f: &mut Frame<'_>, inner: Rect) {
        let h = usize::from(inner.height);
        let first = (self.sel + 1).saturating_sub(h);
        for i in (first..self.items.len()).take(h) {
            let row = Rect::new(
                inner.x,
                inner.y + u16::try_from(i - first).unwrap_or(u16::MAX),
                inner.width,
                1,
            );
            let it = &self.items[i];
            let mut spans = vec![Span::raw(format!(
                "{} {}",
                if i == self.sel { "›" } else { " " },
                it.name
            ))];
            if self.only_builds(it) {
                spans.push(" build".dim());
            }
            if let Some(p) = self.proc_of(it) {
                spans.push(" ".into());
                spans.push(badge(p));
                if let Some(s) = progress_text(&p["progress"], inner.width < 40) {
                    spans.push(format!(" {s}").dim());
                }
            }
            let line = Line::from(spans);
            f.render_widget(
                if i == self.sel && self.run.is_none() {
                    line.reversed()
                } else {
                    line
                },
                row,
            );
            self.hits.push((row, Act::Select(i)));
        }
    }

    /// Every ended run, newest first; another worktree's dimmed, with its name.
    fn draw_history(&mut self, f: &mut Frame<'_>, inner: Rect) {
        if self.runs.is_empty() {
            f.render_widget(
                Line::from(" no ended runs").dim(),
                Rect { height: 1.min(inner.height), ..inner },
            );
            return;
        }
        let h = usize::from(inner.height);
        let at = self.run_row();
        // The window follows the pinned run.
        let first = at.map_or(0, |a| (a + 1).saturating_sub(h));
        let now = now_ms();
        for (k, r) in self.runs.iter().enumerate().skip(first).take(h) {
            let dir = Path::new(text(&r["dir"]));
            let mut spans = vec![Span::raw(format!(
                "{} {} ",
                if at == Some(k) { "›" } else { " " },
                text(&r["target"])
            ))];
            spans.extend(run_badge(r, now));
            if r["scope"] == "some-tests" {
                spans.push(" (only)".dim());
            }
            let here = inside(&self.root, dir);
            if !here {
                spans.push(
                    format!(" · {}", dir.file_name().unwrap_or_default().to_string_lossy()).into(),
                );
            }
            let line = Line::from(spans);
            let line = if here { line } else { line.dim() };
            let row = Rect::new(
                inner.x,
                inner.y + u16::try_from(k - first).unwrap_or(u16::MAX),
                inner.width,
                1,
            );
            f.render_widget(if at == Some(k) { line.reversed() } else { line }, row);
            self.hits.push((row, Act::Past(k)));
        }
    }

    /// Leases, each selectable (one or two rows), then the dim queue; the window follows the
    /// selection.
    fn draw_leases(&mut self, f: &mut Frame<'_>, inner: Rect) {
        let now = now_ms();
        let holder = |v: &Value| who(text(&v["holder"]), v["agent"].as_str());
        let mut rows: Vec<(Line<'_>, Option<LeaseAt>)> = vec![];
        for (i, l) in self.status["leases"].as_array().into_iter().flatten().enumerate() {
            let age = ago(now.saturating_sub(l["acquired_at"].as_u64().unwrap_or(now)));
            let sim = if l["device"].is_object() {
                &l["device"]
            } else {
                &l["simulator"]
            };
            let what = match (sim["name"].as_str(), l["service"].is_object()) {
                _ if l["resource"] == "build" => {
                    format!("{} ", l["name"].as_str().unwrap_or("build slot"))
                }
                (Some(name), _) => format!("{name} "),
                (None, true) => format!("{} :{} ", text(&l["resource"]), l["port"]),
                (None, false) => format!(":{} ", l["port"]),
            };
            let line = Line::from(vec![what.bold(), Span::raw(holder(l)), format!(" {age}").dim()]);
            let id = l["id"].as_u64().map(|id| (i, id));
            rows.push((line, id));
            if sim.is_object() {
                let kind = format!("  {} · {}", text(&sim["device"]), text(&sim["runtime"]));
                rows.push((Line::from(kind).dim(), id));
            }
        }
        for w in self.status["queue"].as_array().into_iter().flatten() {
            let want = match (w["device"]["name"].as_str(), w["preferred"].as_u64()) {
                _ if w["resource"] == "build" => format!(
                    "a build slot{}",
                    w["name"].as_str().map_or(String::new(), |n| format!(" ({n})"))
                ),
                (Some(name), _) => name.to_owned(),
                (None, Some(p)) => format!(":{p}"),
                (None, None) => "any port".into(),
            };
            let process = w["process"].as_str().map_or(String::new(), |p| format!(" ({p})"));
            rows.push((
                Line::from(format!("… {}{process} waits for {want}", holder(w))).dim(),
                None,
            ));
        }
        if let Some(there) = remote_slots(&self.status["builds"]["remote"]) {
            rows.push((Line::from(format!("⇄ {there}")).dim(), None));
        }
        if rows.is_empty() {
            f.render_widget(
                Line::from(" no dibs").dim(),
                Rect { height: 1.min(inner.height), ..inner },
            );
            return;
        }
        self.dibs_sel = self.dibs_sel.min(self.leases().saturating_sub(1));
        let h = usize::from(inner.height);
        let at = rows
            .iter()
            .rposition(|(_, l)| l.is_some_and(|(i, _)| i == self.dibs_sel))
            .unwrap_or(0);
        let first = (at + 1).saturating_sub(h);
        let focused = self.focus == Focus::Dibs;
        for (k, (line, lease)) in rows.into_iter().enumerate().skip(first).take(h) {
            let row = Rect::new(
                inner.x,
                inner.y + u16::try_from(k - first).unwrap_or(u16::MAX),
                inner.width,
                1,
            );
            let on = focused && lease.is_some_and(|(i, _)| i == self.dibs_sel);
            f.render_widget(if on { line.reversed() } else { line }, row);
            if let Some((_, id)) = lease {
                self.hits.push((row, Act::Lease(id)));
            }
        }
    }
}

/// The first of `h` rows to show so row `at` is in view, scrolling no further than it needs;
/// `header[i]` marks section headers. Back one row when that row is a header and `at` still fits,
/// so a section's first item keeps its header.
const fn window(header: &[bool], at: usize, h: usize) -> usize {
    let first = (at + 1).saturating_sub(h);
    if first > 0 && header[first - 1] && at + 1 < first + h {
        first - 1
    } else {
        first
    }
}

/// Whether row `i` of rows in sections `secs` starts a section with a header: each non-empty one,
/// except `yours` when it is all there is.
pub(super) fn heads(secs: &[&str], i: usize) -> bool {
    let first = i == 0 || secs[i - 1] != secs[i];
    first && secs.iter().any(|s| *s != "yours")
}

/// A history row's outcome and when it ended, then (dim) how long it ran: `✓ 4m ago`, `✗ 65 2h
/// ago`, `⏱ 1h ago` timed out, `■ 3m ago` stopped; ` · 1m12s`. Last, so a narrow row cuts the
/// duration first.
fn run_badge(r: &Value, now: u64) -> [Span<'static>; 2] {
    let end = r["ended_at"].as_u64().unwrap_or(now);
    let when = format!("{} ago", ago(now.saturating_sub(end)));
    let outcome = match (text(&r["state"]), r["code"].as_i64(), r["signal"].as_i64()) {
        ("exited", ..) => format!("✓ {when}").green(),
        ("timed-out", ..) => format!("⏱ {when}").red(),
        ("stopped", ..) => format!("■ {when}").dim(),
        (_, Some(c), _) => format!("✗ {c} {when}").red(),
        (_, None, Some(s)) => format!("✗ sig {s} {when}").red(),
        (state, None, None) => format!("✗ {state} {when}").red(),
    };
    [
        outcome,
        format!(" · {}", ago(end.saturating_sub(r["since"].as_u64().unwrap_or(end)))).dim(),
    ]
}

/// The `[remote]`'s slots from `builds.remote`, e.g. `macmini: 1 of 2 slots free`, or why it takes
/// no work; None without a `[remote]`.
pub(super) fn remote_slots(r: &Value) -> Option<String> {
    let host = r["host"].as_str()?;
    if let Some(e) = r["error"].as_str() {
        return Some(format!("{host}: {e}"));
    }
    let n = |k: &str| r[k].as_u64().unwrap_or_default();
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

pub(super) fn badge(p: &Value) -> Span<'static> {
    let state = text(&p["state"]);
    let code = match (p["code"].as_i64(), p["signal"].as_i64()) {
        (Some(c), _) => format!("({c})"),
        (None, Some(s)) => format!("(sig {s})"),
        (None, None) => String::new(),
    };
    let port = p["port"].as_u64().map_or(String::new(), |n| format!(" :{n}"));
    let sim = p["simulator"]["name"]
        .as_str()
        .or_else(|| p["device"]["name"].as_str())
        .map_or(String::new(), |n| format!(" {n}"));
    let lock = if p["blocked"] == true {
        " · waiting for a lock"
    } else {
        ""
    };
    let on = match (p["remote"]["name"].as_str(), p["remote"]["id"].is_null()) {
        (Some(h), true) => format!(" → {h}"),
        (Some(h), false) => format!(" @{h}"),
        (None, _) => String::new(),
    };
    let s = format!("[{state}{code}{port}{sim}{on}{lock}]");
    match state {
        "running" => s.green(),
        "building" | "queued" => s.yellow(),
        "crashed" | "timed-out" => s.red(),
        _ => s.dim(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
    fn a_history_row_says_when_a_run_ended_and_how_long_it_took() {
        let min = 60_000;
        let text = |r: Value| {
            run_badge(&r, 10 * min)
                .iter()
                .map(|s| s.content.to_string())
                .collect::<String>()
        };
        assert_eq!(
            text(json!({"state": "exited", "since": 4 * min, "ended_at": 6 * min})),
            "✓ 4m ago · 2m"
        );
        assert_eq!(
            text(json!({"state": "crashed", "code": 65, "since": 0, "ended_at": 9 * min + 48_000})),
            "✗ 65 12s ago · 9m"
        );
        assert_eq!(
            run_badge(&json!({"state": "exited", "since": 0, "ended_at": 0}), 0)[0].style.fg,
            Some(Color::Green)
        );
        let stopped = run_badge(
            &json!({"state": "stopped", "signal": 15, "since": 4 * min, "ended_at": 7 * min}),
            10 * min,
        );
        assert_eq!(
            (stopped[0].content.as_ref(), stopped[0].style.fg),
            ("■ 3m ago", None),
            "not a red sig 15"
        );
        assert!(stopped[0].style.add_modifier.contains(Modifier::DIM));
    }
}

use super::fmt::{SEP, elide, text, wrap};
use super::sidebar::last_run;
use super::{Act, App, Input, Item};
use crate::daemon::{At as _, now_ms};
use ratatui_core::layout::Rect;
use ratatui_core::style::{Style, Stylize as _};
use ratatui_core::terminal::Frame;
use ratatui_core::text::{Line, Span};
use ratatui_crossterm::crossterm::event::KeyCode;
use ratatui_widgets::block::Block;
use ratatui_widgets::clear::Clear;
use ratatui_widgets::paragraph::Paragraph;
use serde_json::Value;

impl App {
    /// The open target, runtime or device list, as a popup under its field that ends above
    /// `bottom_y`. Drawn last: the full-frame Cancel hit it pushes, then its rows, win every click
    /// while it's open.
    pub(super) fn draw_list(&mut self, frame: &mut Frame<'_>, bottom_y: u16) {
        if !self.list_open() {
            return;
        }
        let targets = matches!(self.input, Some(Input::Targets { .. }));
        if !targets && self.sim_choice().is_none() {
            self.input = None;
            return;
        }
        let anchor = self
            .hits
            .iter()
            .find(|(_, act)| {
                matches!(act, Act::Edit(input) if self.input.as_ref() == Some(input))
                    || targets && matches!(act, Act::Pin(_) | Act::Targets)
            })
            .map(|(rect, _)| *rect);
        let (labels, now) = self.list();
        let n = labels.len();
        self.pick = self.pick.min(n.saturating_sub(1));
        let pick = self.highlighted();
        let title = match &self.input {
            Some(Input::Targets { search, .. }) => Line::from(vec![
                format!(" {search}").reset(),
                "\u{258f}".blue(),
                format!(" {n} of {} ", self.items.len()).reset().dim(),
            ]),
            Some(Input::Device) => Line::from(format!(
                " {}\u{258f} {}/{n} ",
                self.device,
                if n == 0 { 0 } else { self.pick.saturating_add(1) }
            )),
            Some(Input::Filter | Input::Search | Input::Runtime | Input::Meta | Input::Help)
            | None => Line::default(),
        };
        let screen = frame.area();
        let inner_w = labels
            .iter()
            .map(|line| line.chars().count().saturating_add(4))
            .max()
            .unwrap_or(0)
            .max(title.width())
            .max(if targets { 58 } else { 10 });
        let w = u16::try_from(inner_w).unwrap_or(u16::MAX).saturating_add(2).min(screen.width);
        // No anchor: the pane is too short to draw the selector line at all.
        let at = anchor.unwrap_or_else(|| Rect { y: bottom_y, ..Rect::default() });
        let left = at.x.min(screen.right().saturating_sub(w));
        let top = at.y.saturating_add(1);
        let room = bottom_y.saturating_sub(top);
        if room < 3 {
            self.input = None;
            self.msg = "pane too short for the list".into();
            return;
        }
        let none = if targets && self.items.is_empty() {
            format!(" {}", self.no_targets)
        } else {
            " no match".to_owned()
        };
        let empty = wrap(Line::from(none), usize::from(w.saturating_sub(2)));
        let height = u16::try_from(if n == 0 { empty.len() } else { n })
            .unwrap_or(u16::MAX)
            .saturating_add(2)
            .min(room);
        let area = Rect::new(left, top, w, height);
        let shown = usize::from(height.saturating_sub(2));
        // The window follows the highlight, centred where possible, so the wheel needs no scroll
        // offset of its own.
        let start = pick
            .unwrap_or_default()
            .saturating_sub(shown.div_euclid(2))
            .min(n.saturating_sub(shown));
        frame.render_widget(Clear, area);
        let border = if targets { Style::new().blue() } else { Style::new() };
        let block = Block::bordered().border_style(border).title(title);
        let inner = block.inner(area);
        frame.render_widget(block, area);
        self.hits.push((screen, Act::Cancel));
        if n == 0 {
            frame.render_widget(Paragraph::new(empty).dim(), inner);
        }
        for (row_index, (i, name)) in labels.iter().enumerate().skip(start).take(shown).enumerate()
        {
            let row_y = inner.y.saturating_add(u16::try_from(row_index).unwrap_or(u16::MAX));
            let row = Rect::new(inner.x, row_y, inner.width, 1);
            let dot = if now == Some(i) { "\u{2022}" } else { " " };
            let target = match &self.input {
                Some(Input::Targets { rows, .. }) => rows.get(i).cloned(),
                _ => None,
            };
            let mut line = match &target {
                Some((it, last)) => self.target_line(it, last, dot, usize::from(inner.width)),
                None => Line::from(format!(" {dot} {name:<w$}", w = usize::from(inner.width))),
            };
            if self.physical_row(i).is_some_and(|device| device["state"] == "unavailable") {
                line = line.dim();
            }
            frame.render_widget(if Some(i) == pick { line.reversed() } else { line }, row);
            self.hits.push((row, Act::Pick(i)));
            if let Some((it, _)) = target {
                self.hits.push((Rect { width: row.width.min(2), ..row }, Act::Pin(it)));
            }
        }
    }

    /// The target list's row for `it`, `width` wide: its star, `dot` (the target on show), name and
    /// `last` run.
    fn target_line(
        &self,
        it: &Item,
        last: &Value,
        dot: &'static str,
        width: usize,
    ) -> Line<'static> {
        let star = if self.pins.contains(it) {
            "\u{2605}".yellow()
        } else {
            "\u{2606}".dim()
        };
        let run = last_run(last, self.only_builds(it), now_ms());
        let cells = "* \u{2022}   ".chars().count();
        let room = width.saturating_sub(run.width()).saturating_sub(cells);
        let name = elide(&it.name, room);
        let pad = room.saturating_sub(Span::raw(&name).width()).saturating_add(1);
        Line::from(vec![
            star,
            " ".into(),
            dot.blue(),
            format!(" {name}{}", " ".repeat(pad)).into(),
            run,
            " ".into(),
        ])
    }

    /// Opens the target list, the target on show highlighted.
    pub(super) fn open_targets(&mut self) {
        self.input = Some(Input::Targets {
            search: String::new(),
            rows: vec![],
            pick: None,
        });
        self.find_targets();
        self.highlight(self.list().1.unwrap_or(0));
    }

    /// The open list's highlighted row.
    pub(super) const fn highlighted(&self) -> Option<usize> {
        if let Some(Input::Targets { pick, .. }) = &self.input {
            *pick
        } else {
            Some(self.pick)
        }
    }

    /// Highlights `row` of the open list.
    pub(super) const fn highlight(&mut self, row: usize) {
        if let Some(Input::Targets { pick, .. }) = &mut self.input {
            *pick = Some(row);
        } else {
            self.pick = row;
        }
    }

    /// The open target list's rows: the targets whose name contains the search, in `items`' order,
    /// each with its latest run, live or ended. The highlight stays on its target, and goes when
    /// that is gone.
    pub(super) fn find_targets(&mut self) {
        let Some(Input::Targets { search, rows, pick }) = &self.input else {
            return;
        };
        let needle = search.to_lowercase();
        let found: Vec<(Item, Value)> = self
            .items
            .iter()
            .filter(|it| it.name.to_lowercase().contains(&needle))
            .map(|it| {
                let ended = || {
                    self.runs.iter().find(|run| {
                        text(&run["target"]) == it.name
                            && text(&run["dir"]) == it.dir.to_string_lossy()
                    })
                };
                (it.clone(), self.proc_of(it).or_else(ended).cloned().unwrap_or_default())
            })
            .collect();
        let kept = if rows.is_empty() {
            *pick
        } else {
            pick.and_then(|row| rows.get(row))
                .and_then(|(it, _)| found.iter().position(|(row, _)| row == it))
        };
        self.input = Some(Input::Targets {
            search: search.clone(),
            rows: found,
            pick: kept,
        });
    }

    /// The text typed into the open list, when it has one.
    const fn typed(&mut self) -> Option<&mut String> {
        match &mut self.input {
            Some(Input::Targets { search, .. }) => Some(search),
            Some(Input::Device) => Some(&mut self.device),
            Some(Input::Filter | Input::Search | Input::Runtime | Input::Meta | Input::Help)
            | None => None,
        }
    }

    /// `key` while the target, runtime or device list is open.
    pub(super) fn key_list(&mut self, code: KeyCode) {
        let typing = self.typed().is_some();
        let last = self.list().0.len().saturating_sub(1);
        let at = self.highlighted();
        match code {
            KeyCode::Down | KeyCode::Tab => {
                let below = at.filter(|row| *row < last);
                self.highlight(below.map_or(0, |row| row.saturating_add(1)));
            }
            KeyCode::Up | KeyCode::BackTab => {
                let above = at.and_then(|row| row.checked_sub(1));
                self.highlight(above.unwrap_or(last));
            }
            KeyCode::Char('j') if !typing => {
                self.highlight(at.map_or(0, |row| row.saturating_add(1)).min(last));
            }
            KeyCode::Char('k') if !typing => {
                self.highlight(at.unwrap_or_default().saturating_sub(1));
            }
            // ponytail: pages by the log pane's height, which the list's height tracks; store the
            // list height if they drift
            KeyCode::PageDown => {
                let page = self.page.max(1);
                self.highlight(at.map_or(0, |row| row.saturating_add(page)).min(last));
            }
            KeyCode::PageUp => {
                self.highlight(at.unwrap_or_default().saturating_sub(self.page.max(1)));
            }
            KeyCode::Char(_) | KeyCode::Backspace if typing => {
                if let Some(typed) = self.typed() {
                    if let KeyCode::Char(ch) = code {
                        typed.push(ch);
                    } else {
                        _ = typed.pop();
                    }
                }
                self.find_targets();
                self.highlight(0);
            }
            KeyCode::Enter => {
                if let Some(row) = at.or_else(|| self.list().0.is_empty().then_some(0)) {
                    self.act(Act::Pick(row));
                } else {
                    self.msg = "the highlighted target is gone: move to another first".into();
                }
            }
            KeyCode::Esc => self.input = None,
            KeyCode::Backspace
            | KeyCode::Left
            | KeyCode::Right
            | KeyCode::Home
            | KeyCode::End
            | KeyCode::Delete
            | KeyCode::Insert
            | KeyCode::F(_)
            | KeyCode::Char(_)
            | KeyCode::Null
            | KeyCode::CapsLock
            | KeyCode::ScrollLock
            | KeyCode::NumLock
            | KeyCode::PrintScreen
            | KeyCode::Pause
            | KeyCode::Menu
            | KeyCode::KeypadBegin
            | KeyCode::Media(_)
            | KeyCode::Modifier(_) => {}
        }
    }

    /// Devices of the chosen runtime whose name contains the typed text, in simctl's order.
    pub(super) fn matches(&self) -> Vec<Value> {
        let Some((_, cur)) = self.sim_choice() else {
            return vec![];
        };
        let needle = self.device.to_lowercase();
        let devices = self
            .runtime(cur.at("runtime"))
            .and_then(|runtime| runtime["devices"].as_array())
            .cloned()
            .unwrap_or_default();
        devices
            .into_iter()
            .filter(|device| text(&device["name"]).to_lowercase().contains(&needle))
            .collect()
    }

    /// The open list's row labels, and the row holding the current value.
    pub(super) fn list(&self) -> (Vec<String>, Option<usize>) {
        if let Some(Input::Targets { rows, .. }) = &self.input {
            let shown = self.current();
            return (
                rows.iter().map(|(it, _)| it.name.clone()).collect(),
                rows.iter().position(|(it, _)| Some(it) == shown.as_ref()),
            );
        }
        let Some((_, cur)) = self.sim_choice() else {
            return (vec![], None);
        };
        let row = |device: &Value| (text(&device["name"]).to_owned(), device["id"].clone());
        let ((labels, ids), now): ((Vec<_>, Vec<_>), _) = match self.input {
            Some(Input::Runtime) => {
                let mut rows: (Vec<_>, Vec<_>) = self.runtimes.iter().flatten().map(row).unzip();
                for device in &self.physical {
                    rows.0.push(format!(
                        "{}{SEP}{}{SEP}{}",
                        text(&device["name"]),
                        text(&device["os"]),
                        text(&device["state"])
                    ));
                    rows.1.push(device["udid"].clone());
                }
                (
                    rows,
                    if cur.at("physical").is_object() {
                        cur.at("physical").at("udid")
                    } else {
                        cur.at("runtime")
                    },
                )
            }
            Some(Input::Device) => (self.matches().iter().map(row).unzip(), cur.at("device")),
            _ => return (vec![], None),
        };
        let at = ids.iter().position(|id| id == now);
        (labels, at)
    }

    pub(super) const fn list_open(&self) -> bool {
        matches!(self.input, Some(Input::Targets { .. } | Input::Runtime | Input::Device))
    }
}

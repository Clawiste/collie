use super::fmt::{SEP, text};
use super::{Act, App, Input};
use crate::daemon::At as _;
use ratatui_core::layout::Rect;
use ratatui_core::style::Stylize as _;
use ratatui_core::terminal::Frame;
use ratatui_core::text::Line;
use ratatui_crossterm::crossterm::event::KeyCode;
use ratatui_widgets::block::Block;
use ratatui_widgets::clear::Clear;
use serde_json::Value;

impl App {
    /// The open runtime or device list, as a popup under its field that ends above `bottom_y`.
    /// Drawn last: the full-frame Cancel hit it pushes, then its rows, win every click while it's
    /// open.
    pub(super) fn draw_list(&mut self, frame: &mut Frame<'_>, bottom_y: u16) {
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
            .find(|(_, act)| matches!(act, Act::Edit(i) if *i == input))
            .map(|(rect, _)| *rect);
        let (labels, now) = self.list();
        let n = labels.len();
        self.pick = self.pick.min(n.saturating_sub(1));
        let title = match input {
            Input::Device => {
                format!(
                    " {}\u{258f} {}/{n} ",
                    self.device,
                    if n == 0 { 0 } else { self.pick.saturating_add(1) }
                )
            }
            Input::Filter | Input::Search | Input::Runtime | Input::Meta | Input::Help => {
                String::new()
            }
        };
        let screen = frame.area();
        let inner_w = labels
            .iter()
            .map(|line| line.chars().count().saturating_add(4))
            .max()
            .unwrap_or(0)
            .max(title.chars().count())
            .max(10);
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
        let height = u16::try_from(n.max(1)).unwrap_or(u16::MAX).saturating_add(2).min(room);
        let area = Rect::new(left, top, w, height);
        let shown = usize::from(height.saturating_sub(2));
        // The window follows the highlight, centred where possible, so the wheel needs no scroll
        // offset of its own.
        let start = self.pick.saturating_sub(shown.div_euclid(2)).min(n.saturating_sub(shown));
        frame.render_widget(Clear, area);
        let block = Block::bordered().title(title);
        let inner = block.inner(area);
        frame.render_widget(block, area);
        self.hits.push((screen, Act::Cancel));
        if n == 0 {
            frame.render_widget(Line::from(" no match").dim(), Rect { height: 1, ..inner });
        }
        for (row_index, (i, name)) in labels.iter().enumerate().skip(start).take(shown).enumerate()
        {
            let row_y = inner.y.saturating_add(u16::try_from(row_index).unwrap_or(u16::MAX));
            let row = Rect::new(inner.x, row_y, inner.width, 1);
            let label = format!(
                " {} {name:<width$}",
                if now == Some(i) { "\u{2022}" } else { " " },
                width = usize::from(inner.width)
            );
            let mut line = Line::from(label);
            if self.physical_row(i).is_some_and(|device| device["state"] == "unavailable") {
                line = line.dim();
            }
            frame.render_widget(if i == self.pick { line.reversed() } else { line }, row);
            self.hits.push((row, Act::Pick(i)));
        }
    }

    /// `key` while the runtime or device list is open.
    pub(super) fn key_list(&mut self, code: KeyCode) {
        let device = self.input == Some(Input::Device);
        let last = self.list().0.len().saturating_sub(1);
        match code {
            KeyCode::Down | KeyCode::Tab => {
                self.pick = if self.pick >= last {
                    0
                } else {
                    self.pick.saturating_add(1)
                }
            }
            KeyCode::Up | KeyCode::BackTab => {
                self.pick = if self.pick == 0 {
                    last
                } else {
                    self.pick.saturating_sub(1)
                }
            }
            KeyCode::Char('j') if !device => self.pick = self.pick.saturating_add(1).min(last),
            KeyCode::Char('k') if !device => self.pick = self.pick.saturating_sub(1),
            // ponytail: pages by the log pane's height, which the list's height tracks; store the
            // list height if they drift
            KeyCode::PageDown => self.pick = self.pick.saturating_add(self.page.max(1)).min(last),
            KeyCode::PageUp => self.pick = self.pick.saturating_sub(self.page.max(1)),
            KeyCode::Char(ch) if device => {
                self.device.push(ch);
                self.pick = 0;
            }
            KeyCode::Backspace if device => {
                _ = self.device.pop();
                self.pick = 0;
            }
            KeyCode::Enter => self.act(Act::Pick(self.pick)),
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
        matches!(self.input, Some(Input::Runtime | Input::Device))
    }
}

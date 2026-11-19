use super::fmt::{clock, level_style, line_text, text_form, wrap};
use super::{Act, App, Col, Expanded, Focus, Input};
use crate::eco::{Level, Source};
use crate::logs::{Filter, Record};
use ratatui_core::layout::Rect;
use ratatui_core::style::{Style, Stylize as _};
use ratatui_core::terminal::Frame;
use ratatui_core::text::{Line, Span};
use ratatui_widgets::block::Block;
use ratatui_widgets::clear::Clear;
use serde_json::json;

impl App {
    /// The log pane's width inside its border, as `draw_logs` last laid it out.
    pub(super) fn logs_width(&self) -> usize {
        usize::from(self.logs_area.width.saturating_sub(2))
    }

    pub(super) fn keeps(&self, record: &Record, text_filter: &Filter, needle: &str) -> bool {
        text_filter.keep(record)
            && self.level.is_none_or(|level| record.level >= level)
            && self.source.is_none_or(|source| record.source == source)
            && record.line.to_lowercase().contains(needle)
    }

    /// The stream as display rows, each tagged with the view entry it came from.
    pub(super) fn rows(&self, width: usize) -> Vec<(Line<'static>, usize)> {
        let (filter, needle) = self.parsed_filter();
        let mut rows = vec![];
        for (i, entry) in self.view.iter().enumerate() {
            match entry {
                None => rows.push((Line::from("\u{2500}".repeat(width)).cyan(), i)),
                Some(record) if self.keeps(record, &filter, &needle) => {
                    rows.extend(
                        self.record_rows(i, record, width).into_iter().map(|line| (line, i)),
                    );
                }
                Some(_) => {}
            }
        }
        rows
    }

    /// One record's rows, wrapped to `width`. Multi-line records (compiler errors) collapse to
    /// their first line unless expanded.
    pub(super) fn record_rows(
        &self,
        i: usize,
        record: &Record,
        width: usize,
    ) -> Vec<Line<'static>> {
        let style = level_style(record.level);
        let line = text_form(&record.line);
        let mut lines = line.lines();
        let first = lines.next().unwrap_or_default().to_owned();
        let rest: Vec<String> = lines.map(String::from).collect();
        let open = match &self.expanded {
            Expanded::Rows(rows) => rows.contains(&i),
            Expanded::All => true,
        };
        let mut out = if rest.is_empty() {
            vec![Line::styled(first, style)]
        } else if open {
            let mut expanded = vec![Line::from(vec![
                Span::styled(first, style),
                " \u{25be}".dim(),
            ])];
            expanded.extend(rest.into_iter().map(|more| Line::styled(more, style)));
            expanded
        } else {
            vec![Line::from(vec![
                Span::styled(first, style),
                format!(" \u{25b8} +{} lines", rest.len()).dim(),
            ])]
        };
        for out_line in &mut out {
            if self.is_hit(out_line) {
                *out_line = out_line.clone().reversed();
            }
        }
        let mut rows: Vec<Line<'static>> =
            out.into_iter().flat_map(|out_line| wrap(out_line, width)).collect();
        rows.extend(self.meta_line(record));
        rows
    }

    /// The enabled metadata columns for `record` as one dim line to go under it (`  10:35:28.001 ·
    /// E · err · pid 4123`); None with none enabled.
    fn meta_line(&self, record: &Record) -> Option<Line<'static>> {
        let shown = Col::ALL.into_iter().filter(|col| self.meta.shown.contains(col));
        let cols: Vec<Span<'static>> = shown
            .map(|col| match col {
                Col::Time => clock(record.ts, self.utc_offset).into(),
                Col::Level => {
                    let (tag, style) = match record.level {
                        Level::Error => ("E", Style::new().red().bold()),
                        Level::Warn => ("W", Style::new().yellow().bold()),
                        Level::Info => ("I", Style::new().blue()),
                        Level::Debug => ("D", Style::new().dark_gray()),
                    };
                    Span::styled(tag, style)
                }
                Col::Source => match record.source {
                    Source::Build => "build",
                    Source::Stdout => "out",
                    Source::Stderr => "err",
                }
                .into(),
                Col::Pid => {
                    format!("pid {}", self.pid.map_or_else(|| "-".into(), |pid| pid.to_string()))
                        .into()
                }
            })
            .collect();
        if cols.is_empty() {
            return None;
        }
        let mut spans = vec![Span::raw("  ")];
        for (index, cell) in cols.into_iter().enumerate() {
            if index > 0 {
                spans.push(" \u{b7} ".into());
            }
            spans.push(cell);
        }
        Some(Line::from(spans).dim())
    }

    /// `level=warn source=build some text`: level/source tokens, the rest a case-insensitive
    /// substring.
    pub(super) fn parsed_filter(&self) -> (Filter, String) {
        let (mut filter, mut words) = (Filter::default(), vec![]);
        for tok in self.filter.split_whitespace() {
            match tok.split_once('=') {
                Some(("level", value)) => filter.level = serde_json::from_value(json!(value)).ok(),
                Some(("source", value)) => {
                    filter.source = serde_json::from_value(json!(value)).ok();
                }
                _ => words.push(tok),
            }
        }
        (filter, words.join(" ").to_lowercase())
    }

    pub(super) fn draw_logs(&mut self, frame: &mut Frame<'_>, area: Rect) {
        let mut title = self.current().map_or_else(|| "logs".into(), |i| i.name);
        let focused = self.focus == Focus::Logs;
        let block = Block::bordered().border_style(if focused {
            Style::new().cyan()
        } else {
            Style::new()
        });
        let inner = block.inner(area);
        let rows = self.rows(usize::from(inner.width));
        self.page = usize::from(inner.height);
        self.scroll = self.scroll.min(rows.len().saturating_sub(self.page));
        // The cursor follows the window when g/G or paging move it.
        let shown = rows.len().min(self.scroll.saturating_add(self.page));
        self.cursor = self.cursor.clamp(self.scroll, shown.saturating_sub(1).max(self.scroll));
        if self.scroll > 0 {
            title = format!("{title} \u{2191}{} (G to follow)", self.scroll);
        }
        frame.render_widget(block.title(title), area);
        let end = rows.len().saturating_sub(self.scroll);
        let start = end.saturating_sub(self.page);
        let cur = rows
            .len()
            .checked_sub(self.cursor.saturating_add(1))
            .and_then(|j| rows.get(j))
            .map(|(_, i)| *i);
        for (row_index, (line, i)) in rows.get(start..end).unwrap_or_default().iter().enumerate() {
            let row_y = inner.y.saturating_add(u16::try_from(row_index).unwrap_or(u16::MAX));
            let row = Rect::new(inner.x, row_y, inner.width, 1);
            let from_bottom =
                rows.len().saturating_sub(1).saturating_sub(start.saturating_add(row_index));
            let styled = if focused && cur == Some(*i) {
                line.clone().on_dark_gray()
            } else {
                line.clone()
            };
            frame.render_widget(styled, row);
            self.hits.push((row, Act::Cursor(from_bottom)));
            if self
                .view
                .get(*i)
                .and_then(Option::as_ref)
                .is_some_and(|record| record.line.contains('\n'))
            {
                self.hits.push((row, Act::Toggle(*i)));
            }
        }
    }

    /// The metadata toggles, as a popup under the `meta` chip. Drawn last, like `draw_list`.
    pub(super) fn draw_meta(&mut self, frame: &mut Frame<'_>, bottom_y: u16) {
        if self.input != Some(Input::Meta) {
            return;
        }
        let Some(anchor) = self
            .hits
            .iter()
            .find(|(_, act)| matches!(act, Act::Edit(Input::Meta)))
            .map(|(rect, _)| *rect)
        else {
            self.input = None;
            return;
        };
        let screen = frame.area();
        let (w, height) = (
            16_u16.min(screen.width),
            u16::try_from(Col::ALL.len())
                .unwrap_or(u16::MAX)
                .saturating_add(2)
                .min(bottom_y.saturating_sub(anchor.y.saturating_add(1))),
        );
        if height < 3 {
            self.input = None;
            self.msg = "pane too short for the metadata list".into();
            return;
        }
        let x = anchor.x.min(screen.right().saturating_sub(w));
        let area = Rect::new(x, anchor.y.saturating_add(1), w, height);
        frame.render_widget(Clear, area);
        let block = Block::bordered().title(" metadata ");
        let inner = block.inner(area);
        frame.render_widget(block, area);
        self.hits.push((screen, Act::Cancel));
        for (i, col) in Col::ALL.into_iter().enumerate().take(usize::from(inner.height)) {
            let row_y = inner.y.saturating_add(u16::try_from(i).unwrap_or(u16::MAX));
            let row = Rect::new(inner.x, row_y, inner.width, 1);
            let line = Line::from(format!(
                " [{}] {:<width$}",
                if self.meta.shown.contains(&col) {
                    "\u{2713}"
                } else {
                    " "
                },
                col.label(),
                width = usize::from(inner.width)
            ));
            frame.render_widget(if i == self.pick { line.reversed() } else { line }, row);
            self.hits.push((row, Act::Meta(i)));
        }
    }

    /// Scrolls the least that brings the log cursor's record into view: its first row, and all of
    /// it when it fits.
    pub(super) fn show_cursor(&mut self) {
        let entries: Vec<usize> = self.rows(self.logs_width()).iter().map(|(_, i)| *i).collect();
        let Some(at) = entries.len().checked_sub(self.cursor.saturating_add(1)) else {
            return;
        };
        let (first, last) = record_span(&entries, at);
        let top = entries.len().saturating_sub(1);
        self.scroll = reveal(
            self.scroll,
            self.page.max(1),
            top.saturating_sub(first),
            top.saturating_sub(last),
        );
    }

    /// Moves the log cursor to the next (`down`) or previous record. It rests on the record's last
    /// row, so the newest record is row 0 and keeps following new output.
    pub(super) fn step_record(&mut self, down: bool) {
        let entries: Vec<usize> = self.rows(self.logs_width()).iter().map(|(_, i)| *i).collect();
        let Some(at) = entries.len().checked_sub(self.cursor.saturating_add(1)) else {
            return;
        };
        let (first, last) = record_span(&entries, at);
        let next = last.saturating_add(1);
        let to = match down {
            true if next < entries.len() => record_span(&entries, next).1,
            false if first > 0 => record_span(&entries, first.saturating_sub(1)).1,
            _ => last,
        };
        self.cursor = entries.len().saturating_sub(1).saturating_sub(to);
        self.show_cursor();
    }

    /// Moves the log cursor to its record's last row, as `step_record` leaves it.
    pub(super) fn park_cursor(&mut self) {
        let entries: Vec<usize> = self.rows(self.logs_width()).iter().map(|(_, i)| *i).collect();
        if let Some(at) = entries.len().checked_sub(self.cursor.saturating_add(1)) {
            self.cursor =
                entries.len().saturating_sub(1).saturating_sub(record_span(&entries, at).1);
        }
    }

    /// Expands or collapses the record under the log cursor, keeping the cursor on it.
    pub(super) fn toggle_at_cursor(&mut self) {
        let rows = self.rows(self.logs_width());
        let Some(&(_, i)) =
            rows.len().checked_sub(self.cursor.saturating_add(1)).and_then(|j| rows.get(j))
        else {
            return;
        };
        if !self
            .view
            .get(i)
            .and_then(Option::as_ref)
            .is_some_and(|record| record.line.contains('\n'))
        {
            return;
        }
        self.act(Act::Toggle(i));
        let toggled = self.rows(self.logs_width());
        if let Some(last) = toggled.iter().rposition(|(_, j)| *j == i) {
            self.cursor = toggled.len().saturating_sub(1).saturating_sub(last);
            self.show_cursor();
        }
    }

    pub(super) fn is_hit(&self, line: &Line<'_>) -> bool {
        !self.search.is_empty()
            && line_text(line).to_lowercase().contains(&self.search.to_lowercase())
    }

    /// Scrolls so the nearest row matching `pred` above (older) or below the current top row is at
    /// the top.
    pub(super) fn jump(
        &mut self,
        older: bool,
        pred: impl Fn(&Self, &(Line<'static>, usize)) -> bool,
    ) {
        let rows = self.rows(self.logs_width());
        let (len, page) = (rows.len(), self.page.max(1));
        let top = len
            .saturating_sub(self.scroll.min(len.saturating_sub(page)))
            .saturating_sub(page);
        let matches = |j: &usize| rows.get(*j).is_some_and(|row| pred(self, row));
        let found = if older {
            (0..top).rev().find(matches)
        } else {
            (top.saturating_add(1)..len).find(matches)
        };
        match found {
            Some(j) => self.scroll = len.saturating_sub(j.saturating_add(page)),
            None => self.msg = "no further match".into(),
        }
    }
}

/// The first and last of the log rows (top down) that show the same entry as row `at`; `entries`
/// holds each row's view entry, as `rows()` tags them.
pub(super) fn record_span(entries: &[usize], at: usize) -> (usize, usize) {
    let same = |index: &usize| entries.get(*index) == entries.get(at);
    let first = (0..=at).rev().take_while(same).last().unwrap_or(at);
    let last = (at..entries.len()).take_while(same).last().unwrap_or(at);
    (first, last)
}

/// The log scroll (rows from the bottom) that brings a record's first row into a window of `page`
/// rows, and the whole record when it fits, scrolling no further than it needs; `top` and `bottom`
/// are its first and last rows, from the bottom too.
pub(super) const fn reveal(scroll: usize, page: usize, top: usize, bottom: usize) -> usize {
    let fits = top.saturating_sub(bottom) < page;
    if top >= scroll.saturating_add(page) || (top < scroll && !fits) {
        top.saturating_add(1).saturating_sub(page)
    } else if bottom < scroll && fits {
        bottom
    } else {
        scroll
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::group;
    use crate::eco::Ecosystem;
    use crate::eco::Xcode;
    use crate::tui::Meta;
    use ratatui_core::style::Color;
    use std::collections::BTreeSet;
    use std::fs;
    use std::path::Path;
    use std::sync::mpsc;

    #[test]
    fn the_log_cursor_moves_and_shows_whole_records() {
        // Rows top down, by view entry: a (3 rows: wrapped, expanded, metadata), a mark (1), b (2).
        let entries = [0, 0, 0, 1, 2, 2];
        assert_eq!(record_span(&entries, 1), (0, 2));
        assert_eq!(record_span(&entries, 3), (3, 3), "a mark is an entry of its own");
        assert_eq!(record_span(&entries, 5), (4, 5));
        // From the bottom: a's rows are 5..=3, the mark 2, b 1..=0. A 2-row window.
        assert_eq!(reveal(0, 2, 2, 2), 1, "the mark, just above the window");
        assert_eq!(reveal(0, 3, 5, 3), 3, "a fits: all of it, at the bottom of the window");
        assert_eq!(reveal(0, 2, 5, 3), 4, "a doesn't fit: its first row on top");
        assert_eq!(reveal(4, 2, 5, 3), 4, "its first row already shows: no move");
        assert_eq!(reveal(4, 2, 1, 0), 0, "b, below the window");
        assert_eq!(reveal(0, 2, 1, 0), 0, "in view already");
    }

    #[test]
    fn metadata_goes_on_one_line_under_the_record() {
        let mut app = App::new(mpsc::channel().0, "/w".into());
        app.utc_offset = 0;
        app.meta = Meta {
            shown: [Col::Time, Col::Level, Col::Source].into(),
        };
        // 2026-10-29 09:35:27.012 UTC
        let record = Record {
            ts: 1_793_266_527_012,
            source: Source::Stderr,
            level: Level::Error,
            line: "abcdef".into(),
        };
        let rows = app.record_rows(0, &record, 4);
        assert_eq!(
            rows.iter().map(line_text).collect::<Vec<_>>(),
            ["abcd", "ef", "  09:35:27.012 \u{b7} E \u{b7} err"],
            "the text at full width"
        );
        assert_eq!(rows[2].spans[3].style.fg, Some(Color::Red), "the level keeps its colour");
        app.meta = Meta { shown: BTreeSet::new() };
        assert_eq!(app.record_rows(0, &record, 4).len(), 2, "no line without columns");
    }

    #[test]
    fn a_grouped_diagnostic_shows_as_its_header_until_opened() {
        let text = fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/swiftc-diagnostic.txt"),
        )
        .unwrap();
        let lines: Vec<&str> = text.lines().collect();
        let block = group(&lines, |head, line| Ecosystem::continues(&Xcode, head, line)).remove(0);
        let mut app = App::new(mpsc::channel().0, "/w".into());
        app.meta = Meta { shown: [Col::Level].into() };
        let record = Record {
            ts: 0,
            source: Source::Build,
            level: Level::Warn,
            line: block,
        };
        let rows: Vec<String> = app.record_rows(0, &record, 400).iter().map(line_text).collect();
        assert_eq!(
            rows.len(),
            2,
            "the header row, then the metadata under the whole record: {rows:#?}"
        );
        assert!(rows[0].ends_with("nonisolated autoclosure \u{25b8} +14 lines"), "{}", rows[0]);
        assert_eq!(rows[1].trim(), "W");
    }
}

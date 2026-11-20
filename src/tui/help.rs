use super::fmt::SEP;
use super::input::KEYS;
use super::{Act, App, Input};
use ratatui_core::layout::Rect;
use ratatui_core::style::Stylize as _;
use ratatui_core::terminal::Frame;
use ratatui_core::text::{Line, Span};
use ratatui_widgets::block::Block;
use ratatui_widgets::clear::Clear;
use std::mem;

impl App {
    /// The help screen: `KEYS` in as many columns as the pane's height needs and its width takes,
    /// centred above the bottom line at `bottom_y`, scrolled by `pick` rows when they don't fit.
    /// Drawn last, like `draw_list`: a click anywhere closes it.
    pub(super) fn draw_help(&mut self, frame: &mut Frame<'_>, bottom_y: u16) {
        if self.input != Some(Input::Help) {
            return;
        }
        if bottom_y < 4 {
            self.input = None;
            self.msg = "pane too short for the keys".into();
            return;
        }
        let screen = frame.area();
        let rows = usize::from(bottom_y.saturating_sub(2));
        let mut per_col = rows;
        let mut cols = help_columns(per_col);
        let col_w = cols.iter().flatten().map(Line::width).max().unwrap_or(0).saturating_add(3);
        let room = usize::from(screen.width)
            .saturating_sub(2)
            .checked_div(col_w)
            .unwrap_or_default()
            .max(1);
        while cols.len() > room {
            per_col = per_col.saturating_add(1);
            cols = help_columns(per_col);
        }
        let tallest = cols.iter().map(Vec::len).max().unwrap_or(0);
        self.pick = self.pick.min(tallest.saturating_sub(rows));
        let width = u16::try_from(cols.len().saturating_mul(col_w).saturating_add(2))
            .unwrap_or(u16::MAX)
            .min(screen.width);
        let height = u16::try_from(rows.min(tallest).saturating_add(2))
            .unwrap_or(u16::MAX)
            .min(bottom_y);
        let area = Rect::new(
            screen.width.saturating_sub(width).div_euclid(2),
            bottom_y.saturating_sub(height).div_euclid(2),
            width,
            height,
        );
        frame.render_widget(Clear, area);
        let title = if tallest > rows {
            format!(" keys{SEP}\u{2191}/\u{2193} for more ")
        } else {
            " keys ".to_owned()
        };
        let block = Block::bordered().title(title);
        let inner = block.inner(area);
        frame.render_widget(block, area);
        self.hits.push((screen, Act::Cancel));
        for (index, col) in cols.iter().enumerate() {
            let left = inner
                .x
                .saturating_add(u16::try_from(index.saturating_mul(col_w)).unwrap_or(u16::MAX));
            if left >= inner.right() {
                break;
            }
            let shown = col.iter().skip(self.pick).take(usize::from(inner.height));
            for (row, line) in shown.enumerate() {
                let top = inner.y.saturating_add(u16::try_from(row).unwrap_or(u16::MAX));
                let w = inner.right().saturating_sub(left);
                frame.render_widget(line.clone(), Rect::new(left, top, w, 1));
            }
        }
    }
}

/// `KEYS` as the help screen's columns of at most `rows` (2 or more) lines: a header where the
/// place changes, and atop a column that goes on with one, then each key, padded so the actions
/// line up. A header never ends a column.
fn help_columns(rows: usize) -> Vec<Vec<Line<'static>>> {
    let key_w = KEYS.iter().map(|(_, key, _)| Span::raw(*key).width()).max().unwrap_or(0);
    let (mut cols, mut col): (Vec<Vec<Line<'static>>>, Vec<Line<'static>>) = (vec![], vec![]);
    let mut place = "";
    for (at, key, what) in KEYS {
        if !col.is_empty()
            && col.len().saturating_add(usize::from(at != place)).saturating_add(1) > rows
        {
            cols.push(mem::take(&mut col));
        }
        if at != place || col.is_empty() {
            col.push(Line::from(at.bold()));
            place = at;
        }
        let pad = " ".repeat(key_w.saturating_sub(Span::raw(key).width()));
        col.push(Line::from(vec![format!(" {key}{pad}  ").cyan(), what.into()]));
    }
    cols.push(col);
    cols
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::fmt::line_text;
    use ratatui_core::backend::TestBackend;
    use ratatui_core::terminal::Terminal;
    use ratatui_crossterm::crossterm::event::{KeyCode, KeyModifiers, MouseEvent, MouseEventKind};
    use std::sync::mpsc;

    #[test]
    fn the_help_lists_every_key_under_its_place_once() {
        let cols = help_columns(usize::MAX);
        assert_eq!(cols.len(), 1);
        let lines: Vec<String> = cols[0].iter().map(line_text).collect();
        let headers: Vec<&str> =
            lines.iter().filter(|line| !line.starts_with(' ')).map(String::as_str).collect();
        let mut places: Vec<&str> = KEYS.iter().map(|(at, _, _)| *at).collect();
        places.dedup();
        assert_eq!(headers, places, "each place's keys sit together in `KEYS`");
        assert_eq!(lines.len(), KEYS.len() + places.len());
        assert!(lines.contains(&" q          quit".to_owned()), "{lines:?}");
    }

    #[test]
    fn every_help_column_starts_with_its_place() {
        for rows in [2, 3, 7, 20] {
            let cols: Vec<Vec<String>> = help_columns(rows)
                .iter()
                .map(|column| column.iter().map(line_text).collect())
                .collect();
            let keys = cols.iter().flatten().filter(|line| line.starts_with(' ')).count();
            assert_eq!(keys, KEYS.len(), "{rows} rows: every key once");
            for col in &cols {
                assert!(col.len() <= rows, "{rows} rows: {col:?}");
                assert!(!col[0].starts_with(' '), "{rows} rows: starts with a header: {col:?}");
                assert!(col.last().unwrap().starts_with(' '), "{rows} rows: ends with a key");
            }
        }
    }

    #[test]
    fn a_pane_too_short_for_any_key_closes_the_help_and_says_so() {
        let mut app = App::new(mpsc::channel().0, "/w".into());
        app.input = Some(Input::Help);
        let mut term = Terminal::new(TestBackend::new(80, 3)).unwrap();
        _ = term.draw(|frame| app.draw_help(frame, 2)).unwrap();
        assert!(app.input.is_none());
        assert_eq!(app.msg, "pane too short for the keys");
    }

    #[test]
    fn the_wheel_scrolls_the_help() {
        let mut app = App::new(mpsc::channel().0, "/w".into());
        app.input = Some(Input::Help);
        let wheel = |kind| MouseEvent {
            kind,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        };
        app.mouse(wheel(MouseEventKind::ScrollDown));
        assert_eq!(app.pick, 3);
        app.mouse(wheel(MouseEventKind::ScrollUp));
        assert_eq!(app.pick, 0);
    }

    #[test]
    fn question_mark_opens_the_help_and_question_mark_or_esc_closes_it() {
        let mut app = App::new(mpsc::channel().0, "/w".into());
        assert!(app.key(KeyCode::Char('?')));
        assert!(app.input == Some(Input::Help));
        assert!(app.key(KeyCode::Char('q')), "q doesn't quit under the help");
        assert!(app.input == Some(Input::Help), "nor closes it");
        _ = app.key(KeyCode::Char('j'));
        assert_eq!(app.pick, 1, "j scrolls it");
        _ = app.key(KeyCode::Char('?'));
        assert!(app.input.is_none());
        _ = app.key(KeyCode::Char('?'));
        _ = app.key(KeyCode::Esc);
        assert!(app.input.is_none());
    }
}

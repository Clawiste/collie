use crate::eco::Level;
use ratatui_core::style::Style;
use ratatui_core::text::{Line, Span};
use serde_json::Value;
use std::mem;
use std::process::Command;
use std::time::Duration;

pub(crate) const SEP: &str = " \u{b7} ";

pub(super) fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

/// A span of `ms` in its two largest units, rounded down: `42s`, `12m`, `3h5m`, `9d20h`.
pub(crate) fn ago(ms: u64) -> String {
    match Duration::from_millis(ms).as_secs() {
        secs if secs < 60 => format!("{secs}s"),
        secs if secs < 3600 => format!("{}m", secs.div_euclid(60)),
        secs if secs < 86_400 => format!("{}h{}m", secs.div_euclid(3600), secs.div_euclid(60) % 60),
        secs => format!("{}d{}h", secs.div_euclid(86_400), secs.div_euclid(3600) % 24),
    }
}

/// `path` in at most `max` chars, its middle elided: `Sources/…/FeedParser.swift`.
pub(super) fn elide(path: &str, max: usize) -> String {
    let n = path.chars().count();
    if n <= max || max < 5 {
        return path.into();
    }
    let room = max.saturating_sub(1);
    let head: String = path.chars().take(room.div_euclid(3)).collect();
    let tail: String = path
        .chars()
        .skip(n.saturating_sub(room.saturating_sub(head.chars().count())))
        .collect();
    format!("{head}\u{2026}{tail}")
}

/// A test's duration: `12ms`, `1.2s`.
pub(super) fn secs(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms}ms")
    } else {
        format!("{:.1}s", f64::from(u32::try_from(ms).unwrap_or(u32::MAX)) / 1000.0)
    }
}

/// The local zone's offset from `date +%z` (`+0100`), 0 when that fails.
// ponytail: read once, so a DST switch mid-session shifts times by an hour until the pane reopens;
// a tz crate would fix it.
pub(super) fn utc_offset() -> i64 {
    let out = Command::new("date")
        .arg("+%z")
        .output()
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned());
    let Ok(z) = out else { return 0 };
    let (sign, digits) = z
        .strip_prefix('-')
        .map_or_else(|| (1_i64, z.trim_start_matches('+')), |rest| (-1, rest));
    match (
        digits.get(..2).and_then(|hours| hours.parse::<i64>().ok()),
        digits.get(2..4).and_then(|mins| mins.parse::<i64>().ok()),
    ) {
        (Some(hours), Some(mins)) => {
            sign.saturating_mul(hours.saturating_mul(3600).saturating_add(mins.saturating_mul(60)))
        }
        _ => 0,
    }
}

/// `ms` (Unix milliseconds) as local `HH:MM:SS.mmm`.
pub(super) fn clock(ms: u64, offset: i64) -> String {
    let local = ms.cast_signed().saturating_add(offset.saturating_mul(1000));
    let day_ms = local.rem_euclid(86_400_000).cast_unsigned();
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        day_ms.div_euclid(3_600_000),
        day_ms.div_euclid(60_000) % 60,
        day_ms.div_euclid(1000) % 60,
        day_ms % 1000
    )
}

pub(super) const fn level_style(level: Level) -> Style {
    match level {
        Level::Error => Style::new().red(),
        Level::Warn => Style::new().yellow(),
        Level::Debug => Style::new().dark_gray(),
        Level::Info => Style::new(),
    }
}

pub(super) fn line_text(line: &Line<'_>) -> String {
    line.spans.iter().map(|span| span.content.as_ref()).collect()
}

/// `text` without U+FE0F (emoji presentation), so `ℹ️` shows as its one-cell text form `ℹ`.
/// Terminal layers disagree on that sequence's width; under herdr in Ghostty the rest of the row
/// drew one cell right of where ratatui put it, leaving its last character in the border.
pub(super) fn text_form(text: &str) -> String {
    text.replace('\u{fe0f}', "")
}

/// Splits `line` into rows at most `width` cells wide, keeping each span's style; a wide glyph that
/// doesn't fit starts the next row.
pub(super) fn wrap(line: Line<'static>, width: usize) -> Vec<Line<'static>> {
    if width == 0 || line.width() <= width {
        return vec![line];
    }
    let (mut out, mut row) = (vec![], Line::default().style(line.style));
    let mut used = 0_usize;
    for span in line.spans {
        let mut chunk = String::new();
        for ch in span.content.chars() {
            let w = Span::raw(&*ch.encode_utf8(&mut [0; 4])).width();
            if used > 0 && used.saturating_add(w) > width {
                row.spans.push(Span::styled(mem::take(&mut chunk), span.style));
                out.push(mem::replace(&mut row, Line::default().style(line.style)));
                used = 0;
            }
            chunk.push(ch);
            used = used.saturating_add(w);
        }
        row.spans.push(Span::styled(chunk, span.style));
    }
    out.push(row);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eco::Source;
    use crate::logs::Record;
    use crate::tui::{App, Meta};
    use ratatui_core::style::Stylize as _;
    use std::collections::BTreeSet;
    use std::sync::mpsc;

    #[test]
    fn ago_counts_days_past_a_day() {
        let (min, hour, day) = (60_000, 3_600_000, 86_400_000);
        assert_eq!(ago(59_999), "59s");
        assert_eq!(ago(min), "1m");
        assert_eq!(ago(hour - 1), "59m");
        assert_eq!(ago(hour), "1h0m");
        assert_eq!(ago(day - 1), "23h59m");
        assert_eq!(ago(day), "1d0h");
        assert_eq!(ago(236 * hour + 59 * min), "9d20h", "not 236h59m");
    }

    #[test]
    fn clock_is_local_time_of_day() {
        // 2026-10-29 09:35:27.012 UTC
        let ms = 1_793_266_527_012;
        assert_eq!(clock(ms, 0), "09:35:27.012");
        assert_eq!(clock(ms, 3600), "10:35:27.012");
        assert_eq!(clock(ms, -10 * 3600), "23:35:27.012");
    }

    #[test]
    fn wrap_splits_long_lines_and_keeps_span_styles() {
        let line = Line::from(vec![Span::styled("abcde", Style::new().red()), "fgh".dim()]);
        let rows = wrap(line, 3);
        assert_eq!(rows.iter().map(line_text).collect::<Vec<_>>(), ["abc", "def", "gh"]);
        assert_eq!(rows[1].spans[0].style, Style::new().red());
        assert_eq!(rows[1].spans[1].style, Style::new().dim());
        assert_eq!(wrap(Line::from("ab"), 3).len(), 1);
        // By display width: `✅` is one char but two cells, so it doesn't fit after `ab` in 3.
        let wide = wrap(Line::from("ab\u{2705}cd"), 3);
        assert_eq!(wide.iter().map(line_text).collect::<Vec<_>>(), ["ab", "\u{2705}c", "d"]);
    }

    #[test]
    fn an_emoji_presentation_glyph_logs_in_its_one_cell_form() {
        let mut app = App::new(mpsc::channel().0, "/w".into());
        app.meta = Meta { shown: BTreeSet::new() };
        let line = "2026-10-29 16:04:10.946737+0100 Demo_Dev[41709:12037739] [system] \
                    \u{2139}\u{fe0f} INFO: [nav-check] syncToolbar \u{2705} done";
        let record = Record {
            ts: 0,
            source: Source::Stdout,
            level: Level::Info,
            line: line.into(),
        };
        for width in [20, 33, 47, 60] {
            let rows = app.record_rows(0, &record, width);
            assert!(
                rows.iter()
                    .all(|row| row.width() <= width && !line_text(row).contains('\u{fe0f}')),
                "{width}: {rows:?}"
            );
            assert!(rows.iter().map(line_text).collect::<String>().contains("\u{2139} INFO"));
        }
    }
}

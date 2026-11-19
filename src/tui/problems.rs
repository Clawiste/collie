use super::draw::chip;
use super::fmt::{ago, elide, text, text_form, wrap};
use super::state::inside;
use super::{Act, App, Focus, TreeRow};
use crate::daemon::{At as _, now_ms};
use crate::request_with;
use ratatui_core::layout::Rect;
use ratatui_core::style::Stylize as _;
use ratatui_core::terminal::Frame;
use ratatui_core::text::{Line, Span};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::path::Path;

impl App {
    /// Asks for the problems again once a target of this worktree has ended a run since they came.
    pub(super) fn refresh_problems(&mut self) {
        let here =
            |r: &&Value| r["kind"] != "exec" && inside(&self.root, Path::new(text(&r["dir"])));
        let newest = self
            .runs
            .iter()
            .filter(here)
            .max_by_key(|r| r["ended_at"].as_u64())
            .map(|r| text(&r["id"]).to_owned());
        // While a fetch is out this stays stale, and the reply checks again.
        if newest != self.problems_after && !self.fetching {
            self.problems_after = newest;
            // A build is a fair moment to scan the TODOs again too.
            self.fetch_problems(true);
        }
    }

    /// The problems tab's rows, as its view shows them (`problem_rows`).
    pub(super) fn problem_rows(&self) -> Vec<TreeRow> {
        let items = self.problems.at("items").as_array().map_or(&[][..], Vec::as_slice);
        problem_rows(items, self.problems_new, self.problems_kind, &self.open)
    }

    /// Asks the daemon for this worktree's problems, in the background: a first TODO scan of a big
    /// repo takes a while.
    pub(super) fn fetch_problems(&mut self, rescan: bool) {
        if self.fetching {
            return;
        }
        self.fetching = true;
        let tx = self.tx.clone();
        drop(std::thread::spawn(move || {
            drop(tx.send(match request_with("problems", json!({"rescan": rescan}), false) {
                Ok(v) => json!({"event": "problems", "data": v}),
                Err(e) => json!({"event": "problems", "error": format!("problems: {e:#}")}),
            }));
        }));
    }

    /// This worktree's problems: a chip row (all or new; a filter per kind), in the new view how
    /// this branch's builds compare with the base branch's, then each file and, unfolded, its
    /// problems, the selected one in full. A problem whose target is building again is dimmed. The
    /// window follows the selection.
    pub(super) fn draw_problems(&mut self, f: &mut Frame<'_>, inner: Rect) {
        if inner.height == 0 {
            return;
        }
        let v = self.problems.clone();
        let (narrow, focused) = (inner.width < 40, self.focus == Focus::Problems);
        let total = |k: &str| v.at("totals").at(k).as_u64().unwrap_or_default();
        let base = v
            .at("base")
            .at("ref")
            .as_str()
            .map(|b| b.strip_prefix("origin/").unwrap_or(b).to_owned());
        let mut chips = vec![chip("all", !self.problems_new, Act::ProblemsNew(false))];
        if let Some(t) = v.at("new_totals").as_object() {
            let new: u64 = t.values().filter_map(Value::as_u64).sum();
            chips.push(chip(&format!("new +{new}"), self.problems_new, Act::ProblemsNew(true)));
        }
        chips.push(("│".dim(), None));
        let scan_error = v.at("scan").at("error").as_str();
        for (k, glyph, letter) in [
            ("error", "✗", "✗"),
            ("warning", "⚠", "⚠"),
            ("lint", "lint ", "L"),
            ("todo", "todo ", "T"),
        ] {
            let label = match k {
                "todo" if self.fetching => "todo …".to_owned(),
                _ => format!("{}{}", if narrow { letter } else { glyph }, total(k)),
            };
            let (span, act) = chip(&label, self.problems_kind == Some(k), Act::ProblemsKind(k));
            chips.push((
                if k == "todo" && scan_error.is_some() {
                    span.dim()
                } else {
                    span
                },
                act,
            ));
        }
        self.strip(f, Rect { height: 1, ..inner }, chips);
        let mut notes: Vec<Line<'static>> = vec![];
        if let (true, false, Some(base)) = (self.problems_new, narrow, &base) {
            base_notes(&v, base, &mut notes);
        }
        if let Some(e) = scan_error {
            notes.push(Line::from(format!("TODO scan off: {e}")).dim());
        }
        let rows = self.problem_rows();
        if rows.is_empty() {
            let never = v.is_null()
                || v.at("items").as_array().is_some_and(Vec::is_empty)
                    && v.at("base").at("builds").as_object().is_some_and(serde_json::Map::is_empty);
            let say = if never {
                "no builds in this worktree yet · u to scan TODOs"
            } else if self.problems_new {
                "nothing new on this branch"
            } else {
                "no problems"
            };
            notes.push(Line::from(say).dim());
        }
        let mut y = inner.y.saturating_add(1);
        for line in notes.into_iter().take(usize::from(inner.height.saturating_sub(1))) {
            f.render_widget(line, Rect { y, height: 1, ..inner });
            y = y.saturating_add(1);
        }
        if rows.is_empty() {
            return;
        }
        self.problems_sel = self.problems_sel.min(rows.len().saturating_sub(1));
        let body = Rect {
            y,
            height: inner.bottom().saturating_sub(y),
            ..inner
        };
        let width = usize::from(body.width);
        let mut lines: Vec<(Line<'static>, Option<Line<'static>>, usize)> = vec![];
        let at = self.problem_lines(&v, &rows, width, focused, &mut lines);
        let height = usize::from(body.height);
        let span = lines.iter().filter(|(_, _, k)| *k == self.problems_sel).count();
        let first = at.saturating_add(span).saturating_sub(height).min(at);
        for (j, (line, right, k)) in lines.into_iter().skip(first).take(height).enumerate() {
            let row_y = body.y.saturating_add(u16::try_from(j).unwrap_or(u16::MAX));
            let r = Rect::new(body.x, row_y, body.width, 1);
            f.render_widget(line, r);
            if let Some(right) = right {
                f.render_widget(right.right_aligned(), r);
            }
            self.hits.push((r, Act::Problem(k)));
        }
    }

    /// The problems tab's rows as lines onto `lines`, each with its right-aligned part and its row;
    /// returns where the selected row's lines start.
    fn problem_lines(
        &self,
        v: &Value,
        rows: &[TreeRow],
        width: usize,
        focused: bool,
        lines: &mut Vec<(Line<'static>, Option<Line<'static>>, usize)>,
    ) -> usize {
        let running: HashSet<String> = self
            .items
            .iter()
            .filter(|i| self.proc_of(i).is_some_and(|p| p.at("ended_at").is_null()))
            .map(|i| i.name.clone())
            .collect();
        let mut at = 0;
        for (k, row) in rows.iter().enumerate() {
            let sel = focused && k == self.problems_sel;
            if k == self.problems_sel {
                at = lines.len();
            }
            let Some(p) = &row.item else {
                let unfolded = rows.get(k.saturating_add(1)).is_some_and(|r| r.depth == 1);
                let (line, right) = problem_file_line(v, row, unfolded, width);
                lines.push((
                    if sel { line.reversed() } else { line },
                    Some(Line::from(right).dim()),
                    k,
                ));
                continue;
            };
            let (kind, new) = (text(p.at("kind")), p.at("new") == true);
            let glyph = match kind {
                "error" => "✗".red(),
                "warning" => "⚠".yellow(),
                "lint" => "L".dim(),
                _ => text(p.at("tag")).to_owned().cyan(),
            };
            let mut spans = vec![
                if new { "  + ".yellow() } else { "    ".into() },
                format!("{:>4} ", p.at("line").as_u64().map_or(String::new(), |l| l.to_string()))
                    .dim(),
                glyph,
                " ".into(),
            ];
            spans.push(Span::raw(text_form(text(p.at("message")))));
            if let Some(rule) = p.at("rule").as_str() {
                spans.push(format!(" ({rule})").dim());
            }
            let rebuilding =
                p.at("sources").at(0).at("target").as_str().is_some_and(|t| running.contains(t));
            let line = Line::from(spans);
            let line = if rebuilding { line.dim() } else { line };
            lines.push((if sel { line.reversed() } else { line }, None, k));
            if k == self.problems_sel {
                problem_detail(v, p, width, k, lines);
                if new {
                    lines.push((Line::from("      new on this branch").yellow(), None, k));
                }
            }
        }
        at
    }
}

/// The new view's notes on how this branch's builds compare with `base`'s, onto `notes`.
fn base_notes(v: &Value, base: &str, notes: &mut Vec<Line<'static>>) {
    let builds = v.at("base").at("builds").as_object().cloned().unwrap_or_default();
    let mut parts = vec![];
    for (dir, sign) in [("added", "+"), ("fixed", "−")] {
        for (k, glyph) in [("error", "✗"), ("warning", "⚠"), ("lint", "L")] {
            let c: u64 = builds.values().filter_map(|b| b.at(dir).at(k).as_u64()).sum();
            if c > 0 {
                parts.push(format!("{sign}{c}{glyph}"));
            }
        }
    }
    let newest = builds.values().filter_map(|b| b.at("ended_at").as_u64()).max();
    let missing: Vec<&str> =
        builds.iter().filter(|(_, b)| b.is_null()).map(|(t, _)| t.as_str()).collect();
    if let Some(at) = newest {
        let ago = ago(now_ms().saturating_sub(at));
        notes.push(
            Line::from(format!(
                "vs {base}: {} · {base} built {ago} ago",
                if parts.is_empty() {
                    "same".into()
                } else {
                    parts.join(" ")
                }
            ))
            .dim(),
        );
    }
    if !missing.is_empty() {
        notes.push(
            Line::from(format!(
                "no {base} build of {}: their warnings aren't compared",
                missing.join(", ")
            ))
            .dim(),
        );
    }
}

/// A file row's line (its fold marker and path, elided to fit `width`) and its right-aligned counts
/// and targets.
fn problem_file_line(
    v: &Value,
    row: &TreeRow,
    unfolded: bool,
    width: usize,
) -> (Line<'static>, String) {
    let items = v["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|i| i["path"] == row.label.as_str());
    let targets: HashSet<&str> = items
        .flat_map(|i| {
            i["sources"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|s| s["target"].as_str())
        })
        .collect();
    let mut right = vec![];
    if row.failed > 0 {
        right.push(format!("✗{}", row.failed));
    }
    if row.total > row.failed {
        right.push(format!("⚠{}", row.total.saturating_sub(row.failed)));
    }
    if targets.len() > 1 {
        right.push(format!("· {}", targets.into_iter().collect::<Vec<_>>().join(", ")));
    }
    let right = right.join(" ");
    let label = elide(
        if row.label.is_empty() {
            "(no file)"
        } else {
            row.label.as_str()
        },
        width.saturating_sub(right.chars().count().saturating_add(4)),
    );
    let line = Line::from(format!("{} {label}", if unfolded { "▾" } else { "▸" }));
    (line, right)
}

/// The selected problem `p`'s extra lines, for row `k`: its whole message, where it is, and where
/// it came from.
fn problem_detail(
    v: &Value,
    p: &Value,
    width: usize,
    k: usize,
    lines: &mut Vec<(Line<'static>, Option<Line<'static>>, usize)>,
) {
    for mut l in wrap(Line::from(text_form(text(p.at("message")))), width.saturating_sub(6)) {
        l.spans.insert(0, "      ".into());
        lines.push((l, None, k));
    }
    let src = p.at("sources").at(0);
    let from = src["target"].as_str().map_or_else(
        || {
            format!(
                "scan {} ago",
                ago(now_ms()
                    .saturating_sub(v.at("scan").at("scanned_at").as_u64().unwrap_or_default()))
            )
        },
        |t| {
            format!(
                "{t} build {} ago",
                ago(now_ms().saturating_sub(src["ended_at"].as_u64().unwrap_or_default()))
            )
        },
    );
    let found = if p.at("resolved") == false {
        " (not found in this worktree)"
    } else {
        ""
    };
    if p.at("path") != "" {
        lines.push((
            Line::from(format!("      {}:{}{found}", text(p.at("path")), p.at("line"))).dim(),
            None,
            k,
        ));
    }
    lines.push((Line::from(format!("      {from}")).dim(), None, k));
}

/// The problems tab's rows from `problems`' `items`, those shown (`new_only`, `kind`): each file,
/// then while it is unfolded its problems by line. Files with errors first, then those with new
/// problems, then by count and path. A file starts unfolded when it has an error or a new problem;
/// `toggled` holds the files folded the other way.
fn problem_rows(
    items: &[Value],
    new_only: bool,
    kind: Option<&str>,
    toggled: &HashSet<String>,
) -> Vec<TreeRow> {
    let mut files: std::collections::BTreeMap<&str, Vec<&Value>> =
        std::collections::BTreeMap::default();
    for i in items
        .iter()
        .filter(|i| (!new_only || i["new"] == true) && kind.is_none_or(|k| i["kind"] == k))
    {
        files.entry(i["path"].as_str().unwrap_or_default()).or_default().push(i);
    }
    let mut files: Vec<_> = files.into_iter().collect();
    let errors = |ps: &[&Value]| ps.iter().filter(|p| p["kind"] == "error").count();
    let new = |ps: &[&Value]| ps.iter().any(|p| p["new"] == true);
    files.sort_by_key(|(path, ps)| (errors(ps) == 0, !new(ps), std::cmp::Reverse(ps.len()), *path));
    let mut rows = vec![];
    for (path, mut ps) in files {
        let key = format!("problems\t{path}");
        let unfolded = (errors(&ps) > 0 || new(&ps)) != toggled.contains(&key);
        rows.push(TreeRow {
            depth: 0,
            key,
            label: path.into(),
            item: None,
            failed: errors(&ps),
            total: ps.len(),
        });
        if unfolded {
            ps.sort_by_key(|p| p["line"].as_u64());
            for (k, p) in ps.into_iter().enumerate() {
                let label = p["message"].as_str().unwrap_or_default().into();
                rows.push(TreeRow {
                    depth: 1,
                    key: format!("problems\t{path}\t{k}"),
                    label,
                    item: Some(p.clone()),
                    failed: usize::from(p["kind"] == "error"),
                    total: 1,
                });
            }
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn problems_group_by_file_errors_and_new_first() {
        let p = |path: &str, kind: &str, line: u64, new: bool| {
            json!({
                "path": path, "kind": kind, "line": line, "message": "m", "new": new
            })
        };
        let items = [
            p("b.swift", "warning", 9, false),
            p("b.swift", "warning", 2, false),
            p("c.swift", "warning", 1, true),
            p("a.swift", "error", 5, false),
            p("d.swift", "todo", 3, false),
        ];
        let shown = |rows: Vec<TreeRow>| {
            rows.iter()
                .map(|r| (r.depth, r.label.clone(), r.item.as_ref().map(|i| i["line"].clone())))
                .collect::<Vec<_>>()
        };
        let none = HashSet::new();
        // Errors first, then new ones, then by count: unfolded where there's an error or something
        // new.
        let rows = shown(problem_rows(&items, false, None, &none));
        let files: Vec<_> = rows.iter().filter(|r| r.0 == 0).map(|r| r.1.as_str()).collect();
        assert_eq!(files, ["a.swift", "c.swift", "b.swift", "d.swift"]);
        assert_eq!(rows.len(), 4 + 2, "a's and c's problems shown; b and d folded");
        // Unfolded by hand: by line.
        let toggled = HashSet::from(["problems\tb.swift".to_owned()]);
        let b: Vec<_> = shown(problem_rows(&items, false, None, &toggled))
            .into_iter()
            .filter(|r| r.0 == 1)
            .map(|r| r.2)
            .collect();
        assert_eq!(
            b,
            [
                Some(json!(5_i32)),
                Some(json!(1_i32)),
                Some(json!(2_i32)),
                Some(json!(9_i32))
            ]
        );
        assert_eq!(
            shown(problem_rows(&items, true, None, &none)).len(),
            2,
            "new only: c and its one"
        );
        assert_eq!(
            shown(problem_rows(&items, false, Some("todo"), &toggled))
                .iter()
                .filter(|r| r.0 == 0)
                .count(),
            1
        );
        assert_eq!(elide("Sources/Feed/Parsing/FeedParser.swift", 20), "Source…dParser.swift");
        assert_eq!(elide("short.swift", 20), "short.swift");
    }
}

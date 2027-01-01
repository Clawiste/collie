use super::draw::chip;
use super::fmt::{SEP, ago, elide, text, text_form, wrap};
use super::{Act, App, Focus, TreeRow};
use crate::daemon::{At as _, now_ms};
use crate::request_with;
use ratatui_core::layout::Rect;
use ratatui_core::style::Stylize as _;
use ratatui_core::terminal::Frame;
use ratatui_core::text::{Line, Span};
use serde_json::{Value, json};
use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::collections::HashSet;
use std::thread;

impl App {
    /// Asks for the problems again once a target of this worktree has ended a run since they came.
    pub(super) fn refresh_problems(&mut self) {
        let here = |run: &&Value| run["kind"] != "exec" && self.own(run);
        let newest = self
            .runs
            .iter()
            .filter(here)
            .max_by_key(|run| run["ended_at"].as_u64().unwrap_or(u64::MAX))
            .map(|run| text(&run["id"]).to_owned());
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
        #[cfg(test)]
        crate::no_daemon_in_tests("problems");
        let tx = self.tx.clone();
        drop(thread::spawn(move || {
            drop(tx.send(match request_with("problems", json!({"rescan": rescan}), false, true) {
                Ok(reply) => json!({"event": "problems", "data": reply}),
                Err(err) => json!({"event": "problems", "error": format!("problems: {err:#}")}),
            }));
        }));
    }

    /// This worktree's problems: a chip row (all or new; a filter per kind), in the new view how
    /// this branch's builds compare with the base branch's, then each file and, unfolded, its
    /// problems, the selected one in full. A problem whose target is building again is dimmed. The
    /// window follows the selection.
    pub(super) fn draw_problems(&mut self, frame: &mut Frame<'_>, inner: Rect) {
        if inner.height == 0 {
            return;
        }
        let problems = self.problems.clone();
        let (narrow, focused) = (inner.width < 40, self.focus == Focus::Logs);
        let total = |key: &str| problems.at("totals").at(key).as_u64().unwrap_or_default();
        let base = problems
            .at("base")
            .at("ref")
            .as_str()
            .map(|base| base.strip_prefix("origin/").unwrap_or(base).to_owned());
        let mut chips = vec![chip("all", !self.problems_new, Act::ProblemsNew(false))];
        if let Some(totals) = problems.at("new_totals").as_object() {
            let new: u64 = totals.values().filter_map(Value::as_u64).sum();
            chips.push(chip(&format!("new +{new}"), self.problems_new, Act::ProblemsNew(true)));
        }
        chips.push(("\u{2502}".dim(), None));
        let scan_error = problems.at("scan").at("error").as_str();
        for (kind, glyph, letter) in [
            ("error", "\u{2717}", "\u{2717}"),
            ("warning", "\u{26a0}", "\u{26a0}"),
            ("lint", "lint ", "L"),
            ("todo", "todo ", "T"),
        ] {
            let label = match kind {
                "todo" if self.fetching => "todo \u{2026}".to_owned(),
                _ => format!("{}{}", if narrow { letter } else { glyph }, total(kind)),
            };
            let (span, act) =
                chip(&label, self.problems_kind == Some(kind), Act::ProblemsKind(kind));
            chips.push((
                if kind == "todo" && scan_error.is_some() {
                    span.dim()
                } else {
                    span
                },
                act,
            ));
        }
        self.strip(frame, Rect { height: 1, ..inner }, chips);
        let mut notes: Vec<Line<'static>> = vec![];
        if let (true, false, Some(baseline)) = (self.problems_new, narrow, &base) {
            base_notes(&problems, baseline, &mut notes);
        }
        if let Some(err) = scan_error {
            notes.push(Line::from(format!("TODO scan off: {err}")).dim());
        }
        let rows = self.problem_rows();
        if rows.is_empty() {
            let never = problems.is_null()
                || problems.at("items").as_array().is_some_and(Vec::is_empty)
                    && problems
                        .at("base")
                        .at("builds")
                        .as_object()
                        .is_some_and(serde_json::Map::is_empty);
            let say = if never {
                format!("no builds in this worktree yet{SEP}u to scan TODOs")
            } else if self.problems_new {
                "nothing new on this branch".to_owned()
            } else {
                "no problems".to_owned()
            };
            notes.push(Line::from(say).dim());
        }
        let mut y = inner.y.saturating_add(1);
        for line in notes.into_iter().take(usize::from(inner.height.saturating_sub(1))) {
            frame.render_widget(line, Rect { y, height: 1, ..inner });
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
        let at = self.problem_lines(&problems, &rows, width, focused, &mut lines);
        let height = usize::from(body.height);
        let span = lines.iter().filter(|(_, _, item)| *item == self.problems_sel).count();
        let first = at.saturating_add(span).saturating_sub(height).min(at);
        for (j, (line, right, item)) in lines.into_iter().skip(first).take(height).enumerate() {
            let row_y = body.y.saturating_add(u16::try_from(j).unwrap_or(u16::MAX));
            let rect = Rect::new(body.x, row_y, body.width, 1);
            frame.render_widget(line, rect);
            if let Some(text) = right {
                frame.render_widget(text.right_aligned(), rect);
            }
            self.hits.push((rect, Act::Problem(item)));
        }
    }

    /// The problems tab's rows as lines onto `lines`, each with its right-aligned part and its row;
    /// returns where the selected row's lines start.
    fn problem_lines(
        &self,
        problems: &Value,
        rows: &[TreeRow],
        width: usize,
        focused: bool,
        lines: &mut Vec<(Line<'static>, Option<Line<'static>>, usize)>,
    ) -> usize {
        let running: HashSet<String> = self
            .items
            .iter()
            .filter(|i| self.proc_of(i).is_some_and(|proc| proc.at("ended_at").is_null()))
            .map(|i| i.name.clone())
            .collect();
        let mut at = 0;
        for (index, row) in rows.iter().enumerate() {
            let sel = focused && index == self.problems_sel;
            if index == self.problems_sel {
                at = lines.len();
            }
            let Some(problem) = &row.item else {
                let unfolded =
                    rows.get(index.saturating_add(1)).is_some_and(|next| next.depth == 1);
                let (line, right) = problem_file_line(problems, row, unfolded, width);
                lines.push((
                    if sel { line.reversed() } else { line },
                    Some(Line::from(right).dim()),
                    index,
                ));
                continue;
            };
            let (kind, new) = (text(problem.at("kind")), problem.at("new") == true);
            let glyph = match kind {
                "error" => "\u{2717}".red(),
                "warning" => "\u{26a0}".yellow(),
                "lint" => "L".dim(),
                _ => text(problem.at("tag")).to_owned().cyan(),
            };
            let mut spans = vec![
                if new { "  + ".yellow() } else { "    ".into() },
                format!(
                    "{:>4} ",
                    problem.at("line").as_u64().map_or(String::new(), |num| num.to_string())
                )
                .dim(),
                glyph,
                " ".into(),
            ];
            spans.push(Span::raw(text_form(text(problem.at("message")))));
            if let Some(rule) = problem.at("rule").as_str() {
                spans.push(format!(" ({rule})").dim());
            }
            let rebuilding = problem
                .at("sources")
                .at(0)
                .at("target")
                .as_str()
                .is_some_and(|target| running.contains(target));
            let line = Line::from(spans);
            let styled = if rebuilding { line.dim() } else { line };
            lines.push((if sel { styled.reversed() } else { styled }, None, index));
            if index == self.problems_sel {
                problem_detail(problems, problem, width, index, lines);
                if new {
                    lines.push((Line::from("      new on this branch").yellow(), None, index));
                }
            }
        }
        at
    }
}

/// The new view's notes on how this branch's builds compare with `base`'s, onto `notes`.
fn base_notes(problems: &Value, base: &str, notes: &mut Vec<Line<'static>>) {
    let builds = problems.at("base").at("builds").as_object().cloned().unwrap_or_default();
    let mut parts = vec![];
    for (dir, sign) in [("added", "+"), ("fixed", "\u{2212}")] {
        for (kind, glyph) in [
            ("error", "\u{2717}"),
            ("warning", "\u{26a0}"),
            ("lint", "L"),
        ] {
            let count: u64 =
                builds.values().filter_map(|build| build.at(dir).at(kind).as_u64()).sum();
            if count > 0 {
                parts.push(format!("{sign}{count}{glyph}"));
            }
        }
    }
    let newest = builds.values().filter_map(|build| build.at("ended_at").as_u64()).max();
    let missing: Vec<&str> = builds
        .iter()
        .filter(|(_, build)| build.is_null())
        .map(|(target, _)| target.as_str())
        .collect();
    if let Some(at) = newest {
        let ago = ago(now_ms().saturating_sub(at));
        notes.push(
            Line::from(format!(
                "vs {base}: {}{SEP}{base} built {ago} ago",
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
    problems: &Value,
    row: &TreeRow,
    unfolded: bool,
    width: usize,
) -> (Line<'static>, String) {
    let items = problems["items"]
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
                .filter_map(|source| source["target"].as_str())
        })
        .collect();
    let mut right = vec![];
    if row.failed > 0 {
        right.push(format!("\u{2717}{}", row.failed));
    }
    if row.total > row.failed {
        right.push(format!("\u{26a0}{}", row.total.saturating_sub(row.failed)));
    }
    if targets.len() > 1 {
        right.push(format!("\u{b7} {}", targets.into_iter().collect::<Vec<_>>().join(", ")));
    }
    let right_text = right.join(" ");
    let label = elide(
        if row.label.is_empty() {
            "(no file)"
        } else {
            row.label.as_str()
        },
        width.saturating_sub(right_text.chars().count().saturating_add(4)),
    );
    let line = Line::from(format!("{} {label}", if unfolded { "\u{25be}" } else { "\u{25b8}" }));
    (line, right_text)
}

/// The selected `problem`'s extra lines, for row `index`: its whole message, where it is, and where
/// it came from.
fn problem_detail(
    problems: &Value,
    problem: &Value,
    width: usize,
    index: usize,
    lines: &mut Vec<(Line<'static>, Option<Line<'static>>, usize)>,
) {
    for mut line in
        wrap(Line::from(text_form(text(problem.at("message")))), width.saturating_sub(6))
    {
        line.spans.insert(0, "      ".into());
        lines.push((line, None, index));
    }
    let src = problem.at("sources").at(0);
    let from = src["target"].as_str().map_or_else(
        || {
            format!(
                "scan {} ago",
                ago(now_ms().saturating_sub(
                    problems.at("scan").at("scanned_at").as_u64().unwrap_or_default()
                ))
            )
        },
        |target| {
            format!(
                "{target} build {} ago",
                ago(now_ms().saturating_sub(src["ended_at"].as_u64().unwrap_or_default()))
            )
        },
    );
    let found = if problem.at("resolved") == false {
        " (not found in this worktree)"
    } else {
        ""
    };
    if problem.at("path") != "" {
        lines.push((
            Line::from(format!("      {}:{}{found}", text(problem.at("path")), problem.at("line")))
                .dim(),
            None,
            index,
        ));
    }
    lines.push((Line::from(format!("      {from}")).dim(), None, index));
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
    let mut files: BTreeMap<&str, Vec<&Value>> = BTreeMap::default();
    for i in items.iter().filter(|i| {
        (!new_only || i["new"] == true) && kind.is_none_or(|wanted| i["kind"] == wanted)
    }) {
        files.entry(i["path"].as_str().unwrap_or_default()).or_default().push(i);
    }
    let mut sorted: Vec<_> = files.into_iter().collect();
    let errors = |ps: &[&Value]| ps.iter().filter(|problem| problem["kind"] == "error").count();
    let new = |ps: &[&Value]| ps.iter().any(|problem| problem["new"] == true);
    sorted.sort_by_key(|(path, ps)| (errors(ps) == 0, !new(ps), Reverse(ps.len()), *path));
    let mut rows = vec![];
    for (path, mut ps) in sorted {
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
            ps.sort_by_key(|problem| problem["line"].as_u64());
            for (index, problem) in ps.into_iter().enumerate() {
                let label = problem["message"].as_str().unwrap_or_default().into();
                rows.push(TreeRow {
                    depth: 1,
                    key: format!("problems\t{path}\t{index}"),
                    label,
                    item: Some(problem.clone()),
                    failed: usize::from(problem["kind"] == "error"),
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
    use std::sync::mpsc;

    #[test]
    #[should_panic(expected = "a unit test sent `problems` to the collie daemon")]
    fn a_unit_test_that_would_fetch_problems_in_the_background_fails() {
        App::new(mpsc::channel().0, "/w".into()).fetch_problems(false);
    }

    #[test]
    fn an_ended_run_of_a_nested_worktree_does_not_fetch_the_problems_again() {
        let mut app = App::new(mpsc::channel().0, "/w/repo".into());
        app.repos.borrow_mut().extend([("/w/repo".into(), Some("/w/repo/.git".into()))]);
        let nested = "/w/repo/.claude/worktrees/x";
        app.runs = vec![
            json!({"id": "x1", "kind": "task", "dir": nested, "worktree": nested,
            "ended_at": 1_i32}),
        ];
        app.refresh_problems();
        assert_eq!(app.problems_after, None, "the nested worktree's run isn't this one's");
        assert!(!app.fetching, "so nothing is fetched");
    }

    #[test]
    fn problems_group_by_file_errors_and_new_first() {
        let item_of = |path: &str, kind: &str, line: u64, new: bool| {
            json!({
                "path": path, "kind": kind, "line": line, "message": "m", "new": new
            })
        };
        let items = [
            item_of("b.swift", "warning", 9, false),
            item_of("b.swift", "warning", 2, false),
            item_of("c.swift", "warning", 1, true),
            item_of("a.swift", "error", 5, false),
            item_of("d.swift", "todo", 3, false),
        ];
        let shown = |rows: Vec<TreeRow>| {
            rows.iter()
                .map(|row| {
                    (row.depth, row.label.clone(), row.item.as_ref().map(|i| i["line"].clone()))
                })
                .collect::<Vec<_>>()
        };
        let none = HashSet::new();
        // Errors first, then new ones, then by count: unfolded where there's an error or something
        // new.
        let rows = shown(problem_rows(&items, false, None, &none));
        let files: Vec<_> =
            rows.iter().filter(|row| row.0 == 0).map(|row| row.1.as_str()).collect();
        assert_eq!(files, ["a.swift", "c.swift", "b.swift", "d.swift"]);
        assert_eq!(rows.len(), 4 + 2, "a's and c's problems shown; b and d folded");
        // Unfolded by hand: by line.
        let toggled = HashSet::from(["problems\tb.swift".to_owned()]);
        let by_line: Vec<_> = shown(problem_rows(&items, false, None, &toggled))
            .into_iter()
            .filter(|row| row.0 == 1)
            .map(|row| row.2)
            .collect();
        assert_eq!(
            by_line,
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
                .filter(|row| row.0 == 0)
                .count(),
            1
        );
        assert_eq!(
            elide("Sources/Feed/Parsing/FeedParser.swift", 20),
            "Source\u{2026}dParser.swift"
        );
        assert_eq!(elide("short.swift", 20), "short.swift");
    }
}

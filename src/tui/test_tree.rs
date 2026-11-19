use super::fmt::{ago, secs, text, text_form};
use super::sidebar::badge;
use super::{Act, App, Focus, TreeRow};
use crate::daemon::{At as _, now_ms};
use crate::request;
use ratatui_core::layout::Rect;
use ratatui_core::style::{Style, Stylize as _};
use ratatui_core::terminal::Frame;
use ratatui_core::text::{Line, Span};
use ratatui_widgets::block::Block;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::path::Path;

impl App {
    /// Whether the log area shows the report: for a test run, `t`'s choice, else whether it ended
    /// with failures.
    pub(super) fn report_on(&self) -> bool {
        let Some(p) = self.shown().filter(|p| p.at("kind") == "test" || !p.at("tests").is_null())
        else {
            return false;
        };
        if self.logs_for.as_deref() == p.at("id").as_str() {
            return false;
        }
        self.report.unwrap_or_else(|| {
            !p.at("ended_at").is_null()
                && p.at("tests").at("failed").as_u64().unwrap_or_default() > 0
        })
    }

    /// The shown run's failed tests, from `report_data`.
    pub(super) fn report_failures(&self) -> Vec<Value> {
        let Some((id, v)) = &self.report_data else {
            return vec![];
        };
        let tests = v["tests"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|_| self.proc_id.as_ref() == Some(id));
        tests.filter(|t| t["status"] == "failed").cloned().collect()
    }

    /// Fetches the shown process's results once it is an ended test run.
    pub(super) fn load_report(&mut self) {
        let Some(id) = self.proc_id.clone() else {
            return;
        };
        let ended_test = self.shown().is_some_and(|p| {
            (p["kind"] == "test" || !p["tests"].is_null()) && !p["ended_at"].is_null()
        });
        if !ended_test || self.report_data.as_ref().is_some_and(|(r, _)| *r == id) {
            return;
        }
        let v = request("tests", json!({"process": id})).unwrap_or_default();
        (self.report_data, self.report_sel) = (Some((id, v)), 0);
    }

    /// Refetches a local test target's results once a newer run of it has ended, unfolding the
    /// groups that now hold a failure.
    pub(super) fn refresh_tests(&mut self) {
        for t in self.local.iter().filter(|t| t.kind == "test") {
            let dir = t.dir.to_string_lossy();
            let Some(newest) = self
                .runs
                .iter()
                .find(|r| {
                    text(&r["target"]) == t.name && r["kind"] != "exec" && text(&r["dir"]) == dir
                })
                .map(|r| text(&r["id"]).to_owned())
            else {
                continue;
            };
            if self.results.get(&t.name).is_some_and(|(id, _)| *id == newest) {
                continue;
            }
            let v = request("tests", json!({"target": t.name, "cwd": dir})).unwrap_or_default();
            self.open.extend(failing_groups(&t.name, &v));
            drop(self.results.insert(t.name.clone(), (newest, v)));
        }
    }

    /// What `run`'s `only` takes for a test's or group's row: the test's id, or the group's path
    /// and `sep` after it (`tests::`, `SumTests/Outer/`). None for a target's row.
    pub(super) fn row_id(&self, row: &TreeRow) -> Option<String> {
        if let Some(t) = &row.item {
            return t["id"].as_str().map(String::from);
        }
        let (target, path) = row.key.split_once('\t')?;
        let sep = self.results.get(target).and_then(|(_, v)| v["sep"].as_str()).unwrap_or("/");
        Some(format!("{path}{sep}"))
    }

    /// The marked tests and groups of the target shown on the right.
    pub(super) fn marked(&self) -> Vec<String> {
        let Some(it) = self.current() else {
            return vec![];
        };
        self.marks
            .iter()
            .filter_map(|m| m.strip_prefix(&format!("{}\t", it.name)))
            .map(String::from)
            .collect()
    }

    /// The shown run's failed tests' ids, for `F`.
    pub(super) fn failed_ids(&self) -> Vec<String> {
        self.report_failures()
            .iter()
            .filter_map(|t| t["id"].as_str().map(String::from))
            .collect()
    }

    /// The tests tab's rows: each local test target's `tree`.
    pub(super) fn tree_rows(&self) -> Vec<TreeRow> {
        let null = Value::Null;
        let targets = self.local.iter().filter(|t| t.kind == "test");
        targets
            .flat_map(|t| {
                tree(&t.name, self.results.get(&t.name).map_or(&null, |(_, v)| v), &self.open)
            })
            .collect()
    }

    /// Each local test target and, unfolded, its groups and tests from its ended runs; a target's
    /// results dim while it runs again and after a build that failed (stale). The window follows
    /// the selection.
    pub(super) fn draw_tests(&mut self, f: &mut Frame<'_>, inner: Rect) {
        let rows = self.tree_rows();
        if rows.is_empty() {
            f.render_widget(
                Line::from(" no test targets here").dim(),
                Rect { height: 1.min(inner.height), ..inner },
            );
            return;
        }
        self.test_sel = self.test_sel.min(rows.len().saturating_sub(1));
        let (h, w) = (usize::from(inner.height), usize::from(inner.width));
        let first = self.test_sel.saturating_add(1).saturating_sub(h);
        let focused = self.focus == Focus::Tests;
        let mut dim = false;
        for (k, row) in rows.iter().enumerate() {
            let status = self.test_status(row, &mut dim);
            if k < first || k >= first.saturating_add(h) {
                continue;
            }
            let arrow = match (&row.item, self.open.contains(&row.key)) {
                (Some(_), _) => "  ",
                (None, true) => "▾ ",
                (None, false) => "▸ ",
            };
            let indent = "  ".repeat(row.depth);
            let target = row.key.split('\t').next().unwrap_or_default();
            let slot = match self.row_id(row) {
                Some(id) if row.depth > 0 => {
                    if self.marks.contains(&format!("{target}\t{id}")) {
                        "●"
                    } else {
                        " "
                    }
                }
                _ => "",
            };
            let lead = format!("{indent}{slot}{arrow}");
            // ponytail: cuts a long name at its end, not its middle.
            let room = w.saturating_sub(
                lead.chars().count().saturating_add(status.width()).saturating_add(1),
            );
            let label: String = if row.label.chars().count() > room {
                row.label.chars().take(room.saturating_sub(1)).chain(['…']).collect()
            } else {
                row.label.clone()
            };
            let r = Rect::new(
                inner.x,
                inner
                    .y
                    .saturating_add(u16::try_from(k.saturating_sub(first)).unwrap_or(u16::MAX)),
                inner.width,
                1,
            );
            let line = Line::from(format!("{lead}{label}"));
            let line = if dim && row.depth > 0 { line.dim() } else { line };
            f.render_widget(
                if focused && k == self.test_sel {
                    line.reversed()
                } else {
                    line
                },
                r,
            );
            f.render_widget(Line::from(status).right_aligned(), r);
            self.hits.push((r, Act::Test(k)));
            if !slot.is_empty() {
                self.hits.push((
                    Rect {
                        x: r.x.saturating_add(u16::try_from(indent.len()).unwrap_or(u16::MAX)),
                        width: 1,
                        ..r
                    },
                    Act::Check(k),
                ));
            }
        }
    }

    /// A tests-tab row's status on its right; a target's row sets `dim` for its tests' rows:
    /// running again, or stale.
    fn test_status(&self, row: &TreeRow, dim: &mut bool) -> Span<'static> {
        match &row.item {
            Some(t) => {
                let took =
                    t["duration_ms"].as_u64().map_or(String::new(), |ms| format!(" {}", secs(ms)));
                match text(&t["status"]) {
                    "passed" => format!("✓{took}").green(),
                    "skipped" => "⊘".dim(),
                    _ => format!("✗{took}").red(),
                }
            }
            None if row.depth > 0 => match row.failed {
                0 => format!("✓ {}", row.total).green(),
                n => format!("✗ {n}/{}", row.total).red(),
            },
            None => {
                let it = self.items.iter().find(|i| i.name == row.key);
                let p = it.and_then(|i| self.proc_of(i));
                let newest = self
                    .results
                    .get(&row.key)
                    .and_then(|(id, _)| self.runs.iter().find(|r| text(&r["id"]) == id));
                let live = p.is_some_and(|p| p["ended_at"].is_null());
                let stale = newest.is_some_and(|r| r["stage"] == "unbuilt");
                *dim = live || stale;
                match (live, row.total, row.failed) {
                    (true, ..) => "⟳".yellow(),
                    (false, 0, _) if newest.is_none() => "not run · r to run all".dim(),
                    (false, 0, _) => p.map_or_else(|| "".into(), badge),
                    (false, n, 0) => {
                        format!("✓ {n}{}", if stale { " (stale)" } else { "" }).green()
                    }
                    (false, n, x) => {
                        format!("✗ {x}/{n}{}", if stale { " (stale)" } else { "" }).red()
                    }
                }
            }
        }
    }

    /// The shown test run's report in the log area: its totals (live while it runs), its failures
    /// (each opens its logs), and its slowest tests when it has durations. The window follows the
    /// selected failure.
    pub(super) fn draw_report(&mut self, f: &mut Frame<'_>, area: Rect) {
        let Some(p) = self.shown().cloned() else {
            return;
        };
        let focused = self.focus == Focus::Logs;
        let block = Block::bordered()
            .title(format!("{} report", text(p.at("target"))))
            .border_style(if focused { Style::new().cyan() } else { Style::new() });
        let inner = block.inner(area);
        f.render_widget(block, area);
        self.page = usize::from(inner.height);
        let (id, tests, now) = (text(p.at("id")).to_owned(), p.at("tests"), now_ms());
        let n = |k: &str| tests[k].as_u64().unwrap_or_default();
        let since = p.at("since").as_u64().unwrap_or(now);
        let mut rows: Vec<(Line<'static>, Option<Act>)> = vec![];
        rows.push(match p.at("ended_at").as_u64() {
            None => (
                format!(
                    "⟳ {} done · {} failed so far · {}",
                    n("passed").saturating_add(n("failed")),
                    n("failed"),
                    ago(now.saturating_sub(since))
                )
                .yellow()
                .into(),
                None,
            ),
            Some(_) if p.at("stage") == "unbuilt" => (
                Line::from("build failed — enter for its errors").red(),
                Some(Act::Failure(id.clone(), None)),
            ),
            Some(_) if tests.is_null() => {
                (Line::from("no test results: see the logs (t)").dim(), None)
            }
            Some(end) => {
                let took = tests["duration_ms"]
                    .as_u64()
                    .map_or(String::new(), |ms| format!(" · {}", secs(ms)));
                let ended = format!("{took} · ended {} ago", ago(now.saturating_sub(end)));
                (
                    Line::from(vec![
                        format!("✗ {}  ", n("failed")).red(),
                        format!("✓ {}  ", n("passed")).green(),
                        format!("⊘ {}", n("skipped")).dim(),
                        ended.dim(),
                    ]),
                    None,
                )
            }
        });
        let failures = self.report_failures();
        self.report_sel = self.report_sel.min(failures.len().saturating_sub(1));
        let at = self.failure_rows(&failures, focused, &mut rows);
        let mut timed: Vec<&Value> = self
            .report_data
            .iter()
            .filter(|(r, _)| *r == id)
            .flat_map(|(_, v)| v["tests"].as_array().into_iter().flatten())
            .filter(|t| t["duration_ms"].is_u64())
            .collect();
        if !timed.is_empty() {
            timed.sort_by_key(|t| std::cmp::Reverse(t["duration_ms"].as_u64()));
            rows.push((Line::from("slowest").dim().italic(), None));
            for t in timed.into_iter().take(5) {
                rows.push((
                    Line::from(format!(
                        "  {:>7}  {}",
                        secs(t["duration_ms"].as_u64().unwrap_or_default()),
                        text_form(text(&t["name"]))
                    ))
                    .dim(),
                    None,
                ));
            }
        }
        let height = usize::from(inner.height);
        let first = at.saturating_add(1).saturating_sub(height);
        for (k, (line, act)) in rows.into_iter().enumerate().skip(first).take(height) {
            let r = Rect::new(
                inner.x,
                inner
                    .y
                    .saturating_add(u16::try_from(k.saturating_sub(first)).unwrap_or(u16::MAX)),
                inner.width,
                1,
            );
            f.render_widget(line, r);
            if let Some(a) = act {
                self.hits.push((r, a));
            }
        }
    }

    /// The report's rows for `failures`, two each (its name, then where and why it failed), onto
    /// `rows`; returns where the selected one's are.
    fn failure_rows(
        &self,
        failures: &[Value],
        focused: bool,
        rows: &mut Vec<(Line<'static>, Option<Act>)>,
    ) -> usize {
        let mut at = 0;
        for (i, t) in failures.iter().enumerate() {
            let fl = &t["failure"];
            let open = Some(Act::Failure(
                text(&t["process"]).into(),
                fl["cursor"].as_str().map(String::from),
            ));
            let took =
                t["duration_ms"].as_u64().map_or(String::new(), |ms| format!("  {}", secs(ms)));
            if i == self.report_sel {
                at = rows.len().saturating_add(1);
            }
            let name = Line::from(vec![
                format!("✗ {}", text_form(text(&t["name"]))).red(),
                took.dim(),
            ]);
            rows.push((
                if focused && i == self.report_sel {
                    name.reversed()
                } else {
                    name
                },
                open.clone(),
            ));
            let line = fl["line"].as_u64().map_or(String::new(), |l| format!(":{l}"));
            let loc = fl["file"].as_str().map_or(String::new(), |file| {
                format!(
                    "{}{line}  ",
                    Path::new(file).file_name().unwrap_or_default().to_string_lossy()
                )
            });
            rows.push((
                Line::from(format!(
                    "  {loc}{}",
                    text_form(text(&fl["message"])).replace('\n', " ")
                ))
                .dim(),
                open,
            ));
        }
        at
    }
}

fn path_of(t: &Value) -> Vec<&str> {
    t["path"].as_array().into_iter().flatten().filter_map(Value::as_str).collect()
}

/// The group keys (`TreeRow::key`) above each failed test in `target`'s results `v`, the target's
/// own included.
fn failing_groups(target: &str, v: &Value) -> Vec<String> {
    let sep = v["sep"].as_str().unwrap_or("/");
    let mut keys = vec![];
    for t in v["tests"].as_array().into_iter().flatten().filter(|t| t["status"] == "failed") {
        let p = path_of(t);
        keys.push(target.to_owned());
        keys.extend(
            (1..p.len()).map(|k| format!("{target}\t{}", p.get(..k).unwrap_or_default().join(sep))),
        );
    }
    keys
}

/// `target`'s rows given its results `v` (`tests`' target form, null for none): its own, then while
/// it is in `open` its groups and tests, in result order; a level whose tests all go on into one
/// group is one row with it.
fn tree(target: &str, v: &Value, open: &HashSet<String>) -> Vec<TreeRow> {
    let tests: Vec<&Value> = v["tests"].as_array().into_iter().flatten().collect();
    let failed = tests.iter().filter(|t| t["status"] == "failed").count();
    let mut rows = vec![TreeRow {
        depth: 0,
        key: target.into(),
        label: target.into(),
        item: None,
        failed,
        total: tests.len(),
    }];
    if open.contains(target) {
        let tree = Tree {
            target,
            sep: v["sep"].as_str().unwrap_or("/"),
            open,
        };
        level(&tree, &tests, 0, 1, &mut rows);
    }
    rows
}

/// What each level of `tree` shares: the target its keys start with, the path separator, and the
/// open keys.
struct Tree<'tree> {
    target: &'tree str,
    sep: &'tree str,
    open: &'tree HashSet<String>,
}

/// `tree`'s rows for `tests`, which share their path up to `at`.
// ponytail: quadratic in a level's tests; index by path component if a suite of thousands shows
// lag.
fn level(tree: &Tree<'_>, tests: &[&Value], at: usize, depth: usize, rows: &mut Vec<TreeRow>) {
    let Tree { target, sep, open } = *tree;
    let mut names: Vec<&str> = vec![];
    for t in tests {
        if let Some(n) = path_of(t).get(at).filter(|n| !names.contains(n)) {
            names.push(n);
        }
    }
    for name in names {
        // A test named like a group (cargo's `foo` beside `foo::bar`) is a row of its own before
        // it.
        let (leaves, ms): (Vec<&Value>, Vec<&Value>) = tests
            .iter()
            .copied()
            .filter(|t| path_of(t).get(at) == Some(&name))
            .partition(|t| path_of(t).len() == at.saturating_add(1));
        for t in leaves {
            let failed = usize::from(t["status"] == "failed");
            let label = text_form(t["name"].as_str().unwrap_or(name));
            rows.push(TreeRow {
                depth,
                key: format!("{target}\t{}", path_of(t).join(sep)),
                label,
                item: Some(t.clone()),
                failed,
                total: 1,
            });
        }
        let Some(&first) = ms.first() else { continue };
        let failed = ms.iter().filter(|t| t["status"] == "failed").count();
        let p = path_of(first);
        let mut end = at;
        while ms.iter().all(|t| {
            let next = end.saturating_add(1);
            path_of(t).len() > end.saturating_add(2) && path_of(t).get(next) == p.get(next)
        }) {
            end = end.saturating_add(1);
        }
        let key = format!("{target}\t{}", p.get(..=end).unwrap_or_default().join(sep));
        let open_now = open.contains(&key);
        rows.push(TreeRow {
            depth,
            key,
            label: p.get(at..=end).unwrap_or_default().join(sep),
            item: None,
            failed,
            total: ms.len(),
        });
        if open_now {
            level(tree, &ms, end.saturating_add(1), depth.saturating_add(1), rows);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn the_test_tree_unfolds_only_what_holds_a_failure() {
        let t = |id: &str, status: &str| {
            let path: Vec<_> = id.split("::").collect();
            json!({"id": id, "path": path, "name": id.rsplit("::").next(), "status": status})
        };
        let v = json!({"sep": "::", "tests": [
            t("a::x::one", "failed"),
            t("a::x::two", "passed"),
            t("b::three", "passed"),
            t("b::four", "passed"),
            t("top", "passed")
        ]});
        let open: HashSet<String> = failing_groups("t", &v).into_iter().collect();
        let rows = tree("t", &v, &open);
        let shown: Vec<_> =
            rows.iter().map(|r| (r.depth, r.label.as_str(), r.failed, r.total)).collect();
        // `a` holds only `x`, so they are one row; `b` stays folded.
        assert_eq!(
            shown,
            [
                (0, "t", 1, 5),
                (1, "a::x", 1, 2),
                (2, "one", 1, 1),
                (2, "two", 0, 1),
                (1, "b", 0, 2),
                (1, "top", 0, 1)
            ]
        );
        assert_eq!(rows[2].item.as_ref().map(|test| &test["id"]), Some(&json!("a::x::one")));
        assert_eq!(tree("t", &v, &HashSet::new()).len(), 1, "a folded target is its row");
        assert_eq!(
            tree("t", &Value::Null, &open).iter().map(|r| r.total).collect::<Vec<_>>(),
            [0],
            "never run"
        );
        // A test whose path leads another's keeps a row of its own.
        let nested = json!({"sep": "::", "tests": [
            t("foo", "passed"),
            t("foo::bar", "failed"),
            t("foo::baz", "passed")
        ]});
        let nested_open: HashSet<String> = failing_groups("t", &nested).into_iter().collect();
        let nested_shown: Vec<_> = tree("t", &nested, &nested_open)
            .iter()
            .map(|r| (r.depth, r.label.clone(), r.item.is_some()))
            .collect();
        let want = [
            (0, "t", false),
            (1, "foo", true),
            (1, "foo", false),
            (2, "bar", true),
            (2, "baz", true),
        ]
        .map(|(d, l, is_test)| (d, l.to_owned(), is_test));
        assert_eq!(nested_shown, want);
        // What `r` and marks run: a test's id, a group's path with a trailing `sep`, nothing for
        // the target.
        let mut app = App::new(mpsc::channel().0, "/w".into());
        drop(app.results.insert("t".into(), ("r1".into(), nested.clone())));
        let ids: Vec<_> = tree("t", &nested, &nested_open).iter().map(|r| app.row_id(r)).collect();
        assert_eq!(
            ids,
            [
                None,
                Some("foo".into()),
                Some("foo::".into()),
                Some("foo::bar".into()),
                Some("foo::baz".into())
            ]
        );
    }
}

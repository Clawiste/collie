use super::fmt::{SEP, ago, secs, text, text_form};
use super::sidebar::badge;
use super::{Act, App, ContainerTab, Focus, TreeRow};
use crate::daemon::{At as _, now_ms};
use crate::request;
use ratatui_core::layout::Rect;
use ratatui_core::style::Stylize as _;
use ratatui_core::terminal::Frame;
use ratatui_core::text::{Line, Span};
use serde_json::{Value, json};
use std::cmp::Reverse;
use std::collections::HashSet;
use std::path::Path;

impl App {
    /// Whether the container shows the report: never on the problems tab; for a test run, `t`'s
    /// choice, else whether it ended with failures.
    pub(super) fn report_on(&self) -> bool {
        let Some(proc) = self.shown().filter(|proc| {
            self.container == ContainerTab::Process
                && (proc.at("kind") == "test" || !proc.at("tests").is_null())
        }) else {
            return false;
        };
        if self.logs_for.as_deref() == proc.at("id").as_str() {
            return false;
        }
        self.report.unwrap_or_else(|| {
            !proc.at("ended_at").is_null()
                && proc.at("tests").at("failed").as_u64().unwrap_or_default() > 0
        })
    }

    /// The shown run's failed tests, from `report_data`.
    pub(super) fn report_failures(&self) -> Vec<Value> {
        let Some((id, results)) = &self.report_data else {
            return vec![];
        };
        let tests = results["tests"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|_| self.proc_id.as_ref() == Some(id));
        tests.filter(|test| test["status"] == "failed").cloned().collect()
    }

    /// The failed test selected in the report, which `r` reruns.
    pub(super) fn report_failure(&self) -> Option<Value> {
        self.report_failures().get(self.report_sel?).cloned()
    }

    /// Fetches the shown process's results once it is an ended test run.
    pub(super) fn load_report(&mut self) {
        let Some(id) = self.proc_id.clone() else {
            return;
        };
        let ended_test = self.shown().is_some_and(|proc| {
            (proc["kind"] == "test" || !proc["tests"].is_null()) && !proc["ended_at"].is_null()
        });
        if !ended_test || self.report_data.as_ref().is_some_and(|(shown_id, _)| *shown_id == id) {
            return;
        }
        let results = request("tests", json!({"process": id})).unwrap_or_default();
        (self.report_data, self.report_sel) = (Some((id, results)), None);
    }

    /// Refetches a local test target's results once a newer run of it has ended, unfolding the
    /// groups that now hold a failure.
    pub(super) fn refresh_tests(&mut self) {
        for target in self.local.iter().filter(|target| target.kind == "test") {
            let dir = target.dir.to_string_lossy();
            let Some(newest) = self
                .runs
                .iter()
                .find(|run| {
                    text(&run["target"]) == target.name
                        && run["kind"] != "exec"
                        && text(&run["dir"]) == dir
                })
                .map(|run| text(&run["id"]).to_owned())
            else {
                continue;
            };
            if self.results.get(&target.name).is_some_and(|(id, _)| *id == newest) {
                continue;
            }
            let results =
                request("tests", json!({"target": target.name, "cwd": dir})).unwrap_or_default();
            self.open.extend(failing_groups(&target.name, &results));
            drop(self.results.insert(target.name.clone(), (newest, results)));
        }
    }

    /// What `run`'s `only` takes for a test's or group's row: the test's id, or the group's path
    /// and `sep` after it (`tests::`, `SumTests/Outer/`). None for a target's row.
    pub(super) fn row_id(&self, row: &TreeRow) -> Option<String> {
        if let Some(test) = &row.item {
            return test["id"].as_str().map(String::from);
        }
        let (target, path) = row.key.split_once('\t')?;
        let sep = self
            .results
            .get(target)
            .and_then(|(_, results)| results["sep"].as_str())
            .unwrap_or("/");
        Some(format!("{path}{sep}"))
    }

    /// The marked tests and groups of the target shown on the right.
    pub(super) fn marked(&self) -> Vec<String> {
        let Some(it) = self.current() else {
            return vec![];
        };
        self.marks
            .iter()
            .filter_map(|mark| mark.strip_prefix(&format!("{}\t", it.name)))
            .map(String::from)
            .collect()
    }

    /// The shown run's failed tests' ids, for `F`.
    pub(super) fn failed_ids(&self) -> Vec<String> {
        self.report_failures()
            .iter()
            .filter_map(|test| test["id"].as_str().map(String::from))
            .collect()
    }

    /// The tests tab's rows: each local test target's `tree`.
    pub(super) fn tree_rows(&self) -> Vec<TreeRow> {
        let null = Value::Null;
        let targets = self.local.iter().filter(|target| target.kind == "test");
        targets
            .flat_map(|target| {
                tree(
                    &target.name,
                    self.results.get(&target.name).map_or(&null, |(_, results)| results),
                    &self.open,
                )
            })
            .collect()
    }

    /// Each local test target and, unfolded, its groups and tests from its ended runs; a target's
    /// results dim while it runs again and after a build that failed (stale). The window follows
    /// the selection.
    pub(super) fn draw_tests(&mut self, frame: &mut Frame<'_>, inner: Rect) {
        let rows = self.tree_rows();
        if rows.is_empty() {
            frame.render_widget(
                Line::from(" no test targets here").dim(),
                Rect { height: 1.min(inner.height), ..inner },
            );
            return;
        }
        self.test_sel = self.test_sel.min(rows.len().saturating_sub(1));
        let (height, w) = (usize::from(inner.height), usize::from(inner.width));
        let first = self.test_sel.saturating_add(1).saturating_sub(height);
        let focused = self.focus == Focus::Tests;
        let mut dim = false;
        for (index, row) in rows.iter().enumerate() {
            let status = self.test_status(row, &mut dim);
            if index < first || index >= first.saturating_add(height) {
                continue;
            }
            let arrow = match (&row.item, self.open.contains(&row.key)) {
                (Some(_), _) => "  ",
                (None, true) => "\u{25be} ",
                (None, false) => "\u{25b8} ",
            };
            let indent = "  ".repeat(row.depth);
            let target = row.key.split('\t').next().unwrap_or_default();
            let slot = match self.row_id(row) {
                Some(id) if row.depth > 0 => {
                    if self.marks.contains(&format!("{target}\t{id}")) {
                        "\u{25cf}"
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
                row.label.chars().take(room.saturating_sub(1)).chain(['\u{2026}']).collect()
            } else {
                row.label.clone()
            };
            let rect = Rect::new(
                inner.x,
                inner
                    .y
                    .saturating_add(u16::try_from(index.saturating_sub(first)).unwrap_or(u16::MAX)),
                inner.width,
                1,
            );
            let line = Line::from(format!("{lead}{label}"));
            let styled = if dim && row.depth > 0 { line.dim() } else { line };
            frame.render_widget(
                if focused && index == self.test_sel {
                    styled.reversed()
                } else {
                    styled
                },
                rect,
            );
            frame.render_widget(Line::from(status).right_aligned(), rect);
            self.hits.push((rect, Act::Test(index)));
            if !slot.is_empty() {
                self.hits.push((
                    Rect {
                        x: rect.x.saturating_add(u16::try_from(indent.len()).unwrap_or(u16::MAX)),
                        width: 1,
                        ..rect
                    },
                    Act::Check(index),
                ));
            }
        }
    }

    /// A tests-tab row's status on its right; a target's row sets `dim` for its tests' rows:
    /// running again, or stale.
    fn test_status(&self, row: &TreeRow, dim: &mut bool) -> Span<'static> {
        match &row.item {
            Some(test) => {
                let took = test["duration_ms"]
                    .as_u64()
                    .map_or(String::new(), |ms| format!(" {}", secs(ms)));
                match text(&test["status"]) {
                    "passed" => format!("\u{2713}{took}").green(),
                    "skipped" => "\u{2298}".dim(),
                    _ => format!("\u{2717}{took}").red(),
                }
            }
            None if row.depth > 0 => match row.failed {
                0 => format!("\u{2713} {}", row.total).green(),
                n => format!("\u{2717} {n}/{}", row.total).red(),
            },
            None => {
                let it = self.items.iter().find(|i| i.name == row.key);
                let current = it.and_then(|i| self.proc_of(i));
                let newest = self
                    .results
                    .get(&row.key)
                    .and_then(|(id, _)| self.runs.iter().find(|run| text(&run["id"]) == id));
                let live = current.is_some_and(|proc| proc["ended_at"].is_null());
                let stale = newest.is_some_and(|run| run["stage"] == "unbuilt");
                *dim = live || stale;
                match (live, row.total, row.failed) {
                    (true, ..) => "\u{27f3}".yellow(),
                    (false, 0, _) if newest.is_none() => format!("not run{SEP}r to run all").dim(),
                    (false, 0, _) => current.map_or_else(|| "".into(), badge),
                    (false, n, 0) => {
                        format!("\u{2713} {n}{}", if stale { " (stale)" } else { "" }).green()
                    }
                    (false, n, x) => {
                        format!("\u{2717} {x}/{n}{}", if stale { " (stale)" } else { "" }).red()
                    }
                }
            }
        }
    }

    /// The shown test run's report inside the container: its totals (live while it runs), its
    /// failures (each opens its logs), and its slowest tests when it has durations. The window
    /// follows the selected failure.
    pub(super) fn draw_report(&mut self, frame: &mut Frame<'_>, inner: Rect) {
        let Some(proc) = self.shown().cloned() else {
            return;
        };
        let focused = self.focus == Focus::Logs;
        self.page = usize::from(inner.height);
        let (id, tests, now) = (text(proc.at("id")).to_owned(), proc.at("tests"), now_ms());
        let n = |key: &str| tests[key].as_u64().unwrap_or_default();
        let since = proc.at("since").as_u64().unwrap_or(now);
        let mut rows: Vec<(Line<'static>, Option<Act>)> = vec![];
        rows.push(match proc.at("ended_at").as_u64() {
            None => (
                format!(
                    "\u{27f3} {} done{SEP}{} failed so far{SEP}{}",
                    n("passed").saturating_add(n("failed")),
                    n("failed"),
                    ago(now.saturating_sub(since))
                )
                .yellow()
                .into(),
                None,
            ),
            Some(_) if proc.at("stage") == "unbuilt" => (
                Line::from("build failed \u{2014} enter for its errors").red(),
                Some(Act::Failure(id.clone(), None)),
            ),
            Some(_) if tests.is_null() => {
                (Line::from("no test results: see the logs (t)").dim(), None)
            }
            Some(end) => {
                let took = tests["duration_ms"]
                    .as_u64()
                    .map_or(String::new(), |ms| format!("{SEP}{}", secs(ms)));
                let ended = format!("{took}{SEP}ended {} ago", ago(now.saturating_sub(end)));
                (
                    Line::from(vec![
                        format!("\u{2717} {}  ", n("failed")).red(),
                        format!("\u{2713} {}  ", n("passed")).green(),
                        format!("\u{2298} {}", n("skipped")).dim(),
                        ended.dim(),
                    ]),
                    None,
                )
            }
        });
        let failures = self.report_failures();
        self.report_sel = self.report_sel.map(|sel| sel.min(failures.len().saturating_sub(1)));
        let at = self.failure_rows(&failures, focused, &mut rows);
        let mut timed: Vec<&Value> = self
            .report_data
            .iter()
            .filter(|(run_id, _)| *run_id == id)
            .flat_map(|(_, results)| results["tests"].as_array().into_iter().flatten())
            .filter(|test| test["duration_ms"].is_u64())
            .collect();
        if !timed.is_empty() {
            timed.sort_by_key(|test| Reverse(test["duration_ms"].as_u64()));
            rows.push((Line::from("slowest").dim().italic(), None));
            for test in timed.into_iter().take(5) {
                rows.push((
                    Line::from(format!(
                        "  {:>7}  {}",
                        secs(test["duration_ms"].as_u64().unwrap_or_default()),
                        text_form(text(&test["name"]))
                    ))
                    .dim(),
                    None,
                ));
            }
        }
        let height = usize::from(inner.height);
        let first = at.saturating_add(1).saturating_sub(height);
        for (index, (line, act)) in rows.into_iter().enumerate().skip(first).take(height) {
            let rect = Rect::new(
                inner.x,
                inner
                    .y
                    .saturating_add(u16::try_from(index.saturating_sub(first)).unwrap_or(u16::MAX)),
                inner.width,
                1,
            );
            frame.render_widget(line, rect);
            if let Some(hit) = act {
                self.hits.push((rect, hit));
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
        for (i, test) in failures.iter().enumerate() {
            let fl = &test["failure"];
            let open = Some(Act::Failure(
                text(&test["process"]).into(),
                fl["cursor"].as_str().map(String::from),
            ));
            let took = test["duration_ms"]
                .as_u64()
                .map_or(String::new(), |ms| format!("  {}", secs(ms)));
            if Some(i) == self.report_sel {
                at = rows.len().saturating_add(1);
            }
            let name = Line::from(vec![
                format!("\u{2717} {}", text_form(text(&test["name"]))).red(),
                took.dim(),
            ]);
            rows.push((
                if focused && Some(i) == self.report_sel {
                    name.reversed()
                } else {
                    name
                },
                open.clone(),
            ));
            let line = fl["line"].as_u64().map_or(String::new(), |num| format!(":{num}"));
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

fn path_of(test: &Value) -> Vec<&str> {
    test["path"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect()
}

/// The group keys (`TreeRow::key`) above each failed test in `target`'s `results`, the target's
/// own included.
fn failing_groups(target: &str, results: &Value) -> Vec<String> {
    let sep = results["sep"].as_str().unwrap_or("/");
    let mut keys = vec![];
    for test in results["tests"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|test| test["status"] == "failed")
    {
        let path = path_of(test);
        keys.push(target.to_owned());
        keys.extend(
            (1..path.len()).map(|depth| {
                format!("{target}\t{}", path.get(..depth).unwrap_or_default().join(sep))
            }),
        );
    }
    keys
}

/// `target`'s rows given its `results` (`tests`' target form, null for none): its own, then while
/// it is in `open` its groups and tests, in result order; a level whose tests all go on into one
/// group is one row with it.
fn tree(target: &str, results: &Value, open: &HashSet<String>) -> Vec<TreeRow> {
    let tests: Vec<&Value> = results["tests"].as_array().into_iter().flatten().collect();
    let failed = tests.iter().filter(|test| test["status"] == "failed").count();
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
            sep: results["sep"].as_str().unwrap_or("/"),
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
    for test in tests {
        if let Some(n) = path_of(test).get(at).filter(|n| !names.contains(n)) {
            names.push(n);
        }
    }
    for name in names {
        // A test named like a group (cargo's `foo` beside `foo::bar`) is a row of its own before
        // it.
        let (leaves, ms): (Vec<&Value>, Vec<&Value>) = tests
            .iter()
            .copied()
            .filter(|test| path_of(test).get(at) == Some(&name))
            .partition(|test| path_of(test).len() == at.saturating_add(1));
        for test in leaves {
            let failed = usize::from(test["status"] == "failed");
            let label = text_form(test["name"].as_str().unwrap_or(name));
            rows.push(TreeRow {
                depth,
                key: format!("{target}\t{}", path_of(test).join(sep)),
                label,
                item: Some(test.clone()),
                failed,
                total: 1,
            });
        }
        let Some(&first) = ms.first() else { continue };
        let failed = ms.iter().filter(|test| test["status"] == "failed").count();
        let path = path_of(first);
        let mut end = at;
        while ms.iter().all(|test| {
            let next = end.saturating_add(1);
            path_of(test).len() > end.saturating_add(2) && path_of(test).get(next) == path.get(next)
        }) {
            end = end.saturating_add(1);
        }
        let key = format!("{target}\t{}", path.get(..=end).unwrap_or_default().join(sep));
        let open_now = open.contains(&key);
        rows.push(TreeRow {
            depth,
            key,
            label: path.get(at..=end).unwrap_or_default().join(sep),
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
        let make_test = |id: &str, status: &str| {
            let path: Vec<_> = id.split("::").collect();
            json!({"id": id, "path": path, "name": id.rsplit("::").next(), "status": status})
        };
        let results = json!({"sep": "::", "tests": [
            make_test("a::x::one", "failed"),
            make_test("a::x::two", "passed"),
            make_test("b::three", "passed"),
            make_test("b::four", "passed"),
            make_test("top", "passed")
        ]});
        let open: HashSet<String> = failing_groups("t", &results).into_iter().collect();
        let rows = tree("t", &results, &open);
        let shown: Vec<_> = rows
            .iter()
            .map(|row| (row.depth, row.label.as_str(), row.failed, row.total))
            .collect();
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
        assert_eq!(tree("t", &results, &HashSet::new()).len(), 1, "a folded target is its row");
        assert_eq!(
            tree("t", &Value::Null, &open).iter().map(|row| row.total).collect::<Vec<_>>(),
            [0],
            "never run"
        );
        // A test whose path leads another's keeps a row of its own.
        let nested = json!({"sep": "::", "tests": [
            make_test("foo", "passed"),
            make_test("foo::bar", "failed"),
            make_test("foo::baz", "passed")
        ]});
        let nested_open: HashSet<String> = failing_groups("t", &nested).into_iter().collect();
        let nested_shown: Vec<_> = tree("t", &nested, &nested_open)
            .iter()
            .map(|row| (row.depth, row.label.clone(), row.item.is_some()))
            .collect();
        let want = [
            (0, "t", false),
            (1, "foo", true),
            (1, "foo", false),
            (2, "bar", true),
            (2, "baz", true),
        ]
        .map(|(depth, label, is_test)| (depth, label.to_owned(), is_test));
        assert_eq!(nested_shown, want);
        // What `r` and marks run: a test's id, a group's path with a trailing `sep`, nothing for
        // the target.
        let mut app = App::new(mpsc::channel().0, "/w".into());
        drop(app.results.insert("t".into(), ("r1".into(), nested.clone())));
        let ids: Vec<_> =
            tree("t", &nested, &nested_open).iter().map(|row| app.row_id(row)).collect();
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

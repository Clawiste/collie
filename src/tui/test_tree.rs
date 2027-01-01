use super::fmt::{SEP, ago, secs, text, text_form};
use super::loads::failure_of;
use super::{
    Act, App, ContainerTab, Focus, LOADING_AFTER, LogLoad, OnFailure, Results, TestRow, TestRows,
    TreeRow,
};
use crate::daemon::{At as _, now_ms};
use ratatui_core::layout::Rect;
use ratatui_core::style::Stylize as _;
use ratatui_core::terminal::Frame;
use ratatui_core::text::{Line, Span};
use serde_json::{Value, json};
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::rc::Rc;
use std::time::Instant;

impl App {
    /// Whether the container has a tests tab: the target or the run on show has tests.
    pub(super) fn has_tests(&self) -> bool {
        self.shown()
            .is_some_and(|proc| proc["kind"] == "test" || !proc["tests"].is_null())
            || self.current().is_some_and(|it| {
                self.test_targets
                    .iter()
                    .any(|target| target.name == it.name && target.dir == it.dir)
            })
    }

    /// The results on the tests tab, and whether they are the shown run's own: an ended test run
    /// gives its own, else they are the target's newest (null for none).
    pub(super) fn test_results(&self) -> (&Value, bool) {
        let (found, own) = self.found_results();
        (found.map_or(&Value::Null, |results| results), own)
    }

    /// `test_results` as they are stored; None for none.
    fn found_results(&self) -> (Option<&Rc<Value>>, bool) {
        if let Some(results) = self.shown_report().and_then(Results::shown)
            && !results["tests"].is_null()
        {
            return (Some(results), true);
        }
        (self.newest_results().and_then(Results::shown), false)
    }

    fn shown_report(&self) -> Option<&Results> {
        let (id, results) = self.report_data.as_ref()?;
        (self.log_id() == Some(id)).then_some(results)
    }

    fn newest_results(&self) -> Option<&Results> {
        let it = self.current().filter(|it| it.local)?;
        self.results.get(&it.name).map(|(_, results)| results)
    }

    /// What the tests tab says about results that aren't there yet or didn't load; `blank`: it has
    /// none to show meanwhile.
    fn results_missing(&self, blank: bool) -> Option<String> {
        let loading = |since: Instant| {
            let said = if since.elapsed() < LOADING_AFTER {
                ""
            } else {
                "loading\u{2026}"
            };
            blank.then(|| said.to_owned())
        };
        let missing = |results: &Results| match (results.why(), results) {
            (Some(why), _) => Some(format!("results not loaded: {why}")),
            (None, Results::Loading { since, .. }) => loading(*since),
            (None, Results::Loaded(_) | Results::Failed { .. }) => None,
        };
        let report = self.shown_report();
        let own = match self.log.as_ref().map(|log| &log.load) {
            // `load_report` asks once the log is there.
            Some(LogLoad::Loading { since, .. }) if report.is_none() && self.ended_test() => {
                loading(*since)
            }
            Some(
                LogLoad::Loading { .. }
                | LogLoad::Loaded { .. }
                | LogLoad::Cut
                | LogLoad::Failed { .. },
            )
            | None => report.and_then(missing),
        };
        let own_shown = self.found_results().1;
        own.or_else(|| self.newest_results().filter(|_| !own_shown).and_then(missing))
    }

    fn ended_test(&self) -> bool {
        self.shown().is_some_and(|proc| {
            (proc["kind"] == "test" || !proc["tests"].is_null()) && !proc["ended_at"].is_null()
        })
    }

    /// The tests tab's rows a selection moves through: the failed tests, then the tree. The last
    /// ones again until the target, its results or an open group changes (`TestRows`).
    pub(super) fn test_rows(&self) -> Rc<[(TestRow, TreeRow)]> {
        let Some(it) = self.current() else {
            return Rc::default();
        };
        let (found, _) = self.found_results();
        if let Some(built) = &*self.tests_built.borrow()
            && built.target == it.name
            && built.results.as_ref().map(Rc::as_ptr) == found.map(Rc::as_ptr)
            && built.open == self.open
        {
            return Rc::clone(&built.rows);
        }
        let results = found.map_or(&Value::Null, |results| results);
        let sep = results["sep"].as_str().unwrap_or("/");
        let nth = |seen: &mut HashMap<String, usize>, key: &str| {
            let count = seen.entry(key.to_owned()).or_default();
            *count = count.saturating_add(1);
            *count
        };
        let (mut listed, mut in_tree) = (HashMap::new(), HashMap::new());
        let failures = results["tests"].as_array().into_iter().flatten().filter_map(|test| {
            let key = format!("{}\t{}", it.name, path_of(test).join(sep));
            let which = nth(&mut listed, &key);
            (test["status"] == "failed").then(|| {
                let row = TreeRow {
                    depth: 0,
                    key: key.clone(),
                    label: full_name(test, sep),
                    item: Some(test.clone()),
                    failed: 1,
                    total: 1,
                };
                (TestRow::Failure(key, which), row)
            })
        });
        let all = tree(&it.name, results, &self.open).into_iter().map(|row| {
            let key = row.key.clone();
            (
                if row.item.is_some() {
                    let which = nth(&mut in_tree, &key);
                    TestRow::Test(key, which)
                } else {
                    TestRow::Group(key)
                },
                row,
            )
        });
        let rows: Rc<[(TestRow, TreeRow)]> = failures.chain(all).collect();
        *self.tests_built.borrow_mut() = Some(TestRows {
            target: it.name.clone(),
            results: found.map(Rc::clone),
            open: self.open.clone(),
            rows: Rc::clone(&rows),
        });
        rows
    }

    /// The selected row's place in `rows`; None before the person moves into them, or once it is
    /// gone.
    pub(super) fn test_at(&self, rows: &[(TestRow, TreeRow)]) -> Option<usize> {
        rows.iter().position(|(row, _)| Some(row) == self.test_sel.as_ref())
    }

    /// What `r` runs, in the words its button and the bottom line show, and the tests that takes
    /// (none: the whole target): the marked ones, else the row selected in the tests tab, else the
    /// target. None for a `collie exec` command, and while `r` would be refused.
    pub(super) fn r_runs(&self) -> Option<(String, Vec<String>)> {
        if self.shown_exec() || self.current().is_some_and(|it| self.hides_live_run(&it)) {
            return None;
        }
        let (restarts, marked) = (self.r_restarts(), self.marked());
        if !marked.is_empty() {
            let verb = if restarts { "restart with" } else { "run" };
            return Some((format!("{verb} {} marked", marked.len()), marked));
        }
        if self.focus == Focus::Logs
            && self.container == ContainerTab::Tests
            && self.test_sel.is_some()
        {
            let rows = self.test_rows();
            let found = self.test_at(&rows).and_then(|at| rows.get(at));
            if let Some(id) = found.and_then(|(_, row)| self.row_id(row)) {
                return Some((
                    if restarts { "restart with it" } else { "rerun it" }.into(),
                    vec![id],
                ));
            }
        }
        let builds = self.current().is_some_and(|it| self.only_builds(&it));
        let whole = match (restarts, builds) {
            (true, _) => "restart",
            (false, true) => "build",
            (false, false) => "run",
        };
        Some((whole.into(), vec![]))
    }

    /// The tests that `F` reruns: the failed ones on the tests tab. None while the shown run is
    /// live, for a `collie exec` command, or while `F` would be refused.
    pub(super) fn f_reruns(&self) -> Vec<String> {
        let hides = self.current().is_some_and(|it| self.hides_live_run(&it));
        if self.live() || self.shown_exec() || hides {
            vec![]
        } else {
            self.failed_ids()
        }
    }

    /// What enter opens on the tests tab: the selected test's failure; with nothing selected, the
    /// errors of a shown run that wasn't built, else the first failure. A failure of another run
    /// than the shown one only says so.
    pub(super) fn enter_opens(&self, rows: &[(TestRow, TreeRow)]) -> Option<Act> {
        if let Some((_, row)) = self.test_at(rows).and_then(|at| rows.get(at)) {
            return row.item.as_ref().filter(|test| test["status"] == "failed").map(failure_act);
        }
        self.shown()
            .filter(|proc| proc["stage"] == "unbuilt" && !proc["ended_at"].is_null())
            .map(|proc| Act::Failure(text(&proc["id"]).into(), None))
            .or_else(|| {
                let (name, row) = rows.first()?;
                let failure = row.item.as_ref().filter(|_| matches!(name, TestRow::Failure(..)));
                failure.map(failure_act)
            })
    }

    /// Asks for the shown process's results once it is an ended test run and its log was answered,
    /// so that moving through runs asks for few. Its failures then replace its logs on show, unless
    /// the person chose the logs or jumped to this one.
    pub(super) fn load_report(&mut self) {
        let Some(log) = self.log.as_ref().filter(|_| self.ended_test()) else {
            return;
        };
        let settled = match self.shown_report() {
            Some(Results::Failed { failure, .. }) => !failure.again,
            Some(Results::Loading { .. } | Results::Loaded(_)) => true,
            None => false,
        };
        if settled || matches!(log.load, LogLoad::Loading { .. }) {
            return;
        }
        let id = log.id.clone();
        let asked = Results::Loading {
            since: Instant::now(),
            former: None,
            why: self.shown_report().and_then(Results::why).cloned(),
        };
        self.report_data = Some((id.clone(), asked));
        self.ask("tests", json!({"process": id}), json!({"run": id}));
    }

    /// `on_event` for an answer to `load_report` or, naming a `target`, to `refresh_tests`.
    pub(super) fn on_tests(&mut self, frame: &Value) {
        let run = text(frame.at("run"));
        let target = frame.at("target").as_str();
        let waiting = match target {
            Some(name) => self.results.get_mut(name),
            None => self.report_data.as_mut(),
        };
        let Some((_, results @ Results::Loading { .. })) = waiting.filter(|(id, _)| id == run)
        else {
            return;
        };
        *results = match failure_of(frame) {
            None => Results::Loaded(Rc::new(frame.at("data").clone())),
            Some(_) if frame.at("code") == "not_found" => Results::Loaded(Rc::default()),
            Some(failure) => Results::Failed {
                failure,
                former: results.shown().cloned(),
            },
        };
        let loaded = matches!(results, Results::Loaded(_));
        let failed = self.shown().and_then(|proc| proc.at("tests").at("failed").as_u64());
        if loaded
            && target.is_none()
            && self.log.as_ref().is_some_and(|log| log.id == run && !log.jumped)
            && failed > Some(0)
            && self.container == ContainerTab::Logs
            && self.on_failure == OnFailure::OpenTests
        {
            self.container = ContainerTab::Tests;
        }
    }

    /// Asks for a local test target's results again once a newer run of it has ended.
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
            let known = self.results.get(&target.name);
            let settled = known.is_some_and(|(id, results)| {
                *id == newest
                    && !matches!(results, Results::Failed { failure, .. } if failure.again)
            });
            if settled {
                continue;
            }
            let asked = Results::Loading {
                since: Instant::now(),
                former: known.and_then(|(_, results)| results.shown()).cloned(),
                why: known
                    .filter(|(id, _)| *id == newest)
                    .and_then(|(_, results)| results.why())
                    .cloned(),
            };
            let about = json!({"run": newest, "target": target.name});
            drop(self.results.insert(target.name.clone(), (newest, asked)));
            self.ask("tests", json!({"target": target.name, "cwd": dir}), about);
        }
    }

    /// What `run`'s `only` takes for a test's or group's row: the test's id, or the group's path
    /// and `sep` after it (`tests::`, `SumTests/Outer/`).
    pub(super) fn row_id(&self, row: &TreeRow) -> Option<String> {
        if let Some(test) = &row.item {
            return test["id"].as_str().map(String::from);
        }
        let (_, path) = row.key.split_once('\t')?;
        Some(format!("{path}{}", self.test_results().0["sep"].as_str().unwrap_or("/")))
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

    /// The ids of the failed tests on the tests tab.
    pub(super) fn failed_ids(&self) -> Vec<String> {
        self.test_results().0["tests"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|test| test["status"] == "failed")
            .filter_map(|test| test["id"].as_str().map(String::from))
            .collect()
    }

    /// The tests of the target on show: the run's counts, the failed tests with why they failed
    /// (each opens its logs), every test in a tree, and the slowest. Results from another run than
    /// the shown one are dim. The window follows the selection.
    pub(super) fn draw_tests(&mut self, frame: &mut Frame<'_>, inner: Rect) {
        self.page = usize::from(inner.height);
        let rows = self.test_rows();
        let selected = self.test_at(&rows);
        let (results, own) = self.test_results();
        let other = !own && !rows.is_empty() && self.shown().is_some();
        let sep = results["sep"].as_str().unwrap_or("/");
        let mut missing = self.results_missing(rows.is_empty());
        let (counts, counts_act) = self.test_counts(selected.is_none(), &mut missing);
        let note = match (other, missing) {
            (true, Some(why)) => format!("from another run{SEP}{why}"),
            (true, None) => "from another run:".into(),
            (false, why) => why.unwrap_or_default(),
        };
        let mut lines = vec![
            (counts, counts_act, None),
            (Line::from(note).dim(), None, None),
        ];
        let mut at = 0;
        let dir = self.current().map(|it| it.dir).unwrap_or_default();
        let failures = rows.iter().filter(|(name, _)| matches!(name, TestRow::Failure(..))).count();
        for (index, (name, row)) in rows.iter().enumerate() {
            if index == failures {
                if failures > 0 {
                    lines.push((Line::default(), None, None));
                }
                lines.push((Line::from("all tests").dim(), None, None));
            }
            let failed = row.item.as_ref().filter(|_| index < failures);
            if selected == Some(index) {
                at = lines.len().saturating_add(usize::from(failed.is_some()));
            }
            let line = self.test_line(row, failed.is_some(), usize::from(inner.width));
            let lit = selected == Some(index) && self.focus == Focus::Logs;
            lines.push((
                if lit { line.reversed() } else { line },
                Some(failed.map_or_else(|| Act::Test(name.clone()), failure_act)),
                Some((row.depth.saturating_mul(2).saturating_add(1), Act::Check(name.clone()))),
            ));
            if let Some(test) = failed {
                let failure = &test["failure"];
                let num = failure["line"].as_u64().map_or(String::new(), |num| format!(":{num}"));
                let place = failure["file"].as_str().map_or(String::new(), |file| {
                    let path = Path::new(file);
                    let shown = match path.strip_prefix(&dir) {
                        Ok(inside) => inside,
                        Err(_) if path.is_relative() => path,
                        Err(_) => Path::new(path.file_name().unwrap_or_default()),
                    };
                    format!("{}{num} ", shown.display())
                });
                let message = text_form(text(&failure["message"])).replace('\n', " ");
                let why = Line::from(vec!["    ".into(), place.dim(), message.into()]);
                lines.push((why, Some(failure_act(test)), None));
            }
        }
        let mut timed: Vec<&Value> = results["tests"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|test| test["duration_ms"].is_u64())
            .collect();
        if !timed.is_empty() {
            timed.sort_by_key(|test| Reverse(test["duration_ms"].as_u64()));
            lines.push((Line::default(), None, None));
            lines.push((Line::from("slowest").dim(), None, None));
            for test in timed.into_iter().take(5) {
                let took = secs(test["duration_ms"].as_u64().unwrap_or_default());
                let line = vec![format!("{took:>6}  ").dim(), full_name(test, sep).into()];
                lines.push((line.into(), None, None));
            }
        }
        let height = usize::from(inner.height);
        let first = if selected.is_some_and(|index| index.saturating_add(1) == rows.len()) {
            lines.len().saturating_sub(height).min(at)
        } else {
            at.saturating_add(1).saturating_sub(height)
        };
        for (line_y, (index, (line, act, mark))) in
            (inner.y..inner.bottom()).zip(lines.into_iter().enumerate().skip(first))
        {
            let rect = Rect::new(inner.x, line_y, inner.width, 1);
            frame.render_widget(if other && index > 0 { line.dim() } else { line }, rect);
            self.hits.extend(act.map(|hit| (rect, hit)));
            self.hits.extend(mark.map(|(column, check)| {
                let left = rect.x.saturating_add(u16::try_from(column).unwrap_or(u16::MAX));
                (Rect::new(left, line_y, 1, 1), check)
            }));
        }
    }

    /// The tests tab's first line, and what a click on it does: the counts of the run on show, live
    /// while it runs, or why it has none; without a run, of the newest results. `unselected`: no
    /// row is selected, so enter opens a failed build's errors. Takes `missing` (`results_missing`)
    /// to say that instead of that there are no results.
    fn test_counts(
        &self,
        unselected: bool,
        missing: &mut Option<String>,
    ) -> (Line<'static>, Option<Act>) {
        let results = self.test_results().0;
        let (proc, now) = (self.shown().unwrap_or(&Value::Null), now_ms());
        let tests = &proc["tests"];
        let count = |key: &str| {
            if proc.is_null() {
                let all = results["tests"].as_array().into_iter().flatten();
                all.filter(|test| test["status"] == key).count()
            } else {
                usize::try_from(tests[key].as_u64().unwrap_or_default()).unwrap_or(usize::MAX)
            }
        };
        let (failed, passed) = (count("failed"), count("passed"));
        if proc.is_null() && results["tests"].is_null() {
            let line = missing.take().unwrap_or_else(|| format!("not run{SEP}r to run all"));
            return (Line::from(line).dim(), None);
        }
        if !proc.is_null() && proc["ended_at"].is_null() {
            let line = format!(
                "\u{27f3} {} done{SEP}{failed} failed so far{SEP}{}",
                passed.saturating_add(failed),
                ago(now.saturating_sub(proc["since"].as_u64().unwrap_or(now)))
            );
            return (Line::from(line).yellow(), None);
        }
        if proc["stage"] == "unbuilt" {
            let line = if unselected && self.focus == Focus::Logs {
                "build failed \u{2014} enter for its errors"
            } else {
                "build failed: see the logs (t)"
            };
            return (Line::from(line).red(), Some(Act::Failure(text(&proc["id"]).into(), None)));
        }
        if !proc.is_null() && tests.is_null() {
            let none = || "no test results: see the logs (t)".into();
            return (Line::from(missing.take().unwrap_or_else(none)).dim(), None);
        }
        let failed_text = format!("\u{2717} {failed} failed  ");
        let line = Line::from(vec![
            if failed > 0 {
                failed_text.red()
            } else {
                failed_text.dim()
            },
            format!("\u{2713} {passed}  ").green(),
            format!("\u{2298} {}", count("skipped")).dim(),
            tests["duration_ms"]
                .as_u64()
                .map_or(String::new(), |ms| format!("  {}", secs(ms)))
                .dim(),
        ]);
        (line, None)
    }

    /// A row of the tests tab: a test's result or a group's fold, its mark, its name (in full on a
    /// `failure`), and what it took or its group's count.
    fn test_line(&self, row: &TreeRow, failure: bool, width: usize) -> Line<'static> {
        let glyph = match &row.item {
            Some(test) => match text(&test["status"]) {
                "passed" => "\u{2713}".green(),
                "skipped" => "\u{2298}".dim(),
                _ => "\u{2717}".red(),
            },
            None if self.open.contains(&row.key) => "\u{25be}".into(),
            None => "\u{25b8}".into(),
        };
        let target = row.key.split('\t').next().unwrap_or_default();
        let marked = self
            .row_id(row)
            .is_some_and(|id| self.marks.contains(&format!("{target}\t{id}")));
        let status: Span<'static> = match (&row.item, row.failed) {
            (Some(test), _) => test["duration_ms"]
                .as_u64()
                .map_or(String::new(), |ms| format!("  {}", secs(ms)))
                .dim(),
            (None, 0) => format!("  \u{2713} {}", row.total).green(),
            (None, failed) => format!("  \u{2717} {failed}/{}", row.total).red(),
        };
        let indent = "  ".repeat(row.depth);
        // ponytail: cuts a long name at its end, not its middle.
        let room = width
            .saturating_sub(indent.len().saturating_add(2))
            .saturating_sub(status.width());
        let label: String = if row.label.chars().count() > room {
            row.label.chars().take(room.saturating_sub(1)).chain(['\u{2026}']).collect()
        } else if failure {
            row.label.clone()
        } else {
            format!("{:<room$}", row.label)
        };
        let mark = if marked { "\u{25cf}" } else { " " };
        Line::from(vec![indent.into(), glyph, mark.into(), label.into(), status])
    }
}

/// Opens a failed `test` in the logs of the run it failed in.
pub(super) fn failure_act(test: &Value) -> Act {
    Act::Failure(
        text(&test["process"]).into(),
        test.at("failure").at("cursor").as_str().map(String::from),
    )
}

fn path_of(test: &Value) -> Vec<&str> {
    test["path"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect()
}

/// A test's name after its groups: some tools give only the last part as its `name`.
fn full_name(test: &Value, sep: &str) -> String {
    let (path, name) = (path_of(test), text(&test["name"]));
    let groups: String = path
        .split_last()
        .into_iter()
        .flat_map(|(_, above)| above.iter().flat_map(|group| [*group, sep]))
        .collect();
    if name.starts_with(&groups) {
        text_form(name)
    } else {
        text_form(&format!("{groups}{name}"))
    }
}

/// The groups and tests in `target`'s `results` (null for none), in result order, those in a group
/// only while it is in `open`; a level whose tests all go on into one group is one row with it.
fn tree(target: &str, results: &Value, open: &HashSet<String>) -> Vec<TreeRow> {
    let tests: Vec<&Value> = results["tests"].as_array().into_iter().flatten().collect();
    let mut rows = vec![];
    let tree = Tree {
        target,
        sep: results["sep"].as_str().unwrap_or("/"),
        open,
    };
    level(&tree, &tests, 0, 0, &mut rows);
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
            label: format!("{}{sep}", path.get(at..=end).unwrap_or_default().join(sep)),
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
    use super::super::testkit::loaded_results;
    use super::*;
    use crate::tui::Item;
    use ratatui_crossterm::crossterm::event::KeyCode;
    use std::sync::mpsc;

    #[test]
    fn the_test_tree_shows_the_tests_of_open_groups_only() {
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
        let open = HashSet::from(["t\ta::x".to_owned()]);
        let rows = tree("t", &results, &open);
        let shown: Vec<_> = rows
            .iter()
            .map(|row| (row.depth, row.label.as_str(), row.failed, row.total))
            .collect();
        // `a` holds only `x`, so they are one row; `b` stays folded.
        assert_eq!(
            shown,
            [
                (0, "a::x::", 1, 2),
                (1, "one", 1, 1),
                (1, "two", 0, 1),
                (0, "b::", 0, 2),
                (0, "top", 0, 1)
            ]
        );
        assert_eq!(rows[1].item.as_ref().map(|test| &test["id"]), Some(&json!("a::x::one")));
        assert_eq!(tree("t", &results, &HashSet::new()).len(), 3, "both groups folded");
        assert!(tree("t", &Value::Null, &open).is_empty(), "never run");
    }

    /// An app on target `t` with the open group `foo` and `tests`, by their ids and statuses.
    fn showing(tests: &[(&str, &str)]) -> App {
        let made: Vec<_> = tests
            .iter()
            .map(|(id, status)| {
                let path: Vec<_> = id.split("::").collect();
                json!({"id": id, "path": path, "name": path.last(), "status": status})
            })
            .collect();
        let mut app = App::new(mpsc::channel().0, "/w".into());
        app.sel = Some(Item {
            name: "t".into(),
            dir: "/w".into(),
            local: true,
        });
        (app.container, app.focus) = (ContainerTab::Tests, Focus::Logs);
        app.open = HashSet::from(["t\tfoo".to_owned()]);
        let results = json!({"sep": "::", "tests": made});
        drop(app.results.insert("t".into(), ("r1".into(), loaded_results(results))));
        app
    }

    const NESTED: [(&str, &str); 3] = [
        ("foo", "passed"),
        ("foo::bar", "failed"),
        ("foo::baz", "passed"),
    ];

    #[test]
    fn a_test_whose_path_leads_another_keeps_a_row_of_its_own() {
        let app = showing(&NESTED);
        let nested_shown: Vec<_> = tree("t", app.test_results().0, &app.open)
            .iter()
            .map(|row| (row.depth, row.label.clone(), row.item.is_some()))
            .collect();
        let want = [
            (0, "foo", true),
            (0, "foo::", false),
            (1, "bar", true),
            (1, "baz", true),
        ]
        .map(|(depth, label, is_test)| (depth, label.to_owned(), is_test));
        assert_eq!(nested_shown, want);
    }

    #[test]
    fn r_and_marks_run_a_test_by_its_id_and_a_group_by_its_path_and_separator() {
        let app = showing(&NESTED);
        let test_rows = app.test_rows();
        let ids: Vec<_> = test_rows.iter().filter_map(|(_, row)| app.row_id(row)).collect();
        assert_eq!(ids, ["foo::bar", "foo", "foo::", "foo::bar", "foo::baz"], "the failure first");
    }

    #[test]
    fn rows_that_share_a_key_are_selected_one_by_one() {
        let mut app = showing(&NESTED);
        let test_rows = app.test_rows();
        for (index, (row, _)) in test_rows.iter().enumerate() {
            app.test_sel = Some(row.clone());
            assert_eq!(app.test_at(&test_rows), Some(index), "a group, a test, its failure");
        }
    }

    #[test]
    fn down_and_up_pass_every_one_of_the_tests_that_share_an_id() {
        let mut app = showing(&[
            ("dup", "failed"),
            ("dup", "passed"),
            ("other", "passed"),
            ("dup", "failed"),
        ]);
        let results = app.test_results().0.clone();
        let count = app.test_rows().len();
        assert_eq!(count, 6, "two failures above the tree of four");
        for want in 0..count {
            _ = app.key(KeyCode::Down);
            let newest = ("r1".into(), loaded_results(results.clone()));
            drop(app.results.insert("t".into(), newest));
            assert_eq!(app.test_at(&app.test_rows()), Some(want), "down: the next row");
        }
        for want in (0..count.saturating_sub(1)).rev() {
            _ = app.key(KeyCode::Up);
            assert_eq!(app.test_at(&app.test_rows()), Some(want), "up: the row before");
        }
    }

    #[test]
    fn enter_opens_the_highlighted_one_of_the_failures_that_share_an_id() {
        let mut app = showing(&[]);
        let failure = |cursor: &str| {
            json!({"id": "dup", "path": ["dup"], "name": "dup", "status": "failed",
                "process": "r1", "failure": {"cursor": cursor}})
        };
        let results = json!({"sep": "::", "tests": [failure("c1"), failure("c2")]});
        drop(app.results.insert("t".into(), ("r1".into(), loaded_results(results))));
        let mut cursors = vec![];
        for _ in 0_i32..4_i32 {
            _ = app.key(KeyCode::Down);
            if let Some(Act::Failure(_, cursor)) = app.enter_opens(&app.test_rows()) {
                cursors.extend(cursor);
            }
        }
        assert_eq!(cursors, ["c1", "c2", "c1", "c2"], "the failures, then the tree's rows");
    }

    #[test]
    fn a_test_is_named_after_its_groups_once() {
        let short = json!({"name": "adds", "path": ["cart", "adds"]});
        let full = json!({"name": "cart::adds", "path": ["cart", "adds"]});
        assert_eq!(full_name(&short, "::"), "cart::adds");
        assert_eq!(full_name(&full, "::"), "cart::adds");
        assert_eq!(full_name(&json!({"name": "top", "path": ["top"]}), "::"), "top");
    }
}

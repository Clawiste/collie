use super::fmt::text;
use super::sidebar::dib_label;
use super::{
    Act, App, Col, ContainerTab, Expanded, Focus, HistoryLoad, Input, Item, OnFailure, RECENT_STEP,
    Recent, RunRow, RunSel, TOO_SHORT,
};
use crate::daemon::At as _;
use crate::eco::Level;
use serde_json::{Value, json};
use std::process::{Command, Stdio};

impl App {
    pub(super) fn act(&mut self, act: Act) {
        let item = self.current();
        match (act, item) {
            (Act::Show(id), _) => {
                (self.focus, self.run) = (Focus::Running, Some(id));
                self.sync_picked();
            }
            (Act::Recent | Act::Sidebar, _) if self.list_room < 3 => self.msg = TOO_SHORT.into(),
            (Act::Recent, _) => {
                let listed = |row| matches!(row, &RunRow::Folded(..) | &RunRow::Unfolded { .. });
                if !self.running.iter().any(listed) {
                    self.msg = if matches!(self.history_load, HistoryLoad::Loading { .. }) {
                        "still loading".into()
                    } else {
                        "no finished runs in this repository".into()
                    };
                    return;
                }
                self.recent = match self.recent {
                    Recent::Open(_) if self.sidebar => Recent::Folded,
                    Recent::Open(count) => Recent::Open(count),
                    Recent::Folded => Recent::Open(RECENT_STEP),
                };
                (self.recent_from, self.run_sel) = (None, RunSel::Shown);
                if self.recent != Recent::Folded {
                    (self.sidebar, self.focus) = (true, Focus::Running);
                    self.recent_from = Some(0);
                }
                self.rebuild_running();
                if let Err(err) = self.save_ui() {
                    self.msg = format!("couldn't save whether the recent runs show: {err}");
                }
            }
            (Act::Older, _) => {
                if let Recent::Open(count) = &mut self.recent {
                    self.recent_from = Some(count.saturating_add(1));
                    *count = count.saturating_add(RECENT_STEP);
                }
                self.run_sel = RunSel::Shown;
                self.rebuild_running();
            }
            (Act::Sidebar, _) => {
                self.sidebar = !self.sidebar;
                if !self.sidebar {
                    self.focus_on(Focus::Logs);
                }
                if let Err(err) = self.save_ui() {
                    self.msg = format!("couldn't save whether the running list shows: {err}");
                }
            }
            (tree_act @ (Act::Test(_) | Act::Check(_) | Act::View(_) | Act::Failure(..)), _) => {
                self.act_tree(tree_act);
            }
            (problems_act @ (Act::Problem(_) | Act::ProblemsNew(_) | Act::ProblemsKind(_)), _) => {
                self.act_problems(&problems_act);
            }
            (Act::Run(_), Some(it)) if self.shown_exec() => {
                self.msg =
                    format!("{} is a `collie exec` command: rerun it with collie exec", it.name);
            }
            (Act::Run(only), Some(it)) => self.run_target(it, only, false),
            (Act::Take(it, only), _) => self.run_target(it, only, true),
            (Act::Stop, Some(it)) => self.stop_target(&it),
            (Act::Open, Some(it)) => self.open_target(&it),
            (Act::Mark, _) => self.view.push(None),
            (Act::Level(level), _) => self.level = level,
            (Act::Source(source), _) => self.source = source,
            (dibs_act @ (Act::Lease(_) | Act::Release(_) | Act::Renew(_)), _) => {
                self.act_dibs(&dibs_act);
            }
            (Act::Cancel, _) => {
                self.prompt = None;
                self.input = None;
            }
            (Act::Toggle(i), _) => {
                if let Expanded::Rows(rows) = &mut self.expanded
                    && !rows.remove(&i)
                {
                    _ = rows.insert(i);
                }
            }
            (
                input_act @ (Act::Targets
                | Act::Pin(_)
                | Act::Edit(_)
                | Act::Pick(_)
                | Act::Runtime(_)
                | Act::Head(_)
                | Act::Slim(_)
                | Act::Meta(_)),
                _,
            ) => self.act_input(input_act),
            (Act::Cursor(n), _) => {
                self.focus = Focus::Logs;
                self.cursor = n;
                self.park_cursor();
            }
            (Act::Run(_) | Act::Stop | Act::Open, None) => {}
        }
    }

    /// `sync` after the user picked a process in the running block or the target list: another
    /// one's tests start with nothing selected, and one that `opens_tests` opens them, or its logs
    /// when the person chose those.
    fn sync_picked(&mut self) {
        (self.recent_from, self.run_sel) = (None, RunSel::Shown);
        let before = self.log_id().map(String::from);
        self.sync();
        if self.log_id() != before.as_deref() {
            self.test_sel = None;
        }
        if opens_tests(before.as_deref(), self.shown()) {
            self.container = match self.on_failure {
                OnFailure::OpenTests => ContainerTab::Tests,
                OnFailure::StayOnLogs => ContainerTab::Logs,
            };
        }
    }

    /// `act` for the container's tabs and its tests tab.
    fn act_tree(&mut self, act: Act) {
        match act {
            Act::Test(row) => (self.test_sel, self.focus) = (Some(row), Focus::Logs),
            Act::Check(name) => {
                self.act(Act::Test(name));
                let rows = self.test_rows();
                let Some((row, id)) = self
                    .test_at(&rows)
                    .and_then(|i| rows.get(i))
                    .and_then(|(_, found)| Some((found, self.row_id(found)?)))
                else {
                    return;
                };
                let target = format!("{}\t", row.key.split('\t').next().unwrap_or_default());
                self.marks.retain(|mark| mark.starts_with(&target));
                let key = format!("{target}{id}");
                if !self.marks.remove(&key) {
                    _ = self.marks.insert(key);
                }
            }
            Act::View(tab) => {
                if tab == ContainerTab::Tests && !self.has_tests() {
                    let name = self.current().map_or_else(|| "this worktree".into(), |it| it.name);
                    self.msg = format!("{name} has no tests");
                    return;
                }
                match tab {
                    ContainerTab::Tests => self.on_failure = OnFailure::OpenTests,
                    ContainerTab::Logs if self.has_tests() => {
                        self.on_failure = OnFailure::StayOnLogs;
                    }
                    ContainerTab::Problems { .. } if self.problems.is_null() => {
                        self.fetch_problems(false);
                    }
                    ContainerTab::Logs | ContainerTab::Problems { .. } => {}
                }
                self.container = tab;
                if tab != ContainerTab::Logs && self.focus != Focus::Logs {
                    self.focus_on(Focus::Logs);
                }
            }
            Act::Failure(id, _) if self.log_id() != Some(&id) => {
                self.msg =
                    "it failed in another run: open that one from the recent runs (3)".into();
            }
            Act::Failure(id, cursor) => {
                self.show_record(id, cursor.as_deref());
                (self.container, self.focus) = (ContainerTab::Logs, Focus::Logs);
                if cursor.is_none() {
                    self.level = Some(Level::Error);
                }
            }
            Act::Targets
            | Act::Pin(_)
            | Act::Run(_)
            | Act::Take(..)
            | Act::Stop
            | Act::Mark
            | Act::Open
            | Act::Level(_)
            | Act::Source(_)
            | Act::Lease(_)
            | Act::Release(_)
            | Act::Renew(_)
            | Act::Cancel
            | Act::Toggle(_)
            | Act::Edit(_)
            | Act::Runtime(_)
            | Act::Pick(_)
            | Act::Head(_)
            | Act::Slim(_)
            | Act::Meta(_)
            | Act::Cursor(_)
            | Act::Show(_)
            | Act::Recent
            | Act::Older
            | Act::Sidebar
            | Act::Problem(_)
            | Act::ProblemsNew(_)
            | Act::ProblemsKind(_) => {}
        }
    }

    /// `act` for the container's problems tab.
    fn act_problems(&mut self, act: &Act) {
        match *act {
            Act::Problem(i) => {
                (self.problems_sel, self.focus, self.container) =
                    (i, Focus::Logs, self.problems_tab());
                let rows = self.problem_rows();
                let source = rows
                    .get(i)
                    .and_then(|row| row.item.as_ref())
                    .map(|problem| problem.at("sources").at(0).clone())
                    .filter(Value::is_object);
                if let Some(chosen) = source {
                    self.show_record(
                        text(chosen.at("process")).into(),
                        chosen.at("cursor").as_str(),
                    );
                }
            }
            Act::ProblemsNew(on) => (self.problems_new, self.problems_sel) = (on, 0),
            Act::ProblemsKind(kind) => {
                (self.problems_kind, self.problems_sel) = (
                    if self.problems_kind == Some(kind) {
                        None
                    } else {
                        Some(kind)
                    },
                    0,
                );
            }
            Act::Targets
            | Act::Pin(_)
            | Act::Run(_)
            | Act::Take(..)
            | Act::Stop
            | Act::Mark
            | Act::Open
            | Act::Level(_)
            | Act::Source(_)
            | Act::Lease(_)
            | Act::Release(_)
            | Act::Renew(_)
            | Act::Cancel
            | Act::Toggle(_)
            | Act::Edit(_)
            | Act::Runtime(_)
            | Act::Pick(_)
            | Act::Head(_)
            | Act::Slim(_)
            | Act::Meta(_)
            | Act::Cursor(_)
            | Act::Show(_)
            | Act::Recent
            | Act::Older
            | Act::Sidebar
            | Act::Test(_)
            | Act::Check(_)
            | Act::View(_)
            | Act::Failure(..) => {}
        }
    }

    /// Whether a live run of `it` is one that `run` would restart: not a build-only one.
    pub(super) fn run_replaces(&self, it: &Item) -> bool {
        let live = |proc: &Value| {
            matches!(text(&proc["state"]), "running" | "building" | "queued")
                && proc["scope"] != "build-only"
                && of(proc, it)
        };
        self.last_status().at("processes").as_array().into_iter().flatten().any(live)
    }

    /// Whether the run on show has ended while a newer run of `it` is live, which refuses `r` and
    /// `F`.
    pub(super) fn hides_live_run(&self, it: &Item) -> bool {
        let ended = self.shown().is_some_and(|proc| !proc["ended_at"].is_null());
        ended && self.run_replaces(it)
    }

    /// Whether `r` restarts a live run, rather than starting one or refusing.
    pub(super) fn r_restarts(&self) -> bool {
        self.live() && !self.shown_exec() && self.current().is_some_and(|it| self.run_replaces(&it))
    }

    /// The id of the picked run when it is one of `it`: what a start of `it` was made from.
    pub(super) fn picked_of(&self, it: &Item) -> Option<String> {
        self.picked()
            .filter(|proc| of(proc, it))
            .map(|proc| text(&proc["id"]).to_owned())
    }

    /// Opens `it`'s port in the browser, or its running simulator in `DeviceHub`.
    fn open_target(&mut self, it: &Item) {
        let current = self.proc_of(it);
        let port = current.and_then(|proc| proc.at("port").as_u64());
        let live = current.is_some_and(|proc| {
            matches!(text(proc.at("state")), "running" | "building" | "queued")
        });
        let sim = current.filter(|_| live).and_then(|proc| {
            Some((
                proc.at("simulator").at("udid").as_str()?.to_owned(),
                text(proc.at("simulator").at("name")).to_owned(),
            ))
        });
        self.msg = match (port, sim) {
            (Some(open_port), _) => {
                let opener = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
                let url = format!("http://localhost:{open_port}");
                match Command::new(opener).arg(&url).stderr(Stdio::null()).spawn() {
                    Ok(_) => format!("opened {url}"),
                    Err(err) => format!("{opener}: {err}"),
                }
            }
            (None, Some((udid, name))) => {
                let url = format!("devices://device/open?id={udid}");
                match Command::new("open").arg(&url).stderr(Stdio::null()).spawn() {
                    Ok(_) => format!("opened DeviceHub on {name}"),
                    Err(err) => format!("open: {err}"),
                }
            }
            (None, None) => format!("{} has no port or running simulator", it.name),
        }
    }

    /// `act` for a lease in the running block: selecting, releasing or renewing it. One that is
    /// gone is neither released nor renewed, but no longer selected.
    fn act_dibs(&mut self, act: &Act) {
        match *act {
            Act::Lease(id) => {
                if !self.sidebar {
                    self.act(Act::Sidebar);
                }
                (self.run_sel, self.focus) = (RunSel::Dib(id), Focus::Running);
                self.recent_from = None;
            }
            Act::Release(id) | Act::Renew(id) => {
                let known = self.lease(id).map(|lease| {
                    (dib_label(lease), self.release_also(lease, "stopped", "deleted"))
                });
                let Some((label, also)) = known else {
                    self.run_sel = RunSel::Shown;
                    self.msg = "that dib is already gone".into();
                    return;
                };
                let (method, doing, done) = if matches!(act, Act::Release(_)) {
                    let done = format!("released {label}{also}");
                    ("lease.release", format!("releasing {label}"), done)
                } else {
                    let done = format!("renewed {label} for 2h");
                    ("lease.renew", format!("renewing {label}"), done)
                };
                self.send_action(method, json!({"id": id, "take": true}), doing, done);
            }
            Act::Targets
            | Act::Pin(_)
            | Act::Run(_)
            | Act::Take(..)
            | Act::Stop
            | Act::Mark
            | Act::Open
            | Act::Level(_)
            | Act::Source(_)
            | Act::Cancel
            | Act::Toggle(_)
            | Act::Edit(_)
            | Act::Runtime(_)
            | Act::Pick(_)
            | Act::Head(_)
            | Act::Slim(_)
            | Act::Meta(_)
            | Act::Cursor(_)
            | Act::Show(_)
            | Act::Recent
            | Act::Older
            | Act::Sidebar
            | Act::Test(_)
            | Act::Check(_)
            | Act::Problem(_)
            | Act::ProblemsNew(_)
            | Act::ProblemsKind(_)
            | Act::View(_)
            | Act::Failure(..) => {}
        }
    }

    /// `act` for the inputs: opening one, picking from the open list, and the pin, simulator and
    /// metadata toggles.
    fn act_input(&mut self, act: Act) {
        match act {
            Act::Targets => self.open_targets(),
            Act::Pin(it) => self.set_pin(&it),
            // The destination list still opens with physical devices when no runtime is installed.
            Act::Edit(i @ (Input::Runtime | Input::Device))
                if self.runtimes.as_ref().is_none_or(|runtimes| {
                    runtimes.is_empty() && (i == Input::Device || self.physical.is_empty())
                }) =>
            {
                self.msg = if self.runtimes.is_none() {
                    "loading simulators\u{2026}"
                } else {
                    "no iOS runtimes installed"
                }
                .into();
            }
            Act::Edit(i) => {
                self.input = Some(i);
                self.device.clear();
                self.pick = self.list().1.unwrap_or(0);
            }
            Act::Pick(i) => self.pick_row(i),
            Act::Runtime(id) => {
                let (Some((it, cur)), Some(rt)) =
                    (self.sim_choice(), self.runtime(&json!(id)).cloned())
                else {
                    return;
                };
                let devices = rt.at("devices").as_array().cloned().unwrap_or_default();
                if devices.iter().any(|device| device.at("id") == cur.at("device")) {
                    return self.set_sim(
                        &it,
                        &json!({"device": cur.at("device"), "runtime": rt.at("id")}),
                        "",
                    );
                }
                // The runtime's first iPhone stands in for a device it doesn't support.
                let Some(dev) = devices
                    .iter()
                    .find(|device| text(device.at("name")).starts_with("iPhone"))
                    .or_else(|| devices.first())
                else {
                    return;
                };
                let note = format!(
                    "{} isn't on {} \u{2014} using ",
                    text(cur.at("device_name")),
                    text(rt.at("name"))
                );
                self.set_sim(&it, &json!({"device": dev.at("id"), "runtime": rt.at("id")}), &note);
            }
            Act::Head(on) => {
                if let Some((it, _)) = self.sim_choice() {
                    self.set_sim(&it, &json!({"head": on}), "");
                }
            }
            // Already on keeps its except list, which only the CLI edits.
            Act::Slim(on) => {
                if let Some((it, _)) =
                    self.sim_choice().filter(|(_, choice)| choice["slim"].is_null() == on)
                {
                    self.set_sim(&it, &json!({"slim": if on { "on" } else { "off" }}), "");
                }
            }
            Act::Meta(i) => {
                self.pick = i;
                if let Some(&col) = Col::ALL.get(i)
                    && !self.meta.shown.remove(&col)
                {
                    _ = self.meta.shown.insert(col);
                }
                if let Err(err) = self.save_ui() {
                    self.msg = format!("couldn't save the metadata choice: {err}");
                }
            }
            Act::Run(_)
            | Act::Take(..)
            | Act::Stop
            | Act::Mark
            | Act::Open
            | Act::Level(_)
            | Act::Source(_)
            | Act::Lease(_)
            | Act::Release(_)
            | Act::Renew(_)
            | Act::Cancel
            | Act::Toggle(_)
            | Act::Cursor(_)
            | Act::Show(_)
            | Act::Recent
            | Act::Older
            | Act::Sidebar
            | Act::Test(_)
            | Act::Check(_)
            | Act::Problem(_)
            | Act::ProblemsNew(_)
            | Act::ProblemsKind(_)
            | Act::View(_)
            | Act::Failure(..) => {}
        }
    }

    /// Picks row `i` of the open target, runtime or device list.
    fn pick_row(&mut self, i: usize) {
        if let Some(Input::Targets { search, rows, .. }) = &self.input {
            let Some((it, _)) = rows.get(i) else {
                self.msg = if self.items.is_empty() {
                    self.no_targets.clone()
                } else {
                    format!("no target matching \"{search}\"")
                };
                return;
            };
            self.sel = Some(it.clone());
            (self.input, self.run, self.test_sel) = (None, None, None);
            self.focus_on(Focus::Logs);
            return self.sync_picked();
        }
        match (&self.input, self.sim_choice()) {
            (Some(Input::Runtime), Some((it, _)))
                if let Some(device) = self.physical_row(i).cloned() =>
            {
                if device.at("state") == "unavailable" {
                    self.msg = format!(
                        "{} is unavailable: unlock it and bring it onto this Mac's network, or \
                        connect it by cable",
                        text(device.at("name"))
                    );
                    return;
                }
                self.input = None;
                self.set_sim(&it, &json!({"physical": device.at("udid")}), "");
            }
            (Some(Input::Runtime), Some(_)) => {
                let Some(id) = self
                    .runtimes
                    .iter()
                    .flatten()
                    .nth(i)
                    .map(|runtime| text(&runtime["id"]).to_owned())
                else {
                    return;
                };
                self.input = None;
                self.act(Act::Runtime(id));
            }
            (Some(Input::Device), Some((it, cur))) => match self.matches().get(i) {
                Some(device) => {
                    self.input = None;
                    self.set_sim(
                        &it,
                        &json!({"device": device.at("id"), "runtime": cur.at("runtime")}),
                        "",
                    );
                }
                None => {
                    self.msg = format!(
                        "no device matching \"{}\" on {}",
                        self.device,
                        text(cur.at("runtime_name"))
                    );
                }
            },
            _ => self.input = None,
        }
    }
}

/// Whether `proc` is a run of `it`.
fn of(proc: &Value, it: &Item) -> bool {
    text(&proc["target"]) == it.name && text(&proc["dir"]) == it.dir.to_string_lossy()
}

/// Whether picking `picked`, while `before` was the loaded process, opens the tests tab: only for
/// another process that is an ended test run with failures.
fn opens_tests(before: Option<&str>, picked: Option<&Value>) -> bool {
    picked.is_some_and(|proc| {
        proc.at("id").as_str() != before
            && !proc.at("ended_at").is_null()
            && proc.at("tests").at("failed").as_u64().unwrap_or_default() > 0
    })
}

#[cfg(test)]
mod tests {
    use super::super::testkit::{loaded_log, loaded_results};
    use super::*;
    use ratatui_crossterm::crossterm::event::KeyCode;
    use std::sync::mpsc;

    #[test]
    fn only_a_newly_picked_ended_test_run_with_failures_opens_the_tests() {
        let run = |ended: Value, failed: i32| {
            let tests = json!({"failed": failed});
            json!({"id": "t1", "kind": "test", "ended_at": ended, "tests": tests})
        };
        let (failing, passing) = (run(json!(1_i32), 4_i32), run(json!(1_i32), 0_i32));
        let running = run(Value::Null, 2_i32);
        assert!(opens_tests(Some("x"), Some(&failing)), "newly picked");
        assert!(opens_tests(None, Some(&failing)), "nothing loaded before");
        assert!(!opens_tests(Some("t1"), Some(&failing)), "re-picked");
        assert!(!opens_tests(Some("x"), Some(&passing)), "passed");
        assert!(!opens_tests(Some("x"), Some(&running)), "still running");
        assert!(!opens_tests(Some("x"), None), "nothing picked");
    }

    #[test]
    fn the_problems_stay_open_through_the_preview_a_re_pick_and_a_pick_without_failures() {
        let mut app = App::new(mpsc::channel().0, "/w".into());
        app.runs = vec![json!({
            "id": "t1", "target": "app-tests", "dir": "/w", "kind": "test", "state": "exited",
            "since": 0_i32, "ended_at": 1_i32, "tests": {"failed": 4_i32}
        })];
        app.rebuild_running();
        app.problems = json!({"items": [{
            "path": "a.swift", "kind": "error", "line": 3_i32, "message": "m",
            "sources": [{"process": "t1", "target": "app-tests"}]
        }]});
        let open = |pane: &App| matches!(pane.container, ContainerTab::Problems { .. });
        app.act(Act::View(ContainerTab::Problems { from_tests: false }));
        app.log = Some(loaded_log("x"));
        app.sync_picked();
        assert!(open(&app), "another process, no failed run: open");
        // t1 already loaded, as the preview leaves it, so no pick below asks a daemon for its log.
        (app.run, app.log) = (Some("t1".into()), Some(loaded_log("t1")));
        app.report_data = Some(("t1".into(), loaded_results(json!({}))));
        app.act(Act::Recent);
        app.act(Act::Problem(1));
        assert!(open(&app), "the preview stays");
        _ = app.key(KeyCode::Tab);
        assert!(app.focus == Focus::Running, "tab: the recent runs, t1 still picked");
        assert!(open(&app), "the same run: still open");
    }

    #[test]
    fn a_failed_run_opens_the_tests_unless_the_person_chose_the_logs() {
        let mut app = App::new(mpsc::channel().0, "/w".into());
        app.runs = vec![json!({
            "id": "t1", "target": "app-tests", "dir": "/w", "kind": "test", "state": "failed",
            "since": 0_i32, "ended_at": 1_i32, "tests": {"failed": 4_i32}
        })];
        (app.run, app.log) = (Some("t1".into()), Some(loaded_log("t1")));
        let report = ("t1".into(), loaded_results(json!({})));
        (app.report_data, app.problems) = (Some(report), json!({}));
        assert!(app.on_failure == OnFailure::OpenTests, "nothing chosen: the tests open");
        for (code, want) in [
            ('t', OnFailure::OpenTests),
            ('p', OnFailure::OpenTests),
            ('p', OnFailure::OpenTests),
            ('f', OnFailure::OpenTests),
            ('2', OnFailure::OpenTests),
            ('t', OnFailure::StayOnLogs),
            ('p', OnFailure::StayOnLogs),
            ('p', OnFailure::StayOnLogs),
            ('t', OnFailure::OpenTests),
        ] {
            _ = app.key(KeyCode::Char(code));
            app.input = None;
            assert!(app.on_failure == want, "after {code}");
        }
        app.act(Act::View(ContainerTab::Logs));
        assert!(app.on_failure == OnFailure::StayOnLogs, "a click on the logs' tab chooses them");
    }
}

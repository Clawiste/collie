use super::fmt::text;
use super::sidebar::no_targets;
use super::{App, ContainerTab, HistoryLoad, Input, Item, Land, Log, LogLoad, RunRow, RunSel};
use crate::daemon::At as _;
use crate::daemon::pick;
use crate::eco::Target;
use crate::request_with;
use ratatui_crossterm::crossterm::event::{DisableMouseCapture, EnableMouseCapture};
use ratatui_crossterm::crossterm::execute;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::io;
use std::mem;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::thread;
use std::time::Instant;

/// Whether `dir` is in the worktree `root` (resolved).
pub(super) fn inside(root: &Path, dir: &Path) -> bool {
    // Resolved once per dir: every status asks this for each history run, and history only grows.
    // ponytail: a dir that later moves or becomes a symlink keeps its first answer until the pane
    // restarts.
    static RESOLVED: Mutex<Option<HashMap<PathBuf, PathBuf>>> = Mutex::new(None);
    let mut resolved = RESOLVED.lock().unwrap_or_else(PoisonError::into_inner);
    let real = resolved.get_or_insert_default().entry(dir.to_path_buf()).or_insert_with(|| {
        // Resolved like `root`: git reports `/private/tmp/…` while a caller's cwd may go through a
        // symlink (`/tmp/…`).
        fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf())
    });
    let inside = real.starts_with(root);
    drop(resolved);
    inside
}

fn on_sim(target: &Value) -> bool {
    target["needs"]
        .as_array()
        .is_some_and(|n| n.iter().any(|need| need["kind"] == "simulator"))
}

impl App {
    const fn selected(&self) -> Option<&Item> {
        self.sel.as_ref()
    }

    /// Whether `it` is a target that only builds (kind `build`: an Xcode framework's scheme), so
    /// `r` builds it.
    pub(super) fn only_builds(&self, it: &Item) -> bool {
        self.local
            .iter()
            .any(|target| target.name == it.name && target.dir == it.dir && target.kind == "build")
    }

    /// The daemon's status, or the last one while it is gone: what a key pressed then is about.
    pub(super) fn last_status(&self) -> &Value {
        if self.status.is_null() {
            &self.before_gone
        } else {
            &self.status
        }
    }

    /// `it`'s process, by `daemon::pick`'s rule.
    pub(super) fn proc_of(&self, it: &Item) -> Option<&Value> {
        let procs = self.last_status().at("processes").as_array()?;
        let mine = procs.iter().rev().filter(|proc| {
            text(&proc["target"]) == it.name && text(&proc["dir"]) == it.dir.to_string_lossy()
        });
        pick(&mine, |proc| proc["scope"] == "build-only", |proc| !proc["ended_at"].is_null())
    }

    /// The selected item and its simulator choice, when it is a local target that runs on a
    /// simulator. Includes what was chosen and isn't answered yet, since the next choice may build
    /// on it: a new runtime keeps the device.
    pub(super) fn sim_choice(&self) -> Option<(Item, Value)> {
        let it = self.current().filter(|i| i.local)?;
        let mut sim = self.sim.get(&it.name)?.clone();
        for action in self.actions.iter().filter(|action| action.asks("sim.set", &it)) {
            let params = &action.params;
            let physical =
                self.physical.iter().find(|device| device.at("udid") == params.at("physical"));
            if let Some(device) = physical {
                *sim.at_mut("physical") = device.clone();
            } else if let Some(runtime) = self.runtime(params.at("runtime")) {
                let mut devices = runtime.at("devices").as_array().into_iter().flatten();
                let device = devices.find(|device| device.at("id") == params.at("device"));
                sim = json!({
                    "device": params.at("device"), "device_name": device.map(|dev| dev.at("name")),
                    "runtime": runtime.at("id"), "runtime_name": runtime.at("name"),
                    "default": false, "installed": true, "head": sim.at("head") == true,
                    "template": sim.at("template") == true, "slim": sim.at("slim")
                });
            } else if let Some(head) = params.at("head").as_bool().filter(|_| !sim.is_null()) {
                *sim.at_mut("head") = head.into();
            } else if let Some(slim) = params.at("slim").as_str().filter(|_| !sim.is_null()) {
                *sim.at_mut("slim") = if slim == "off" { Value::Null } else { json!([]) };
            }
        }
        Some((it, sim))
    }

    pub(super) fn runtime(&self, id: &Value) -> Option<&Value> {
        self.runtimes.as_ref()?.iter().find(|runtime| &runtime["id"] == id)
    }

    /// The physical device on row `i` of the open destination list, if that row is one.
    pub(super) fn physical_row(&self, i: usize) -> Option<&Value> {
        let rts = self.runtimes.as_ref().map_or(0, Vec::len);
        self.physical
            .get(i.checked_sub(rts)?)
            .filter(|_| self.input == Some(Input::Runtime))
    }

    /// What the message about a new simulator choice for `it` ends with while a run of it is live.
    pub(super) fn applies_later(&self, it: &Item) -> &'static str {
        let running = self
            .proc_of(it)
            .is_some_and(|proc| matches!(text(&proc["state"]), "running" | "building" | "queued"));
        let on_show = self.current().is_some_and(|cur| cur.name == it.name && cur.dir == it.dir);
        if on_show && self.r_restarts() {
            " \u{2014} applies on next run (r to restart)"
        } else if running {
            " \u{2014} applies on next run"
        } else {
            ""
        }
    }

    /// Stores the choice in the daemon; it applies to the next run.
    pub(super) fn set_sim(&mut self, it: &Item, params: &Value, note: &str) {
        let doing = format!("setting the simulator of {}", it.name);
        self.send_action("sim.set", Self::params_of(it, params.clone()), doing, note.into());
    }

    /// Pins `it`, or unpins it.
    pub(super) fn set_pin(&mut self, it: &Item) {
        let pinned = !self.pins.contains(it);
        let un = if pinned { "" } else { "un" };
        let (doing, done) = (format!("{un}pinning {}", it.name), format!("{un}pinned {}", it.name));
        self.send_action("pin.set", Self::params_of(it, json!({"pinned": pinned})), doing, done);
    }

    /// This worktree's targets. While none is chosen, once the status is known, chooses the first
    /// live run's here, else the first. Also rebuilds `running`, `runs` and the open target list.
    pub(super) fn rebuild_items(&mut self) {
        // Pinned ones first, build-only ones (an Xcode workspace's framework schemes, dozens) last.
        let mut local: Vec<&Target> = self.local.iter().collect();
        local.sort_by_key(|target| {
            if self.pins.iter().any(|pin| pin.name == target.name && pin.dir == target.dir) {
                0_u8
            } else if target.kind == "build" {
                2
            } else {
                1
            }
        });
        self.items = local
            .into_iter()
            .map(|target| Item {
                name: target.name.clone(),
                dir: target.dir.clone(),
                local: true,
            })
            .collect();
        if !self.local.is_empty() {
            self.test_targets = self
                .local
                .iter()
                .filter(|target| target.kind == "test")
                .map(|target| Item {
                    name: target.name.clone(),
                    dir: target.dir.clone(),
                    local: true,
                })
                .collect();
        }
        self.rebuild_runs();
        self.rebuild_running();
        if self.picked().is_none() && !self.status.is_null() {
            self.run = None;
        }
        if self.sel.is_none() && self.status.at("processes").is_array() {
            let live = self
                .running
                .iter()
                .find(|row| matches!(row, RunRow::Run("yours" | "agents", _)))
                .and_then(RunRow::run);
            self.sel = live.and_then(|proc| {
                let runs = |it: &&Item| {
                    it.name == text(&proc["target"]) && it.dir == Path::new(text(&proc["dir"]))
                };
                self.items.iter().find(runs).cloned()
            });
            let id = live.map(|proc| text(&proc["id"]).to_owned());
            if self.sel.is_some() {
                self.run = self.run.take().filter(|run| id.as_ref() != Some(run));
            } else {
                self.run = self.run.take().or(id);
                self.sel = self.items.first().cloned();
            }
        }
        self.find_targets();
    }

    /// The process picked in the running block, while one is. Looked up in `status` too, so it
    /// stays shown when it ends.
    pub(super) fn picked(&self) -> Option<&Value> {
        let id = self.run.as_ref()?;
        self.last_status()
            .at("processes")
            .as_array()
            .into_iter()
            .flatten()
            .chain(&self.runs)
            .find(|run| text(&run["id"]) == id)
    }

    /// The process on the right: the picked one, else the selected target's latest.
    pub(super) fn shown(&self) -> Option<&Value> {
        self.picked().or_else(|| {
            let i = self.selected()?;
            self.proc_of(i)
        })
    }

    /// Whether the shown run is a `collie exec` command, which can't be rerun by name.
    pub(super) fn shown_exec(&self) -> bool {
        self.shown().is_some_and(|proc| proc["kind"] == "exec")
    }

    /// Whether the shown run is waiting, building or running.
    pub(super) fn live(&self) -> bool {
        self.shown()
            .is_some_and(|proc| matches!(text(&proc["state"]), "running" | "building" | "queued"))
    }

    /// Picks process `id` and, given a `cursor`, loads its log from there, that record on top: the
    /// view holds only the last records. What is on show stays when the pane doesn't have that
    /// process.
    pub(super) fn show_record(&mut self, id: String, cursor: Option<&str>) {
        let before = self.run.replace(id.clone());
        if self.picked().is_none() {
            self.run = before;
            self.msg = match &self.history_load {
                HistoryLoad::Failed(failure) => format!("recent runs not loaded: {}", failure.why),
                HistoryLoad::Done if !self.status.is_null() => "log no longer kept".into(),
                HistoryLoad::Done | HistoryLoad::Loading { .. } => "still loading".into(),
            };
            return;
        }
        (self.recent_from, self.run_sel) = (None, RunSel::Shown);
        if self.log_id() != Some(&id) {
            self.pid = None;
        } else if !self.status.is_null() {
            self.run = before;
        }
        if let Some(record) = cursor {
            self.load_log(id, Land::Record(record.into()));
        }
        self.sync();
        if let Some(log) = &mut self.log {
            log.jumped = true;
        }
    }

    /// Opens a problem's file at its line in `$EDITOR`: in a herdr split to the right when in
    /// herdr, else in this terminal while the pane waits; without `$EDITOR`, with `open`.
    // ponytail: `+<line>` is understood by vim, nvim, nano and emacs, not VS Code or helix; a
    // per-editor table if needed.
    pub(super) fn edit(&mut self, path: &str, line: u64) {
        let root = PathBuf::from(text(self.problems.at("root")));
        let Ok(editor) = env::var("EDITOR") else {
            drop(Command::new("open").arg(root.join(path)).spawn());
            self.msg = format!("{path}:{line}");
            return;
        };
        if env::var_os("HERDR_PANE_ID").is_some() {
            let split = Command::new("herdr")
                .args([
                    "pane",
                    "split",
                    "--current",
                    "--direction",
                    "right",
                    "--cwd",
                ])
                .arg(&root)
                .arg("--focus")
                .output();
            let pane = split
                .ok()
                .filter(|out| out.status.success())
                .and_then(|out| serde_json::from_slice::<Value>(&out.stdout).ok());
            if let Some(id) = pane
                .as_ref()
                .and_then(|reply| reply.at("result").at("pane").at("pane_id").as_str())
            {
                // `exec`, so the pane ends with the editor.
                let cmd = format!("exec $EDITOR +{line} '{}'", path.replace('\'', r"'\''"));
                if Command::new("herdr")
                    .args(["pane", "run", id, &cmd])
                    .status()
                    .is_ok_and(|status| status.success())
                {
                    return;
                }
            }
        }
        drop(execute!(io::stdout(), DisableMouseCapture));
        super::restore();
        let ran = Command::new("sh")
            .args(["-c", r#"$EDITOR +"$1" "$2""#, "sh", &line.to_string(), path])
            .current_dir(&root)
            .status();
        drop(super::enter());
        drop(execute!(io::stdout(), EnableMouseCapture));
        drop(self.tx.send(json!({"event": "redraw"})));
        if let Err(err) = ran {
            self.msg = format!("{editor}: {err}");
        }
    }

    /// The picked run, as an item (this worktree's target when it is one's), so actions apply to
    /// it; else the selected target.
    pub(super) fn current(&self) -> Option<Item> {
        let Some(run) = self.picked() else {
            return self.selected().cloned();
        };
        let it = Item {
            name: text(&run["target"]).into(),
            dir: text(&run["dir"]).into(),
            local: false,
        };
        Some(
            self.items
                .iter()
                .find(|i| i.name == it.name && i.dir == it.dir)
                .cloned()
                .unwrap_or(it),
        )
    }

    /// Requests about `it` run in its own directory, so processes elsewhere resolve like local
    /// ones.
    pub(super) fn params_of(it: &Item, mut params: Value) -> Value {
        *params.at_mut("target") = it.name.clone().into();
        *params.at_mut("cwd") = it.dir.to_string_lossy().into();
        params
    }

    pub(super) fn log_id(&self) -> Option<&str> {
        self.log.as_ref().map(|log| &*log.id)
    }

    /// Reloads the stream when the shown process changed or its log is to be asked for again, and
    /// its results once it is an ended test run; leaves the tests tab when what is on show has
    /// none.
    pub(super) fn sync(&mut self) {
        let current = self.shown();
        let (id, pid) = (
            current.map(|proc| text(&proc["id"]).to_owned()),
            current.and_then(|proc| proc["pid"].as_u64()),
        );
        if self.container == ContainerTab::Tests && !self.has_tests() {
            self.container = ContainerTab::Logs;
        }
        if id.as_deref() == self.log_id() {
            self.pid = pid.or(self.pid);
            if let Some(Log {
                id: failed,
                load: LogLoad::Failed { land, failure },
                ..
            }) = &self.log
                && failure.again
            {
                self.load_log(failed.clone(), land.clone());
            }
            return self.load_report();
        }
        self.pid = pid;
        if let Some(shown) = id {
            self.load_log(shown, Land::Bottom);
        } else {
            self.log = None;
            self.clear_lines();
        }
    }

    /// Asks the daemon for the simulator runtimes and the devices, in the background.
    fn fetch_sims(&self) {
        #[cfg(test)]
        crate::no_daemon_in_tests("sims");
        let tx = self.tx.clone();
        let sims = move || match request_with("sims", json!({}), false) {
            Ok(reply) => tx.send(json!({"event": "sims", "data": reply})),
            Err(err) => tx.send(json!({"event": "sims", "error": format!("simulators: {err:#}")})),
        };
        drop(thread::spawn(sims));
    }

    pub(super) fn on_event(&mut self, frame: &Value) {
        match frame.at("event").as_str() {
            Some("status") => self.on_status(frame),
            Some("targets") => {
                let ts = frame.at("data").as_array().cloned().unwrap_or_default();
                let local: Vec<Target> = ts
                    .iter()
                    .filter_map(|target| serde_json::from_value(target.clone()).ok())
                    .collect();
                // An event that only pins or unpins leaves the history and the problems alone. The
                // status is unknown on (re)connect.
                let reload = local != self.local || !self.status.at("processes").is_array();
                self.local = local;
                self.pins = ts
                    .iter()
                    .filter(|target| target["pinned"] == true)
                    .map(|target| Item {
                        name: text(&target["name"]).into(),
                        dir: text(&target["dir"]).into(),
                        local: true,
                    })
                    .collect();
                self.sim = ts
                    .iter()
                    .filter(|target| on_sim(target))
                    .map(|target| (text(&target["name"]).into(), target["sim"].clone()))
                    .collect();
                // Here rather than at startup: simulator targets may first arrive after a reconnect
                // (a fixed collie.toml).
                if self.runtimes.is_none() && !self.sim.is_empty() {
                    self.fetch_sims();
                }
                self.msg = text(frame.at("msg")).into();
                self.no_targets = if self.local.is_empty() {
                    let cwd = env::current_dir().unwrap_or_else(|_| self.root.clone());
                    no_targets(&cwd, &self.msg)
                } else {
                    String::new()
                };
                // With `targets` because both come on (re)connect; runs ending later arrive in
                // `status`.
                if reload {
                    self.load_history();
                }
                self.rebuild_items();
                self.refresh_tests();
                // For the tab's count; on (re)connect, like the history.
                if reload {
                    self.fetch_problems(false);
                }
                // On (re)connect the first status, which has the live runs, comes next.
                if !self.status.is_null() {
                    self.sync();
                }
            }
            Some("gone") => {
                if !self.status.is_null() {
                    self.before_gone = mem::take(&mut self.status);
                }
                if let HistoryLoad::Loading { status, .. } = &mut self.history_load {
                    *status = None;
                }
            }
            Some("history") => self.on_history(frame),
            Some("logs") => self.on_logs(frame),
            Some("tests") => self.on_tests(frame),
            Some("ran") => self.on_ran(frame),
            Some("acted") => self.on_acted(frame),
            Some("problems") => {
                self.fetching = false;
                match frame.at("error").as_str() {
                    Some(err) => self.msg = err.replace('\n', " "),
                    None => self.problems = frame.at("data").clone(),
                }
                self.refresh_problems();
            }
            // `runtimes` stays None, so the next `targets` event (a reconnect) asks again.
            Some("sims") if frame.at("error").is_string() => {
                self.msg = text(frame.at("error")).replace('\n', " ");
            }
            Some("sims") => {
                self.runtimes =
                    Some(frame.at("data").at("runtimes").as_array().cloned().unwrap_or_default());
                self.physical =
                    frame.at("data").at("physical").as_array().cloned().unwrap_or_default();
            }
            Some("log") if self.log_id() == Some(text(frame.at("data").at("process"))) => {
                self.on_log(frame.at("data"));
            }
            _ => {}
        }
    }

    /// `on_event` for a `status` frame. One that a run left waits for the history with that run:
    /// else the run would be in neither for a moment, and be unpicked.
    fn on_status(&mut self, frame: &Value) {
        let ids = |status: &Value| {
            status["processes"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|proc| text(&proc["id"]).to_owned())
                .collect::<HashSet<_>>()
        };
        // A stop or a rerun drops processes from `status`, ended ones too; the daemon has recorded
        // them by then.
        let known =
            if let HistoryLoad::Loading { status: Some((_, waiting)), .. } = &self.history_load {
                ids(waiting.at("data"))
            } else if self.status.is_null() {
                // The run on show before a reconnect may have ended meanwhile.
                let shown =
                    self.log_id().filter(|id| !self.history.iter().any(|run| run["id"] == **id));
                shown.map(String::from).into_iter().collect()
            } else {
                ids(&self.status)
            };
        let dropped = frame["dropped"] == true || !known.is_subset(&ids(&frame["data"]));
        if dropped || matches!(&self.history_load, HistoryLoad::Failed(failure) if failure.again) {
            self.load_history();
        }
        if let HistoryLoad::Loading { status, .. } = &mut self.history_load
            && (dropped || status.is_some())
        {
            let mut newest = frame.clone();
            let mut since = Instant::now();
            if let Some((waits, waiting)) = status {
                since = *waits;
                if waiting["lagged"] == true {
                    *newest.at_mut("lagged") = true.into();
                }
            }
            *status = Some((since, newest));
            return;
        }
        self.apply_status(frame);
    }

    pub(super) fn apply_status(&mut self, frame: &Value) {
        let before = self.selected().cloned();
        // Until a reconnect's first status, and where `subscribe` skipped log events to catch up,
        // records may be missing: reload the tail, keeping the place unless following.
        let missed = frame["lagged"] == true || self.status.is_null();
        // A restarted daemon may have given the number of the selected dib to another one.
        if self.status.is_null()
            && self.before_gone.at("pid") != frame.at("data").at("pid")
            && matches!(self.run_sel, RunSel::Dib(_))
        {
            self.run_sel = RunSel::Shown;
        }
        self.status = frame["data"].clone();
        self.rebuild_items();
        self.refresh_tests();
        self.refresh_problems();
        if matches!(self.input, Some(Input::Runtime | Input::Device))
            && self.selected() != before.as_ref()
        {
            self.input = None;
        }
        if missed && self.shown().map(|proc| text(&proc["id"])) == self.log_id() {
            self.reload_log();
        }
        self.sync();
    }
}

#[cfg(test)]
mod tests {
    use super::super::VIEW_CAP;
    use super::super::testkit::loaded_log;
    use super::*;
    use ratatui_core::text::Line;
    use ratatui_crossterm::crossterm::event::KeyCode;
    use std::sync::mpsc;

    #[test]
    #[should_panic(expected = "a unit test sent `sims` to the collie daemon")]
    fn a_unit_test_that_would_fetch_simulators_in_the_background_fails() {
        App::new(mpsc::channel().0, "/w".into()).fetch_sims();
    }

    #[test]
    fn a_record_past_the_cap_shifts_the_cached_log_rows() {
        let mut app = App::new(mpsc::channel().0, "/w".into());
        app.log = Some(loaded_log("p"));
        let log = |n: usize| {
            json!({"event": "log", "data": {
                "process": "p", "ts": 0_i32, "source": "stdout", "level": "info",
                "line": format!("line {n}")
            }})
        };
        (0..VIEW_CAP).for_each(|n| app.on_event(&log(n)));
        _ = app.rows(40);
        // In place, not appended: a row after the last record would break its metadata run.
        let marker = Line::from("cached");
        let original = mem::replace(&mut app.rows_cache[2].0, marker.clone());
        app.on_event(&log(VIEW_CAP));
        let mut shifted = app.rows(40).to_vec();
        assert_eq!(shifted.first().map(|(line, _)| line.to_string()), Some("line 1".into()));
        let kept = shifted.iter().position(|(line, _)| *line == marker);
        shifted[kept.expect("shifted, not built again")].0 = original;
        app.rows_built = None;
        assert_eq!(shifted, app.rows(40), "as if built afresh");
    }

    #[test]
    fn a_record_joining_a_metadata_run_keeps_the_scrolled_view_still() {
        let mut app = App::new(mpsc::channel().0, "/w".into());
        app.log = Some(loaded_log("p"));
        let log = |n: usize| {
            json!({"event": "log", "data": {
                "process": "p", "ts": 0_i32, "source": "stdout", "level": "info",
                "line": format!("line {n}")
            }})
        };
        (0..3).for_each(|n| app.on_event(&log(n)));
        let bottom_row = |pane: &mut App| {
            let scroll = pane.scroll;
            let rows = pane.rows(40);
            rows[rows.len().saturating_sub(scroll.saturating_add(1))].0.to_string()
        };
        app.scroll = 1;
        assert_eq!(bottom_row(&mut app), "line 2", "the metadata row below the window");
        app.on_event(&log(3));
        assert_eq!(
            (app.scroll, bottom_row(&mut app)),
            (2, "line 2".into()),
            "one row more: the run's metadata row moved under the new record"
        );
    }

    #[test]
    fn nothing_chosen_shows_the_first_live_run_then_the_first_pin_then_the_first_target() {
        let targets = json!(["api", "web", "docs"].map(|name| {
            json!({
                "name": name, "ecosystem": "cargo", "dir": "/w", "kind": "binary",
                "package": null, "needs_port": false, "port": null, "target_dir": null
            })
        }));
        let live = |id: &str, name: &str, kind: &str| {
            json!({"processes": [{
                "id": id, "target": name, "dir": "/w", "kind": kind, "holder": "w1:p1",
                "state": "running", "since": 1_i32, "ended_at": null
            }]})
        };
        let shown = |status: Value, pinned: &str, status_first: bool| {
            let mut app = App::new(mpsc::channel().0, "/w".into());
            if status_first {
                app.status = status.clone();
                app.rebuild_items();
            }
            app.local = serde_json::from_value(targets.clone()).unwrap();
            app.pins = vec![Item {
                name: pinned.into(),
                dir: "/w".into(),
                local: true,
            }];
            app.rebuild_items();
            app.status = status;
            app.rebuild_items();
            (app.current().unwrap().name, app.run)
        };
        for status_first in [true, false] {
            let run = shown(live("1", "web", "binary"), "docs", status_first);
            assert_eq!(run, ("web".into(), None), "the live run's target, whatever its run");
            let command = shown(live("2", "lint", "exec"), "docs", status_first);
            assert_eq!(command, ("lint".into(), Some("2".into())), "a live command");
            let pin = shown(json!({"processes": []}), "docs", status_first);
            assert_eq!(pin, ("docs".into(), None), "the first pin");
            let first = shown(json!({"processes": []}), "", status_first);
            assert_eq!(first, ("api".into(), None), "the first target");
        }
    }

    #[test]
    fn a_chosen_target_stays_chosen_while_the_list_is_empty() {
        let targets = json!(["api", "web"].map(|name| {
            json!({
                "name": name, "ecosystem": "cargo", "dir": "/w", "kind": "binary",
                "package": null, "needs_port": false, "port": null, "target_dir": null
            })
        }));
        let mut app = App::new(mpsc::channel().0, "/w".into());
        app.status = json!({"processes": [{
            "id": "1", "target": "web", "dir": "/w", "kind": "binary", "holder": "w1:p1",
            "agent": "claude", "state": "running", "since": 1_i32, "ended_at": null
        }]});
        app.local = serde_json::from_value(targets.clone()).unwrap();
        app.rebuild_items();
        assert_eq!(app.current().unwrap().name, "web", "the default is the live run's target");
        for ch in "1api".chars() {
            _ = app.key(KeyCode::Char(ch));
        }
        _ = app.key(KeyCode::Enter);
        for (local, when) in [(json!([]), "gone"), (targets, "back")] {
            app.local = serde_json::from_value(local).unwrap();
            app.rebuild_items();
            assert_eq!(app.current().unwrap().name, "api", "chosen, with the list {when}");
        }
    }
}

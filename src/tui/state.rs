use super::fmt::{SEP, text};
use super::sidebar::no_targets;
use super::{App, ContainerTab, Focus, Input, Item, Recent, RunRow, SECTIONS, VIEW_CAP};
use crate::daemon::At as _;
use crate::daemon::Coded;
use crate::daemon::pick;
use crate::eco::Target;
use crate::logs::Record;
use crate::{request, request_with};
use anyhow::Result;
use ratatui_crossterm::crossterm::event::{DisableMouseCapture, EnableMouseCapture};
use ratatui_crossterm::crossterm::execute;
use serde_json::{Value, json};
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::thread;

/// `it`'s section given its latest process `current`: outside the worktree `root` (resolved) it is
/// `elsewhere`; in it, an agent's (herdr names its agent, or a Claude Code session holds it) is
/// `agents`, except that a local target returns to `yours` once the agent's run ends.
fn section(root: &Path, it: &Item, current: Option<&Value>) -> &'static str {
    let agent = current.is_some_and(|proc| {
        proc["agent"].is_string() || text(&proc["holder"]).starts_with("claude:")
    });
    let live = current
        .is_some_and(|proc| matches!(text(&proc["state"]), "running" | "building" | "queued"));
    if !it.local && !inside(root, &it.dir) {
        "elsewhere"
    } else if agent && (live || !it.local) {
        "agents"
    } else {
        "yours"
    }
}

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

/// What to tell the person when `pin.set` failed with `err`. The bottom line cuts it at its end,
/// after its warning of an older daemon.
pub(super) fn pin_error(err: &anyhow::Error) -> String {
    if err.downcast_ref::<Coded>().is_some_and(|coded| coded.0 == "unknown_method") {
        "restart it to pin: stops every process it runs (`collie daemon stop`)".into()
    } else {
        format!("{err:#}")
    }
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

    /// `it`'s process, by `daemon::pick`'s rule.
    pub(super) fn proc_of(&self, it: &Item) -> Option<&Value> {
        let procs = self.status.at("processes").as_array()?;
        let mine = procs.iter().rev().filter(|proc| {
            text(&proc["target"]) == it.name && text(&proc["dir"]) == it.dir.to_string_lossy()
        });
        pick(&mine, |proc| proc["scope"] == "build-only", |proc| !proc["ended_at"].is_null())
    }

    /// The selected item and its simulator choice, when it is a local target that runs on a
    /// simulator.
    pub(super) fn sim_choice(&self) -> Option<(Item, Value)> {
        let it = self.current().filter(|i| i.local)?;
        let sim = self.sim.get(&it.name)?.clone();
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

    /// Stores the choice in the daemon; it applies to the next run.
    pub(super) fn set_sim(&mut self, it: &Item, params: &Value, note: &str) {
        match Self::req("sim.set", it, params.clone()) {
            Ok(reply) => {
                let sim = reply.at("sim").clone();
                let running = self.proc_of(it).is_some_and(|proc| {
                    matches!(text(&proc["state"]), "running" | "building" | "queued")
                });
                let later = if running {
                    " \u{2014} applies on next run (r to restart)"
                } else {
                    ""
                };
                let head = match (params["head"].as_bool(), params["slim"].as_str()) {
                    (Some(on), _) => format!("{SEP}head {}", if on { "on" } else { "off" }),
                    (_, Some(categories)) => format!("{SEP}slim {categories}"),
                    _ => String::new(),
                };
                let ph = sim.at("physical");
                let to = if ph.is_object() {
                    format!(
                        "{}{SEP}{}{SEP}{}",
                        text(&ph["name"]),
                        text(&ph["model"]),
                        text(&ph["os"])
                    )
                } else {
                    format!("{}{SEP}{}", text(sim.at("device_name")), text(sim.at("runtime_name")))
                };
                self.msg = format!("{note}{to}{head}{later}");
                drop(self.sim.insert(it.name.clone(), sim));
            }
            Err(err) => self.msg = format!("{err:#}"),
        }
    }

    /// Pins `it`, or unpins it.
    pub(super) fn set_pin(&mut self, it: Item) {
        let pinned = !self.pins.contains(&it);
        match Self::req("pin.set", &it, json!({"pinned": pinned})) {
            Ok(_) => {
                self.msg = format!("{} {}", if pinned { "pinned" } else { "unpinned" }, it.name);
                if pinned {
                    self.pins.push(it);
                } else {
                    self.pins.retain(|pin| *pin != it);
                }
                self.rebuild_items();
            }
            Err(err) => self.msg = pin_error(&err),
        }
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
        if self.picked().is_none() {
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

    /// Every live process (`ended_at` null: an ended `collie exec` command stays in `status`),
    /// commands included, from anywhere, grouped by `SECTIONS`, under headers unless all are
    /// yours; then "recent": the ended `runs` of this repository, from any of its worktrees.
    pub(super) fn rebuild_running(&mut self) {
        let live = self
            .status
            .at("processes")
            .as_array()
            .into_iter()
            .flatten()
            .filter(|proc| proc["ended_at"].is_null());
        let mut running: Vec<(&'static str, Value)> = live
            .map(|proc| {
                let it = Item {
                    name: String::new(),
                    dir: text(&proc["dir"]).into(),
                    local: false,
                };
                (self.place(&it.dir, section(&self.root, &it, Some(proc))), proc.clone())
            })
            .collect();
        running.sort_by_key(|(section, _)| SECTIONS.iter().position(|x| x == section));
        let headed = running.iter().any(|(section, _)| *section != "yours");
        let mut rows: Vec<RunRow> = vec![];
        let mut last = "";
        for (section, proc) in running {
            if headed && section != last {
                rows.push(RunRow::Section(section));
            }
            last = section;
            rows.push(RunRow::Run(section, proc));
        }
        let recent: Vec<&Value> = self
            .runs
            .iter()
            .filter(|run| {
                let dir = Path::new(text(&run["dir"]));
                inside(&self.root, dir) || self.place(dir, "elsewhere") == "other worktrees"
            })
            .collect();
        let label = |run: &Value| {
            let dir = Path::new(text(&run["dir"]));
            let name = text(&run["target"]);
            if inside(&self.root, dir) {
                return name.to_owned();
            }
            let of_dir = dir.file_name().unwrap_or_default().to_string_lossy();
            format!("{name} {}", run["branch"].as_str().unwrap_or(&of_dir))
        };
        // Runs that ended since don't push the picked one out of the group.
        let kept = self
            .run
            .as_ref()
            .and_then(|id| recent.iter().position(|run| text(&run["id"]) == id))
            .map_or(0, |at| at.saturating_add(1));
        let state = match self.recent {
            Recent::Folded => Recent::Folded,
            Recent::Open(count) => Recent::Open(count.max(kept)),
        };
        match (state, recent.first()) {
            (_, None) => {}
            (Recent::Folded, Some(newest)) => {
                rows.push(RunRow::Folded((*newest).clone(), label(newest)));
            }
            (Recent::Open(count), Some(_)) => {
                rows.push(RunRow::Unfolded { older: recent.len() > count });
                rows.extend(
                    recent
                        .iter()
                        .take(count)
                        .map(|run| RunRow::RecentRun((*run).clone(), label(run))),
                );
            }
        }
        (self.recent, self.running) = (state, rows);
        if self.focus == Focus::Running
            && !self.has_run_rows()
            && self.status.at("processes").is_array()
        {
            self.focus_on(Focus::Logs);
        }
    }

    /// Every ended run, this session's (still in `status`) or recorded (`history`), from anywhere;
    /// the last to end first.
    fn rebuild_runs(&mut self) {
        let ended: Vec<Value> = self
            .status
            .at("processes")
            .as_array()
            .into_iter()
            .flatten()
            .filter(|proc| !proc["ended_at"].is_null())
            .cloned()
            .collect();
        let ids: HashSet<String> = ended.iter().map(|proc| text(&proc["id"]).to_owned()).collect();
        let mut runs: Vec<Value> = ended
            .into_iter()
            .chain(self.history.iter().filter(|run| !ids.contains(text(&run["id"]))).cloned())
            .collect();
        runs.sort_by_key(|run| Reverse(run["ended_at"].as_u64().unwrap_or_default()));
        self.runs = runs;
    }

    /// The process picked in the running block, while one is. Looked up in `status` too, so it
    /// stays shown when it ends.
    pub(super) fn picked(&self) -> Option<&Value> {
        let id = self.run.as_ref()?;
        self.status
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
    /// view holds only the last records. Err when the log is gone (pruned).
    pub(super) fn show_record(&mut self, id: String, cursor: Option<&str>) -> Result<()> {
        self.recent_from = None;
        if self.proc_id.as_ref() != Some(&id) {
            self.run = Some(id);
            self.sync();
        }
        let Some(since) = cursor else { return Ok(()) };
        let reply = request("logs", json!({"since": since}))?;
        let recs =
            serde_json::from_value::<Vec<Record>>(reply.at("records").clone()).unwrap_or_default();
        self.view = recs.into_iter().take(VIEW_CAP).map(Some).collect();
        self.rows_built = None;
        self.expanded.fold_rows();
        (self.scroll, self.cursor) = (usize::MAX, usize::MAX);
        Ok(())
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

    /// `section` as `section()` gives it, with `elsewhere` split into the repo's other worktrees
    /// and other projects.
    fn place(&self, dir: &Path, section: &'static str) -> &'static str {
        match section {
            "elsewhere"
                if self.repo(dir).is_some_and(|repo| self.repo(&self.root) == Some(repo)) =>
            {
                "other worktrees"
            }
            "elsewhere" => "other projects",
            other => other,
        }
    }

    /// The git dir that `dir`'s repo shares across its worktrees; None outside git (or gone). Asked
    /// once per dir.
    fn repo(&self, dir: &Path) -> Option<PathBuf> {
        let mut repos = self.repos.borrow_mut();
        let found = repos.entry(dir.to_path_buf()).or_insert_with(|| {
            let out = Command::new("git")
                .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
                .current_dir(dir)
                .output()
                .ok()?;
            out.status
                .success()
                .then(|| PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()))
        });
        found.clone()
    }

    /// Requests about `it` run in its own directory, so processes elsewhere resolve like local
    /// ones.
    pub(super) fn req(method: &str, it: &Item, mut params: Value) -> Result<Value> {
        *params.at_mut("target") = it.name.clone().into();
        *params.at_mut("cwd") = it.dir.to_string_lossy().into();
        request(method, params)
    }

    /// Reloads the stream when the shown process changed, and its results once it is an ended test
    /// run; leaves the tests tab when what is on show has none.
    pub(super) fn sync(&mut self) {
        let current = self.shown();
        let (id, pid) = (
            current.map(|proc| text(&proc["id"]).to_owned()),
            current.and_then(|proc| proc["pid"].as_u64()),
        );
        if self.container == ContainerTab::Tests && !self.has_tests() {
            self.container = ContainerTab::Logs;
        }
        if id == self.proc_id {
            self.pid = pid.or(self.pid);
            return self.load_report();
        }
        self.proc_id = id;
        self.pid = pid;
        self.view.clear();
        self.rows_built = None;
        self.expanded.fold_rows();
        self.scroll = 0;
        self.cursor = 0;
        let Some(shown_id) = self.proc_id.clone() else {
            return;
        };
        match request("logs", json!({"process": shown_id})) {
            Ok(reply) => {
                self.view = serde_json::from_value::<Vec<Record>>(reply.at("records").clone())
                    .unwrap_or_default()
                    .into_iter()
                    .map(Some)
                    .collect();
            }
            Err(err) => {
                self.msg = format!("{err:#}");
                // Unloaded, so the next status retries instead of waiting on the process's next
                // line.
                self.proc_id = None;
            }
        }
        self.load_report();
    }

    /// Asks the daemon for the simulator runtimes and the devices, in the background.
    fn fetch_sims(&self) {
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
                if reload && let Ok(reply) = request_with("history", json!({}), false) {
                    self.history = reply.at("runs").as_array().cloned().unwrap_or_default();
                }
                self.rebuild_items();
                self.refresh_tests();
                // For the tab's count; on (re)connect, like the history.
                if reload {
                    self.fetch_problems(false);
                }
                self.sync();
            }
            Some("gone") => self.status = Value::Null,
            Some("ran") => self.on_ran(frame),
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
            Some("log")
                if self
                    .proc_id
                    .as_deref()
                    .is_some_and(|id| text(frame.at("data").at("process")) == id) =>
            {
                if let Ok(record) = serde_json::from_value::<Record>(frame.at("data").clone()) {
                    // `scroll` and `cursor` count rows from the bottom, so while scrolled up, or
                    // with the cursor off the last line, they grow by the rows this record adds to
                    // `rows()` (0 when filtered out, one fewer when it takes over the metadata row
                    // of the record above) to keep the visible lines and the cursor's line still.
                    let width = self.logs_width();
                    let still = self.scroll > 0 || self.focus == Focus::Logs && self.cursor > 0;
                    let rows_before = still.then(|| self.rows(width).len());
                    self.view.push(Some(record));
                    if let Some(before) = rows_before {
                        let added = self.rows(width).len().saturating_sub(before);
                        self.scroll = self.scroll.saturating_add(added);
                        self.cursor = self.cursor.saturating_add(added);
                    }
                    let excess = self.view.len().saturating_sub(VIEW_CAP);
                    if excess > 0 {
                        drop(self.view.drain(..excess));
                        self.expanded.fold_rows();
                        if let Some((_, covered)) = &mut self.rows_built {
                            let gone = self.rows_cache.partition_point(|(_, i)| *i < excess);
                            drop(self.rows_cache.drain(..gone));
                            for (_, i) in &mut self.rows_cache {
                                *i = i.saturating_sub(excess);
                            }
                            *covered = covered.saturating_sub(excess);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    /// `on_event` for a `status` frame: the new status, and the history when a process left it.
    fn on_status(&mut self, frame: &Value) {
        let before = self.selected().cloned();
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
        let dropped =
            frame["dropped"] == true || !ids(&self.status).is_subset(&ids(&frame["data"]));
        self.status = frame["data"].clone();
        if dropped && let Ok(reply) = request_with("history", json!({}), false) {
            self.history = reply.at("runs").as_array().cloned().unwrap_or_default();
        }
        self.rebuild_items();
        self.refresh_tests();
        self.refresh_problems();
        if matches!(self.input, Some(Input::Runtime | Input::Device))
            && self.selected() != before.as_ref()
        {
            self.input = None;
        }
        // `subscribe` skipped log events to catch up: reload the tail, keeping the place unless
        // following.
        if frame["lagged"] == true {
            let kept = (self.scroll, self.cursor);
            self.proc_id = None;
            self.sync();
            if kept.0 > 0 {
                (self.scroll, self.cursor) = kept;
            }
        }
        self.sync();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui_core::text::Line;
    use ratatui_crossterm::crossterm::event::KeyCode;
    use std::mem;
    use std::os::unix::fs::symlink;
    use std::sync::mpsc;

    #[test]
    fn rows_split_into_yours_agents_and_elsewhere() {
        let root = Path::new("/w/repo");
        let it = |dir: &str, local: bool| Item { name: "x".into(), dir: dir.into(), local };
        let make_proc = |holder: &str, agent: Option<&str>, state: &str| {
            json!({
                "holder": holder, "agent": agent, "state": state
            })
        };
        let section_of = |item: &Item, run: Option<Value>| section(root, item, run.as_ref());
        // A target: idle or the human's run is yours, an agent's live run is the agents', and it
        // returns once ended.
        assert_eq!(section_of(&it("/w/repo", true), None), "yours");
        assert_eq!(
            section_of(&it("/w/repo", true), Some(make_proc("w1:p1", None, "running"))),
            "yours",
            "a pane without an agent"
        );
        assert_eq!(
            section_of(&it("/w/repo", true), Some(make_proc("host:42", None, "running"))),
            "yours",
            "a shell outside herdr"
        );
        assert_eq!(
            section_of(&it("/w/repo", true), Some(make_proc("w1:p2", Some("claude"), "building"))),
            "agents"
        );
        assert_eq!(
            section_of(&it("/w/repo", true), Some(make_proc("claude:s1", None, "running"))),
            "agents"
        );
        assert_eq!(
            section_of(&it("/w/repo", true), Some(make_proc("claude:s1", None, "exited"))),
            "yours"
        );
        // Processes that aren't targets: by holder inside the worktree (any subdir), else
        // elsewhere.
        assert_eq!(
            section_of(
                &it("/w/repo/crates/a", false),
                Some(make_proc("claude:s1", None, "exited"))
            ),
            "agents"
        );
        assert_eq!(
            section_of(&it("/w/repo", false), Some(make_proc("w1:p1", None, "running"))),
            "yours"
        );
        assert_eq!(
            section_of(&it("/w/repo-2", false), Some(make_proc("claude:s1", None, "running"))),
            "elsewhere",
            "a sibling worktree"
        );
        assert_eq!(
            section_of(&it("/w/other", false), Some(make_proc("w1:p1", None, "running"))),
            "elsewhere"
        );
        // A dir reached through a symlink is in the worktree it resolves into, either way round.
        let tmp = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/tmp/sections");
        drop(fs::remove_dir_all(&tmp));
        fs::create_dir_all(tmp.join("repo/sub")).unwrap();
        symlink(tmp.join("repo"), tmp.join("link")).unwrap();
        let via = |dir: &Path| Item { dir: dir.into(), ..it("", false) };
        let mine = Some(make_proc("w1:p1", None, "running"));
        assert_eq!(section(&tmp.join("repo"), &via(&tmp.join("link/sub")), mine.as_ref()), "yours");
        // `App` resolves its root once; a root reached through the link resolves to the repo.
        let link_root = fs::canonicalize(tmp.join("link")).unwrap();
        assert_eq!(section(&link_root, &via(&tmp.join("repo/sub")), mine.as_ref()), "yours");
        assert_eq!(section(&link_root, &via(&tmp.join("link/sub")), mine.as_ref()), "yours");
        assert_eq!(section(&link_root, &via(&tmp), mine.as_ref()), "elsewhere");
    }

    #[test]
    fn a_record_past_the_cap_shifts_the_cached_log_rows() {
        let mut app = App::new(mpsc::channel().0, "/w".into());
        app.proc_id = Some("p".into());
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
        app.proc_id = Some("p".into());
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
    fn the_running_block_lists_live_runs_then_the_ended_ones_of_this_repository() {
        let mut app = App::new(mpsc::channel().0, "/w/repo".into());
        let target = |name: &str| {
            let target = json!({
                "name": name, "ecosystem": "cargo", "dir": "/w/repo", "kind": "binary",
                "package": null, "needs_port": false, "port": null, "target_dir": null
            });
            serde_json::from_value::<Target>(target).unwrap()
        };
        app.local = vec![target("api"), target("web")];
        let make_proc =
            |id: &str, name: &str, dir: &str, kind: &str, holder: &str, ended: Option<u64>| {
                let state = if ended.is_some() { "exited" } else { "running" };
                json!({
                    "id": id, "target": name, "dir": dir, "kind": kind, "holder": holder,
                    "agent": null, "state": state, "since": id.parse::<u64>().unwrap(),
                    "ended_at": ended
                })
            };
        app.status = json!({"processes": [
            make_proc("1", "api", "/w/repo", "binary", "w1:p1", None),
            make_proc("2", "srv", "/w/other", "binary", "w1:p1", None),
            make_proc("3", "web", "/w/repo", "binary", "claude:s1", None),
            make_proc("4", "check", "/w/repo", "exec", "w1:p1", None),
            // Ended this session: still in `status`, not yet in `history`.
            make_proc("5", "web", "/w/repo", "binary", "w1:p1", Some(6)),
            make_proc("6", "check", "/w/repo", "exec", "w1:p1", Some(7)),
        ]});
        app.history = vec![
            make_proc("0", "api", "/w/repo", "binary", "w1:p1", Some(9)),
            make_proc("5", "web", "/w/repo", "binary", "w1:p1", Some(6)),
            make_proc("7", "srv", "/w/other", "binary", "w1:p1", Some(10)),
            make_proc("8", "web", "/w/fix", "binary", "w1:p1", Some(8)),
        ];
        app.repos.borrow_mut().extend([
            ("/w/repo".into(), Some("/w/repo/.git".into())),
            ("/w/fix".into(), Some("/w/repo/.git".into())),
            ("/w/other".into(), Some("/w/other/.git".into())),
        ]);
        app.recent = Recent::Open(3);
        app.rebuild_items();
        let rows = |pane: &App| -> Vec<String> {
            pane.running
                .iter()
                .map(|row| match row {
                    RunRow::Section(name) => format!("# {name}"),
                    RunRow::Run(section, run) => format!("{section} {}", text(&run["id"])),
                    RunRow::Folded(run, label) => format!("folded {} {label}", text(&run["id"])),
                    RunRow::Unfolded { older } => format!("unfolded, older: {older}"),
                    RunRow::RecentRun(run, label) => format!("{} {label}", text(&run["id"])),
                })
                .collect()
        };
        let live = [
            "# yours",
            "yours 1",
            "yours 4",
            "# agents",
            "agents 3",
            "# other projects",
            "other projects 2",
        ];
        let open = ["unfolded, older: true", "0 api", "8 web fix", "6 check"];
        assert_eq!(rows(&app), [&live[..], &open].concat(), "each id once, the last to end first");
        app.recent = Recent::Folded;
        app.rebuild_items();
        assert_eq!(rows(&app), [&live[..], &["folded 0 api"]].concat());
        assert_eq!(app.items.iter().map(|i| i.name.as_str()).collect::<Vec<_>>(), ["api", "web"]);
        assert_eq!(
            app.runs.iter().map(|run| text(&run["id"])).collect::<Vec<_>>(),
            ["7", "0", "8", "6", "5"]
        );
        // A picked process that ends stays picked, found in `status`; then in `history` once a
        // rerun drops it from `status`.
        app.run = Some("6".into());
        assert_eq!(app.picked().map(|run| text(&run["id"])), Some("6"));
        let six = app.status["processes"][5].clone();
        drop(app.status["processes"].as_array_mut().unwrap().pop());
        app.history.push(six);
        app.rebuild_items();
        assert_eq!(app.picked().map(|run| text(&run["id"])), Some("6"));
        // Found nowhere: no longer picked, so the view falls back to the selected target.
        drop(app.history.pop());
        app.rebuild_items();
        assert_eq!(app.run, None);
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

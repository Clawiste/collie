use super::fmt::text;
use super::{Act, App, Col, Expanded, Focus, Input, Item, Prompt, save_ui};
use crate::daemon::{At as _, Coded, state_dir, who};
use crate::eco::Level;
use crate::request;
use serde_json::json;
use std::collections::HashMap;

impl App {
    pub(super) fn act(&mut self, a: Act) {
        let item = self.current();
        match (a, item) {
            (Act::Past(i), _) => {
                let Some(id) = self.runs.get(i).map(|r| text(&r["id"]).to_owned()) else {
                    return;
                };
                (self.focus, self.tab) = (Focus::History, Focus::History);
                self.run = Some(id);
                self.sync();
            }
            (Act::Live(i), _) => {
                let Some(id) = self.running.get(i).map(|(_, p)| text(&p["id"]).to_owned()) else {
                    return;
                };
                self.focus = Focus::Running;
                self.run = Some(id);
                self.sync();
            }
            (Act::Select(i), _) => {
                (self.focus, self.tab) = (Focus::Targets, Focus::Targets);
                self.run = None;
                self.sel = i;
                self.sync();
            }
            (Act::Tab(t), _) => {
                if !self.sidebar {
                    self.act(Act::Sidebar);
                }
                (self.focus, self.tab) = (t, t);
                if t == Focus::Problems && self.problems.is_null() {
                    self.fetch_problems(false);
                }
            }
            (Act::Sidebar, _) => {
                self.sidebar = !self.sidebar;
                if !self.sidebar {
                    self.focus_on(Focus::Logs);
                }
                if let Err(e) = save_ui(&state_dir().join("tui.json"), &self.meta, self.sidebar) {
                    self.msg = format!("couldn't save the sidebar choice: {e}");
                }
            }
            (
                a @ (Act::Test(_)
                | Act::Check(_)
                | Act::View(_)
                | Act::Failure(..)
                | Act::Problem(_)
                | Act::ProblemsNew(_)
                | Act::ProblemsKind(_)),
                _,
            ) => self.act_tree(a),
            (Act::Run(_) | Act::Take(_), Some(it)) if self.shown_exec() => {
                self.msg =
                    format!("{} is a `collie exec` command: rerun it with collie exec", it.name);
            }
            (a @ (Act::Run(_) | Act::Take(_)), Some(it)) => self.run_target(a, it),
            // `stop` goes by name, so it would hit the target's live run instead.
            (Act::Stop, Some(it)) if self.pinned().is_some_and(|p| !p["ended_at"].is_null()) => {
                self.msg = format!("this run of {} has ended", it.name);
            }
            (Act::Stop, Some(it)) => {
                self.msg = match Self::req("stop", &it, json!({})) {
                    Ok(_) => format!("stopped {}", it.name),
                    Err(e) => format!("{e:#}"),
                }
            }
            (Act::Open, Some(it)) => self.open_target(&it),
            (Act::Mark, _) => self.view.push(None),
            (Act::Level(l), _) => self.level = l,
            (Act::Source(s), _) => self.source = s,
            (a @ (Act::Lease(_) | Act::Release(_) | Act::Renew(_)), _) => self.act_dibs(&a),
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
                a @ (Act::Edit(_)
                | Act::Pick(_)
                | Act::Runtime(_)
                | Act::Head(_)
                | Act::Slim(_)
                | Act::Meta(_)),
                _,
            ) => self.act_input(a),
            (Act::Cursor(n), _) => {
                self.focus = Focus::Logs;
                self.cursor = n;
                self.park_cursor();
            }
            (Act::Run(_) | Act::Take(_) | Act::Stop | Act::Open, None) => {}
        }
    }

    /// `act` for the tests and problems tabs and a test run's report.
    fn act_tree(&mut self, a: Act) {
        match a {
            Act::Test(i) => {
                let rows = self.tree_rows();
                let Some(row) = rows.get(i) else { return };
                let name = row.key.split('\t').next().unwrap_or_default();
                if let Some(t) = self.items.iter().position(|it| it.name == name) {
                    self.sel = t;
                }
                (self.test_sel, self.focus, self.tab, self.run) =
                    (i, Focus::Tests, Focus::Tests, None);
                self.sync();
            }
            Act::Check(i) => {
                self.act(Act::Test(i));
                let rows = self.tree_rows();
                let Some((row, id)) = rows.get(i).and_then(|r| Some((r, self.row_id(r)?))) else {
                    return;
                };
                let target = format!("{}\t", row.key.split('\t').next().unwrap_or_default());
                self.marks.retain(|m| m.starts_with(&target));
                let key = format!("{target}{id}");
                if !self.marks.remove(&key) {
                    _ = self.marks.insert(key);
                }
            }
            Act::View(on) => (self.report, self.logs_for) = (Some(on), None),
            Act::Failure(id, cursor) => {
                self.logs_for = Some(id.clone());
                if let Err(e) = self.show_record(id, cursor.as_deref()) {
                    self.msg = format!("{e:#}");
                }
                self.focus = Focus::Logs;
                if cursor.is_none() {
                    self.level = Some(Level::Error);
                }
            }
            Act::Problem(i) => {
                (self.problems_sel, self.focus, self.tab) = (i, Focus::Problems, Focus::Problems);
                let rows = self.problem_rows();
                let source = rows
                    .get(i)
                    .and_then(|r| r.item.as_ref())
                    .map(|p| p.at("sources").at(0).clone())
                    .filter(serde_json::Value::is_object);
                if let Some(s) = source {
                    // Its record, also from a failing test run, which would show its report
                    // instead.
                    self.logs_for = Some(text(s.at("process")).into());
                    if self
                        .show_record(text(s.at("process")).into(), s.at("cursor").as_str())
                        .is_err()
                    {
                        self.msg = "log no longer kept".into();
                    }
                }
            }
            Act::ProblemsNew(on) => (self.problems_new, self.problems_sel) = (on, 0),
            Act::ProblemsKind(k) => {
                (self.problems_kind, self.problems_sel) =
                    (if self.problems_kind == Some(k) { None } else { Some(k) }, 0);
            }
            Act::Select(_)
            | Act::Run(_)
            | Act::Take(_)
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
            | Act::Past(_)
            | Act::Live(_)
            | Act::Tab(_)
            | Act::Sidebar => {}
        }
    }

    /// `act`'s `Run` or `Take` (`a`) of `it`: asks to take it over when someone else holds it.
    fn run_target(&mut self, a: Act, it: Item) {
        self.prompt = None;
        let env: HashMap<_, _> = std::env::vars().collect();
        let take = matches!(a, Act::Take(_));
        let (Act::Run(only) | Act::Take(only)) = a else {
            return;
        };
        let what = if only.is_empty() {
            String::new()
        } else {
            format!(" ({} of its tests)", only.len())
        };
        let marked = self.marked();
        match Self::req("run", &it, json!({"env": env, "take": take, "only": only})) {
            Ok(_) => {
                if !marked.is_empty()
                    && marked.len() == only.len()
                    && marked.iter().all(|m| only.contains(m))
                {
                    self.marks.clear();
                }
                self.msg = format!("started {}{what}", it.name);
            }
            Err(e) if e.downcast_ref::<Coded>().is_some_and(|c| c.0 == "held") => {
                let by = self
                    .proc_of(&it)
                    .map_or(String::new(), |p| who(text(&p["holder"]), p["agent"].as_str()));
                self.prompt = Some(Prompt::Take(it, by, only));
            }
            Err(e) => self.msg = format!("{e:#}"),
        }
    }

    /// Opens `it`'s port in the browser, or its running simulator in `DeviceHub`.
    fn open_target(&mut self, it: &Item) {
        let p = self.proc_of(it);
        let port = p.and_then(|p| p.at("port").as_u64());
        let live =
            p.is_some_and(|p| matches!(text(p.at("state")), "running" | "building" | "queued"));
        let sim = p.filter(|_| live).and_then(|p| {
            Some((
                p.at("simulator").at("udid").as_str()?.to_owned(),
                text(p.at("simulator").at("name")).to_owned(),
            ))
        });
        self.msg = match (port, sim) {
            (Some(port), _) => {
                let opener = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
                let url = format!("http://localhost:{port}");
                match std::process::Command::new(opener)
                    .arg(&url)
                    .stderr(std::process::Stdio::null())
                    .spawn()
                {
                    Ok(_) => format!("opened {url}"),
                    Err(e) => format!("{opener}: {e}"),
                }
            }
            (None, Some((udid, name))) => {
                let url = format!("devices://device/open?id={udid}");
                match std::process::Command::new("open")
                    .arg(&url)
                    .stderr(std::process::Stdio::null())
                    .spawn()
                {
                    Ok(_) => format!("opened DeviceHub on {name}"),
                    Err(e) => format!("open: {e}"),
                }
            }
            (None, None) => format!("{} has no port or running simulator", it.name),
        }
    }

    /// `act` for a lease in the dibs tab: its prompt, and releasing or renewing it.
    fn act_dibs(&mut self, a: &Act) {
        match *a {
            Act::Lease(id) => {
                if let Some(i) = self
                    .status
                    .at("leases")
                    .as_array()
                    .into_iter()
                    .flatten()
                    .position(|l| l["id"] == id)
                {
                    (self.dibs_sel, self.focus) = (i, Focus::Dibs);
                }
                self.prompt = Some(Prompt::Lease(id));
            }
            Act::Release(id) => {
                self.prompt = None;
                self.msg = match request("lease.release", json!({"id": id})) {
                    Ok(_) => format!("released dibs {id}"),
                    Err(e) => format!("{e:#}"),
                }
            }
            Act::Renew(id) => {
                self.prompt = None;
                self.msg = match request("lease.renew", json!({"id": id})) {
                    Ok(_) => format!("renewed dibs {id} for 2h"),
                    Err(e) => format!("{e:#}"),
                }
            }
            Act::Select(_)
            | Act::Run(_)
            | Act::Take(_)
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
            | Act::Past(_)
            | Act::Live(_)
            | Act::Tab(_)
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

    /// `act` for the inputs: opening one, picking from the open list, and the simulator and
    /// metadata toggles.
    fn act_input(&mut self, a: Act) {
        match a {
            // The destination list still opens with physical devices when no runtime is installed.
            Act::Edit(i @ (Input::Runtime | Input::Device))
                if self.runtimes.as_ref().is_none_or(|r| {
                    r.is_empty() && (i == Input::Device || self.physical.is_empty())
                }) =>
            {
                self.msg = if self.runtimes.is_none() {
                    "loading simulators…"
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
                if devices.iter().any(|d| d.at("id") == cur.at("device")) {
                    return self.set_sim(
                        &it,
                        &json!({"device": cur.at("device"), "runtime": rt.at("id")}),
                        "",
                    );
                }
                // The runtime's first iPhone stands in for a device it doesn't support.
                let Some(dev) = devices
                    .iter()
                    .find(|d| text(d.at("name")).starts_with("iPhone"))
                    .or_else(|| devices.first())
                else {
                    return;
                };
                let note = format!(
                    "{} isn't on {} — using ",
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
                if let Some((it, _)) = self.sim_choice().filter(|(_, c)| c["slim"].is_null() == on)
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
                if let Err(e) = save_ui(&state_dir().join("tui.json"), &self.meta, self.sidebar) {
                    self.msg = format!("couldn't save the metadata choice: {e}");
                }
            }
            Act::Select(_)
            | Act::Run(_)
            | Act::Take(_)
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
            | Act::Past(_)
            | Act::Live(_)
            | Act::Tab(_)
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

    /// Picks row `i` of the open runtime or device list.
    fn pick_row(&mut self, i: usize) {
        match (self.input, self.sim_choice()) {
            (Some(Input::Runtime), Some((it, _)))
                if let Some(d) = self.physical_row(i).cloned() =>
            {
                if d.at("state") == "unavailable" {
                    self.msg = format!(
                        "{} is unavailable: unlock it and bring it onto this Mac's network, or \
                        connect it by cable",
                        text(d.at("name"))
                    );
                    return;
                }
                self.input = None;
                self.set_sim(&it, &json!({"physical": d.at("udid")}), "");
            }
            (Some(Input::Runtime), Some(_)) => {
                let Some(id) =
                    self.runtimes.iter().flatten().nth(i).map(|r| text(&r["id"]).to_owned())
                else {
                    return;
                };
                self.input = None;
                self.act(Act::Runtime(id));
            }
            (Some(Input::Device), Some((it, cur))) => match self.matches().get(i) {
                Some(d) => {
                    self.input = None;
                    self.set_sim(
                        &it,
                        &json!({"device": d.at("id"), "runtime": cur.at("runtime")}),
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

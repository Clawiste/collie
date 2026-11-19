use super::fmt::text;
use super::{Act, App, Col, Expanded, Focus, Input, Item, Prompt, TABS, save_ui};
use crate::daemon::{Coded, state_dir, who};
use crate::eco::Level;
use crate::request;
use ratatui_core::layout::Position;
use ratatui_core::style::Modifier;
use ratatui_crossterm::crossterm::event::{KeyCode, MouseButton, MouseEvent, MouseEventKind};
use serde_json::json;
use std::collections::{HashMap, HashSet};

/// Every key and mouse action as the help screen (`?`) lists them: where it works, the key, what
/// it does. Here, beside `key`, so a key added to one is added to the other.
pub(super) const KEYS: [(&str, &str, &str); 53] = [
    ("anywhere", "q", "quit"),
    ("anywhere", "?", "these keys; ? or esc closes"),
    ("anywhere", "tab ⇧tab", "next / previous block"),
    ("anywhere", "1-5", "targets, tests, history, dibs, problems"),
    ("anywhere", "z", "hide / show the sidebar"),
    ("anywhere", "j/k ↑/↓", "move in the focused list"),
    ("anywhere", "r", "run, build or restart"),
    ("anywhere", "F", "rerun the failed tests"),
    ("anywhere", "s", "stop"),
    ("anywhere", "o", "open its port or simulator"),
    ("anywhere", "t", "a test run's report / logs"),
    ("anywhere", "f", "filter the logs"),
    ("anywhere", "/", "search the logs"),
    ("anywhere", "v", "metadata columns"),
    ("running, history", "←/→", "previous / next section"),
    ("logs", "j/k ↑/↓", "move the cursor a record"),
    ("logs", "enter", "expand / fold the record"),
    ("logs", "esc", "back to the sidebar"),
    ("logs, from anywhere", "m", "add a mark"),
    ("logs, from anywhere", "[ ]", "older / newer mark"),
    ("logs, from anywhere", "n N", "older / newer match"),
    ("logs, from anywhere", "e", "expand all / none"),
    ("logs, from anywhere", "c", "clear"),
    ("logs, from anywhere", "g G", "top / end (home end)"),
    ("logs, from anywhere", "pgup pgdn", "a page up / down"),
    ("report", "j/k ↑/↓", "select a failure"),
    ("report", "enter", "open it in the logs"),
    ("report", "r", "rerun it"),
    ("tests tab", "enter", "fold / open a failure"),
    ("tests tab", "←/→", "fold / unfold"),
    ("tests tab", "space", "mark a test or group"),
    ("tests tab", "r", "run it, or the marked"),
    ("tests tab", "esc", "unmark all"),
    ("problems tab", "enter", "edit at the line / fold"),
    ("problems tab", "←/→", "fold / unfold"),
    ("problems tab", "b", "new only / all"),
    ("problems tab", "w", "next kind"),
    ("problems tab", "u", "rescan"),
    ("dibs tab", "enter", "release (x) / renew (n)"),
    ("simulator", "d", "pick a device"),
    ("simulator", "i", "pick a runtime or device"),
    ("simulator", "h", "head on / off"),
    ("lists, prompts", "enter", "pick"),
    ("lists, prompts", "esc", "close / cancel"),
    ("lists, prompts", "type", "filter the devices"),
    ("lists, prompts", "space", "flip a metadata column"),
    ("lists, prompts", "y", "take over a held target"),
    ("lists, prompts", "n", "don't take it over"),
    ("mouse", "click", "a row, button or chip"),
    ("mouse", "click", "a log line: the cursor"),
    ("mouse", "click", "a long record: expand"),
    ("mouse", "click", "outside a popup: close"),
    ("mouse", "wheel", "move a list; scroll the help, logs"),
];

impl App {
    /// False to quit.
    pub(super) fn key(&mut self, k: KeyCode) -> bool {
        if self.list_open() {
            self.key_list(k);
            return true;
        }
        if self.input == Some(Input::Meta) {
            self.key_meta(k);
            return true;
        }
        if self.input == Some(Input::Help) {
            match k {
                KeyCode::Char('?') | KeyCode::Esc => self.input = None,
                KeyCode::Char('j') | KeyCode::Down => self.pick += 1,
                KeyCode::Char('k') | KeyCode::Up => self.pick = self.pick.saturating_sub(1),
                _ => {}
            }
            return true;
        }
        if let Some(input) = self.input {
            self.key_text(input, k);
            return true;
        }
        if let Some(p) = &self.prompt {
            let a = match (p, k) {
                (Prompt::Take(_, _, only), KeyCode::Char('y')) => Some(Act::Take(only.clone())),
                (Prompt::Lease(id), KeyCode::Char('x')) => Some(Act::Release(*id)),
                (Prompt::Lease(id), KeyCode::Char('n')) => Some(Act::Renew(*id)),
                (_, KeyCode::Esc | KeyCode::Char('n')) => Some(Act::Cancel),
                _ => None,
            };
            if let Some(a) = a {
                self.act(a);
            }
            return true;
        }
        match k {
            KeyCode::Char('q') => return false,
            KeyCode::Char('?') => self.act(Act::Edit(Input::Help)),
            KeyCode::Char('z') => self.act(Act::Sidebar),
            KeyCode::Char(c @ '1'..='5') => {
                self.act(Act::Tab(TABS["12345".find(c).unwrap_or_default()].0));
            }
            KeyCode::Tab if self.sidebar => self.cycle_focus(false),
            KeyCode::BackTab if self.sidebar => self.cycle_focus(true),
            KeyCode::Esc if self.focus == Focus::Logs && self.sidebar => {
                self.focus = match (self.live_row(), &self.run) {
                    (Some(_), _) => Focus::Running,
                    (None, Some(_)) => Focus::History,
                    (None, None) => self.tab,
                };
                if self.focus == Focus::History {
                    self.tab = Focus::History;
                }
            }
            KeyCode::Char('t')
                if self.shown().is_some_and(|p| p["kind"] == "test" || !p["tests"].is_null()) =>
            {
                self.act(Act::View(!self.report_on()));
            }
            KeyCode::Char('j') | KeyCode::Down if self.focus == Focus::Logs && self.report_on() => {
                self.report_sel =
                    (self.report_sel + 1).min(self.report_failures().len().saturating_sub(1));
            }
            KeyCode::Char('k') | KeyCode::Up if self.focus == Focus::Logs && self.report_on() => {
                self.report_sel = self.report_sel.saturating_sub(1);
            }
            KeyCode::Enter if self.focus == Focus::Logs && self.report_on() => {
                let f = self.report_failures().get(self.report_sel).map(|t| {
                    (
                        text(&t["process"]).to_owned(),
                        t["failure"]["cursor"].as_str().map(String::from),
                    )
                });
                let build = self
                    .shown()
                    .filter(|p| p["stage"] == "unbuilt" && !p["ended_at"].is_null())
                    .map(|p| (text(&p["id"]).to_owned(), None));
                if let Some((id, cursor)) = f.or(build) {
                    self.act(Act::Failure(id, cursor));
                }
            }
            KeyCode::Char('j') | KeyCode::Down if self.focus == Focus::Logs => {
                self.step_record(true);
            }
            KeyCode::Char('k') | KeyCode::Up if self.focus == Focus::Logs => {
                self.step_record(false);
            }
            KeyCode::Enter if self.focus == Focus::Logs => self.toggle_at_cursor(),
            KeyCode::Enter if self.focus == Focus::Dibs => {
                if let Some(id) = self.status["leases"][self.dibs_sel]["id"].as_u64() {
                    self.act(Act::Lease(id));
                }
            }
            _ => self.key_tabs(k),
        }
        true
    }

    /// `key` while the runtime or device list is open.
    fn key_list(&mut self, k: KeyCode) {
        let device = self.input == Some(Input::Device);
        let last = self.list().0.len().saturating_sub(1);
        match k {
            KeyCode::Down | KeyCode::Tab => {
                self.pick = if self.pick >= last { 0 } else { self.pick + 1 }
            }
            KeyCode::Up | KeyCode::BackTab => {
                self.pick = if self.pick == 0 { last } else { self.pick - 1 }
            }
            KeyCode::Char('j') if !device => self.pick = (self.pick + 1).min(last),
            KeyCode::Char('k') if !device => self.pick = self.pick.saturating_sub(1),
            // ponytail: pages by the log pane's height, which the list's height tracks; store the
            // list height if they drift
            KeyCode::PageDown => self.pick = (self.pick + self.page.max(1)).min(last),
            KeyCode::PageUp => self.pick = self.pick.saturating_sub(self.page.max(1)),
            KeyCode::Char(c) if device => {
                self.device.push(c);
                self.pick = 0;
            }
            KeyCode::Backspace if device => {
                self.device.pop();
                self.pick = 0;
            }
            KeyCode::Enter => self.act(Act::Pick(self.pick)),
            KeyCode::Esc => self.input = None,
            _ => {}
        }
    }

    /// `key` while the metadata toggles are open.
    fn key_meta(&mut self, k: KeyCode) {
        match k {
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => {
                self.pick = (self.pick + 1) % Col::ALL.len();
            }
            KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => {
                self.pick = (self.pick + Col::ALL.len() - 1) % Col::ALL.len();
            }
            KeyCode::Enter | KeyCode::Char(' ') => self.act(Act::Meta(self.pick)),
            KeyCode::Esc | KeyCode::Char('v') => self.input = None,
            _ => {}
        }
    }

    /// `key` while `input`, the filter or the search, is being typed into.
    fn key_text(&mut self, input: Input, k: KeyCode) {
        let s = if input == Input::Filter {
            &mut self.filter
        } else {
            &mut self.search
        };
        match k {
            KeyCode::Char(c) => s.push(c),
            KeyCode::Backspace => _ = s.pop(),
            KeyCode::Enter | KeyCode::Esc => self.input = None,
            _ => {}
        }
    }

    /// `key` in the problems and tests tabs; any other key goes on to `key_actions`.
    fn key_tabs(&mut self, k: KeyCode) {
        match k {
            KeyCode::Enter | KeyCode::Left | KeyCode::Right if self.focus == Focus::Problems => {
                let rows = self.problem_rows();
                let Some(row) = rows.get(self.problems_sel) else {
                    return;
                };
                let unfolded = rows.get(self.problems_sel + 1).is_some_and(|r| r.depth == 1);
                match (&row.item, k) {
                    (Some(p), KeyCode::Enter) if p["path"] == "" => {
                        self.msg = "no file to open: the build failed without one".into();
                    }
                    (Some(p), KeyCode::Enter) if p["resolved"] == false => {
                        self.msg = format!("{} isn't in this worktree", text(&p["path"]));
                    }
                    (Some(p), KeyCode::Enter) => {
                        self.edit(text(&p["path"]), p["line"].as_u64().unwrap_or(1));
                    }
                    (Some(_), KeyCode::Left) => {
                        self.problems_sel = rows[..self.problems_sel]
                            .iter()
                            .rposition(|r| r.depth == 0)
                            .unwrap_or(0);
                    }
                    (None, KeyCode::Enter) => {
                        _ = self.open.remove(&row.key) || self.open.insert(row.key.clone());
                    }
                    (None, KeyCode::Left) if unfolded => {
                        _ = self.open.remove(&row.key) || self.open.insert(row.key.clone());
                    }
                    (None, KeyCode::Right) if !unfolded => {
                        _ = self.open.remove(&row.key) || self.open.insert(row.key.clone());
                    }
                    _ => {}
                }
            }
            KeyCode::Char('w') if self.focus == Focus::Problems => {
                let kinds = ["error", "warning", "lint", "todo"];
                let next = self
                    .problems_kind
                    .and_then(|kind| kinds.iter().position(|x| *x == kind))
                    .map_or_else(|| Some(kinds[0]), |i| kinds.get(i + 1).copied());
                (self.problems_kind, self.problems_sel) = (next, 0);
            }
            KeyCode::Char('b')
                if self.focus == Focus::Problems && !self.problems["new_totals"].is_null() =>
            {
                self.act(Act::ProblemsNew(!self.problems_new));
            }
            KeyCode::Char('u') if self.focus == Focus::Problems => self.fetch_problems(true),
            KeyCode::Enter if self.focus == Focus::Tests => {
                let rows = self.tree_rows();
                let Some(row) = rows.get(self.test_sel) else {
                    return;
                };
                match &row.item {
                    Some(t) if t["status"] == "failed" => self.act(Act::Failure(
                        text(&t["process"]).into(),
                        t["failure"]["cursor"].as_str().map(String::from),
                    )),
                    None if !self.open.remove(&row.key) => _ = self.open.insert(row.key.clone()),
                    _ => {}
                }
            }
            KeyCode::Left if self.focus == Focus::Tests => {
                let rows = self.tree_rows();
                let Some(row) = rows.get(self.test_sel) else {
                    return;
                };
                if row.item.is_some() || !self.open.remove(&row.key) {
                    let parent = rows[..self.test_sel].iter().rposition(|r| r.depth < row.depth);
                    self.test_sel = parent.unwrap_or(self.test_sel);
                }
            }
            KeyCode::Right if self.focus == Focus::Tests => {
                if let Some(row) = self.tree_rows().get(self.test_sel).filter(|r| r.item.is_none())
                {
                    self.open.insert(row.key.clone());
                }
            }
            _ => self.key_actions(k),
        }
    }

    /// `key`'s keys that `key_tabs` leaves: moving, running, the simulator, and scrolling and
    /// searching the logs.
    fn key_actions(&mut self, k: KeyCode) {
        match k {
            KeyCode::Left => self.section_jump(false),
            KeyCode::Right => self.section_jump(true),
            KeyCode::Char('v') => self.act(Act::Edit(Input::Meta)),
            KeyCode::Char('j') | KeyCode::Down => self.step(true),
            KeyCode::Char('k') | KeyCode::Up => self.step(false),
            KeyCode::Char('r' | 'R')
                if self.focus == Focus::Logs
                    && self.report_on()
                    && !self.report_failures().is_empty() =>
            {
                let id = self
                    .report_failures()
                    .get(self.report_sel)
                    .and_then(|t| t["id"].as_str().map(String::from));
                self.act(Act::Run(id.into_iter().collect()));
            }
            KeyCode::Char('r' | 'R') if self.focus == Focus::Tests && self.marked().is_empty() => {
                let id = self.tree_rows().get(self.test_sel).and_then(|r| self.row_id(r));
                self.act(Act::Run(id.into_iter().collect()));
            }
            KeyCode::Char('r' | 'R') => self.act(Act::Run(self.marked())),
            KeyCode::Char('F') if !self.failed_ids().is_empty() => {
                self.act(Act::Run(self.failed_ids()));
            }
            KeyCode::Char(' ') if self.focus == Focus::Tests => self.act(Act::Check(self.test_sel)),
            KeyCode::Esc if self.focus == Focus::Tests => self.marks.clear(),
            KeyCode::Char('s') => self.act(Act::Stop),
            KeyCode::Char('o') => self.act(Act::Open),
            KeyCode::Char('m') => self.act(Act::Mark),
            KeyCode::Char('f') => self.act(Act::Edit(Input::Filter)),
            KeyCode::Char('/') => self.act(Act::Edit(Input::Search)),
            KeyCode::Char('d')
                if self.sim_choice().is_some_and(|(_, c)| !c["physical"].is_object()) =>
            {
                self.act(Act::Edit(Input::Device));
            }
            KeyCode::Char('h') => {
                if let Some((_, cur)) =
                    self.sim_choice().filter(|(_, c)| !c["physical"].is_object())
                {
                    self.act(Act::Head(cur["head"] != true));
                }
            }
            KeyCode::Char('i') if self.sim_choice().is_some() => {
                self.act(Act::Edit(Input::Runtime));
            }
            // `rows()` reverses matching lines; matching the row text instead would also hit the
            // metadata columns.
            KeyCode::Char('n') => {
                self.jump(true, |_, (l, _)| l.style.add_modifier.contains(Modifier::REVERSED));
            }
            KeyCode::Char('N') => {
                self.jump(false, |_, (l, _)| l.style.add_modifier.contains(Modifier::REVERSED));
            }
            KeyCode::Char('[') => self.jump(true, |app, (_, i)| app.view[*i].is_none()),
            KeyCode::Char(']') => self.jump(false, |app, (_, i)| app.view[*i].is_none()),
            KeyCode::Char('g') | KeyCode::Home => self.scroll = usize::MAX,
            KeyCode::Char('G') | KeyCode::End => self.scroll = 0,
            KeyCode::PageUp => self.scroll += self.page,
            KeyCode::PageDown => self.scroll = self.scroll.saturating_sub(self.page),
            KeyCode::Char('e') => {
                self.expanded = match self.expanded {
                    Expanded::Rows(_) => Expanded::All,
                    Expanded::All => Expanded::Rows(HashSet::new()),
                };
            }
            KeyCode::Char('c') => {
                self.view.clear();
                self.expanded.fold_rows();
                self.scroll = 0;
            }
            _ => {}
        }
    }

    pub(super) fn mouse(&mut self, m: MouseEvent) {
        let at = Position::new(m.column, m.row);
        let last = self.list().0.len().saturating_sub(1);
        match m.kind {
            MouseEventKind::ScrollUp if self.list_open() => self.pick = self.pick.saturating_sub(3),
            MouseEventKind::ScrollDown if self.list_open() => self.pick = (self.pick + 3).min(last),
            MouseEventKind::ScrollUp if self.input == Some(Input::Help) => {
                self.pick = self.pick.saturating_sub(3);
            }
            MouseEventKind::ScrollDown if self.input == Some(Input::Help) => self.pick += 3,
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some((_, a)) = self.hits.iter().rev().find(|(r, _)| r.contains(at)).cloned()
                {
                    self.act(a);
                }
            }
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                if self.running_area.contains(at) || self.tabs_area.contains(at) =>
            {
                self.focus = if self.running_area.contains(at) {
                    Focus::Running
                } else {
                    self.tab
                };
                self.step(m.kind == MouseEventKind::ScrollDown);
            }
            MouseEventKind::ScrollUp if self.logs_area.contains(at) => self.scroll += 3,
            MouseEventKind::ScrollDown if self.logs_area.contains(at) => {
                self.scroll = self.scroll.saturating_sub(3);
            }
            _ => {}
        }
    }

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
                    rows.insert(i);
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
                    self.marks.insert(key);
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
                    .map(|p| p["sources"][0].clone())
                    .filter(serde_json::Value::is_object);
                if let Some(s) = source {
                    // Its record, also from a failing test run, which would show its report
                    // instead.
                    self.logs_for = Some(text(&s["process"]).into());
                    if self.show_record(text(&s["process"]).into(), s["cursor"].as_str()).is_err() {
                        self.msg = "log no longer kept".into();
                    }
                }
            }
            Act::ProblemsNew(on) => (self.problems_new, self.problems_sel) = (on, 0),
            Act::ProblemsKind(k) => {
                (self.problems_kind, self.problems_sel) =
                    (if self.problems_kind == Some(k) { None } else { Some(k) }, 0);
            }
            _ => {}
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
        let port = p.and_then(|p| p["port"].as_u64());
        let live =
            p.is_some_and(|p| matches!(text(&p["state"]), "running" | "building" | "queued"));
        let sim = p.filter(|_| live).and_then(|p| {
            Some((
                p["simulator"]["udid"].as_str()?.to_owned(),
                text(&p["simulator"]["name"]).to_owned(),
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
                if let Some(i) = self.status["leases"]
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
            _ => {}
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
                let devices = rt["devices"].as_array().cloned().unwrap_or_default();
                if devices.iter().any(|d| d["id"] == cur["device"]) {
                    return self.set_sim(
                        &it,
                        &json!({"device": cur["device"], "runtime": rt["id"]}),
                        "",
                    );
                }
                // The runtime's first iPhone stands in for a device it doesn't support.
                let Some(dev) = devices
                    .iter()
                    .find(|d| text(&d["name"]).starts_with("iPhone"))
                    .or_else(|| devices.first())
                else {
                    return;
                };
                let note = format!(
                    "{} isn't on {} — using ",
                    text(&cur["device_name"]),
                    text(&rt["name"])
                );
                self.set_sim(&it, &json!({"device": dev["id"], "runtime": rt["id"]}), &note);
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
                    self.meta.shown.insert(col);
                }
                if let Err(e) = save_ui(&state_dir().join("tui.json"), &self.meta, self.sidebar) {
                    self.msg = format!("couldn't save the metadata choice: {e}");
                }
            }
            _ => {}
        }
    }

    /// Picks row `i` of the open runtime or device list.
    fn pick_row(&mut self, i: usize) {
        match (self.input, self.sim_choice()) {
            (Some(Input::Runtime), Some((it, _)))
                if let Some(d) = self.physical_row(i).cloned() =>
            {
                if d["state"] == "unavailable" {
                    self.msg = format!(
                        "{} is unavailable: unlock it and bring it onto this Mac's network, or \
                        connect it by cable",
                        text(&d["name"])
                    );
                    return;
                }
                self.input = None;
                self.set_sim(&it, &json!({"physical": d["udid"]}), "");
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
                    self.set_sim(&it, &json!({"device": d["id"], "runtime": cur["runtime"]}), "");
                }
                None => {
                    self.msg = format!(
                        "no device matching \"{}\" on {}",
                        self.device,
                        text(&cur["runtime_name"])
                    );
                }
            },
            _ => self.input = None,
        }
    }

    /// The pinned run's row in the history.
    pub(super) fn run_row(&self) -> Option<usize> {
        let id = self.run.as_ref()?;
        self.runs.iter().position(|r| text(&r["id"]) == id)
    }

    /// The pinned process's row in the running block.
    pub(super) fn live_row(&self) -> Option<usize> {
        let id = self.run.as_ref()?;
        self.running.iter().position(|(_, p)| text(&p["id"]) == id)
    }

    /// The dibs tab's selectable rows: leases, not queue waiters.
    pub(super) fn leases(&self) -> usize {
        self.status["leases"].as_array().map_or(0, Vec::len)
    }

    /// The logs keep what shows; the targets tab shows its selection's latest run; the running
    /// block and the history pin their first row unless one is.
    fn focus_on(&mut self, f: Focus) {
        match f {
            Focus::Logs => {
                self.focus = f;
                self.cursor = self.scroll;
            }
            Focus::Running => self.act(Act::Live(self.live_row().unwrap_or(0))),
            Focus::Targets => self.act(Act::Select(self.sel)),
            Focus::History => self.act(Act::Past(self.run_row().unwrap_or(0))),
            Focus::Tests | Focus::Dibs | Focus::Problems => self.focus = f,
        }
    }

    /// Tab order, as the sidebar stacks them: the open tab → running → logs, skipping an empty
    /// list.
    fn cycle_focus(&mut self, back: bool) {
        let order = [self.tab, Focus::Running, Focus::Logs];
        let at = order.iter().position(|f| *f == self.focus).unwrap_or(0);
        for k in 1..order.len() {
            let f = order[if back {
                (at + order.len() - k) % order.len()
            } else {
                (at + k) % order.len()
            }];
            let empty = match f {
                Focus::Running => self.running.is_empty(),
                Focus::Targets => self.items.is_empty(),
                Focus::History => self.runs.is_empty(),
                Focus::Dibs => self.leases() == 0,
                Focus::Tests | Focus::Problems | Focus::Logs => false,
            };
            if !empty {
                return self.focus_on(f);
            }
        }
    }

    /// Moves one row within the focused list; to the first row of the running block or the history
    /// while the pin is elsewhere.
    fn step(&mut self, down: bool) {
        let to = |at: Option<usize>, len: usize| match at {
            None => 0,
            Some(at) if down => (at + 1).min(len.saturating_sub(1)),
            Some(at) => at.saturating_sub(1),
        };
        match self.focus {
            Focus::Running => self.act(Act::Live(to(self.live_row(), self.running.len()))),
            Focus::Targets => self.act(Act::Select(to(Some(self.sel), self.items.len()))),
            Focus::History => self.act(Act::Past(to(self.run_row(), self.runs.len()))),
            Focus::Dibs => self.dibs_sel = to(Some(self.dibs_sel), self.leases()),
            Focus::Tests => self.act(Act::Test(to(Some(self.test_sel), self.tree_rows().len()))),
            Focus::Problems => {
                self.act(Act::Problem(to(Some(self.problems_sel), self.problem_rows().len())));
            }
            Focus::Logs => {}
        }
    }

    /// In the running block or the history: the first row of the next section, or of the previous
    /// one (from a section's first row) / this one.
    fn section_jump(&mut self, next: bool) {
        let (secs, at): (Vec<&str>, usize) = match self.focus {
            Focus::Running => {
                (self.running.iter().map(|(s, _)| *s).collect(), self.live_row().unwrap_or(0))
            }
            Focus::History => (
                self.runs.iter().map(|r| self.run_place(r)).collect(),
                self.run_row().unwrap_or(0),
            ),
            _ => return,
        };
        let Some(&cur) = secs.get(at) else { return };
        let sec = |i: usize| secs[i];
        let to = if next {
            (at + 1..secs.len()).find(|&i| sec(i) != cur)
        } else {
            let start = (0..at).rev().take_while(|&i| sec(i) == cur).last().unwrap_or(at);
            let prev = if start == at { start.checked_sub(1) } else { Some(start) };
            prev.map(|p| (0..=p).rev().take_while(|&i| sec(i) == sec(p)).last().unwrap_or(p))
        };
        if let Some(i) = to {
            self.act(if self.focus == Focus::Running {
                Act::Live(i)
            } else {
                Act::Past(i)
            });
        }
    }
}

use super::fmt::text;
use super::{
    Act, App, Col, ContainerTab, Expanded, Focus, Input, Land, Log, LogLoad, Prompt, RunRow,
    RunSel, TOO_SHORT, TestRow,
};
use crate::daemon::At as _;
use ratatui_core::layout::Position;
use ratatui_core::style::Modifier;
use ratatui_crossterm::crossterm::event::{KeyCode, MouseButton, MouseEvent, MouseEventKind};
use std::collections::HashSet;

/// Every key and mouse action as the help screen (`?`) lists them: where it works, the key, what
/// it does. Here, beside `key`, so a key added to one is added to the other.
pub(super) const KEYS: [(&str, &str, &str); 60] = [
    ("anywhere", "q", "quit"),
    ("anywhere", "?", "these keys; ? or esc closes"),
    ("anywhere", "tab \u{21e7}tab", "next / previous block"),
    ("anywhere", "1", "choose a target"),
    ("anywhere", "2", "the target's tests"),
    ("anywhere", "3", "open / fold the recent runs"),
    ("anywhere", "4", "select the next dib"),
    ("anywhere", "P", "pin / unpin the target"),
    ("anywhere", "z", "hide / show the running list"),
    ("anywhere", "j/k \u{2191}/\u{2193}", "move in the focused list"),
    ("anywhere", "r", "run, build or restart"),
    ("anywhere", "F", "rerun the failed tests"),
    ("anywhere", "s", "stop"),
    ("anywhere", "o", "open its port or simulator"),
    ("anywhere", "t", "tests / logs"),
    ("anywhere", "p", "problems / back"),
    ("anywhere", "f", "filter the logs"),
    ("anywhere", "/", "search the logs"),
    ("anywhere", "v", "metadata columns"),
    ("running", "\u{2190}/\u{2192}", "previous / next section"),
    ("running", "n", "renew the selected dib 2h"),
    ("running", "x", "release; stops run, deletes sim/db"),
    ("running", "esc", "from a dib to the run on show"),
    ("logs", "j/k \u{2191}/\u{2193}", "move the cursor a record"),
    ("logs", "enter", "expand / fold the record"),
    ("logs", "esc", "back to the running list"),
    ("logs, from anywhere", "m", "add a mark"),
    ("logs, from anywhere", "[ ]", "older / newer mark"),
    ("logs, from anywhere", "n N", "older / newer match"),
    ("logs, from anywhere", "e", "expand all / none"),
    ("logs, from anywhere", "c", "clear"),
    ("logs, from anywhere", "g G", "top / end (home end)"),
    ("logs, from anywhere", "pgup pgdn", "a page up / down"),
    ("tests", "j/k \u{2191}/\u{2193}", "select a test or group"),
    ("tests", "enter", "open a failure / fold"),
    ("tests", "\u{2190}/\u{2192}", "fold / unfold"),
    ("tests", "space", "mark a test or group"),
    ("tests", "r", "the marked, else it, else all"),
    ("tests", "esc", "unmark all / back"),
    ("problems", "enter", "edit at the line / fold"),
    ("problems", "\u{2190}/\u{2192}", "fold / unfold"),
    ("problems", "b", "new only / all"),
    ("problems", "w", "next kind"),
    ("problems", "u", "rescan"),
    ("simulator", "d", "pick a device"),
    ("simulator", "i", "pick a runtime or device"),
    ("simulator", "h", "head on / off"),
    ("lists, prompts", "enter", "pick"),
    ("lists, prompts", "esc", "close / cancel"),
    ("lists, prompts", "type", "filter the targets or devices"),
    ("lists, prompts", "space", "flip a metadata column"),
    ("lists, prompts", "y", "take over a held target"),
    ("lists, prompts", "n", "don't take it over"),
    ("mouse", "click", "a row, button or chip"),
    ("mouse", "click", "a log line: the cursor"),
    ("mouse", "click", "a long record: expand"),
    ("mouse", "click", "a star: pin / unpin"),
    ("mouse", "click", "recent: open / fold, \u{2193} more"),
    ("mouse", "click", "outside a popup: close"),
    ("mouse", "wheel", "move a list; scroll the help, logs"),
];

impl App {
    /// False to quit.
    pub(super) fn key(&mut self, code: KeyCode) -> bool {
        if self.list_open() {
            self.key_list(code);
            return true;
        }
        if self.input == Some(Input::Meta) {
            self.key_meta(code);
            return true;
        }
        if self.input == Some(Input::Help) {
            self.key_help(code);
            return true;
        }
        if self.input.is_some() {
            self.key_text(code);
            return true;
        }
        if let Some(prompt) = &self.prompt {
            let picked = match (prompt, code) {
                (Prompt::Take(it, _, only), KeyCode::Char('y')) => {
                    Some(Act::Take(it.clone(), only.clone()))
                }
                (_, KeyCode::Esc | KeyCode::Char('n')) => Some(Act::Cancel),
                _ => None,
            };
            if let Some(act) = picked {
                self.act(act);
            }
            return true;
        }
        match code {
            KeyCode::Char('q') => return false,
            KeyCode::Char('?') => self.act(Act::Edit(Input::Help)),
            KeyCode::Char('z') => self.act(Act::Sidebar),
            KeyCode::Char('1') => self.act(Act::Targets),
            KeyCode::Char('t') if self.container == ContainerTab::Tests => {
                self.act(Act::View(ContainerTab::Logs));
            }
            KeyCode::Char('2' | 't') => self.act(Act::View(ContainerTab::Tests)),
            KeyCode::Char('3') => self.act(Act::Recent),
            KeyCode::Char('4') => self.next_dib(),
            KeyCode::Tab | KeyCode::BackTab if self.sidebar => match self.focus {
                Focus::Running => self.focus_on(Focus::Logs),
                Focus::Logs if self.can_select() => self.focus_on(Focus::Running),
                Focus::Logs => {}
            },
            KeyCode::Esc
                if self.focus == Focus::Logs
                    && self.container == ContainerTab::Tests
                    && !self.marked().is_empty() =>
            {
                self.marks.clear();
            }
            KeyCode::Esc if self.focus == Focus::Logs && self.sidebar && self.can_select() => {
                self.focus = Focus::Running;
            }
            KeyCode::Char('p') => match self.container {
                ContainerTab::Problems { from_tests: true } if self.has_tests() => {
                    self.act(Act::View(ContainerTab::Tests));
                }
                ContainerTab::Problems { .. } => self.container = ContainerTab::Logs,
                ContainerTab::Logs | ContainerTab::Tests => {
                    self.act(Act::View(self.problems_tab()));
                }
            },
            KeyCode::Backspace
            | KeyCode::Enter
            | KeyCode::Left
            | KeyCode::Right
            | KeyCode::Up
            | KeyCode::Down
            | KeyCode::Home
            | KeyCode::End
            | KeyCode::PageUp
            | KeyCode::PageDown
            | KeyCode::Tab
            | KeyCode::BackTab
            | KeyCode::Delete
            | KeyCode::Insert
            | KeyCode::F(_)
            | KeyCode::Char(_)
            | KeyCode::Null
            | KeyCode::Esc
            | KeyCode::CapsLock
            | KeyCode::ScrollLock
            | KeyCode::NumLock
            | KeyCode::PrintScreen
            | KeyCode::Pause
            | KeyCode::Menu
            | KeyCode::KeypadBegin
            | KeyCode::Media(_)
            | KeyCode::Modifier(_) => self.key_focused(code),
        }
        true
    }

    /// `key` in the focused logs or on the selected dib; any other key, and every key on the
    /// problems or the tests tab, goes on to `key_tabs`.
    fn key_focused(&mut self, code: KeyCode) {
        if self.focus == Focus::Logs && self.container != ContainerTab::Logs {
            return self.key_tabs(code);
        }
        let dib = match (self.focus, self.run_sel, code) {
            (Focus::Running, RunSel::Dib(id), KeyCode::Char('n')) => Some(Act::Renew(id)),
            (Focus::Running, RunSel::Dib(id), KeyCode::Char('x')) => Some(Act::Release(id)),
            _ => None,
        };
        if let Some(act) = dib {
            return self.act(act);
        }
        match code {
            KeyCode::Esc if self.focus == Focus::Running => self.run_sel = RunSel::Shown,
            KeyCode::Char('j') | KeyCode::Down if self.focus == Focus::Logs => {
                self.step_record(true);
            }
            KeyCode::Char('k') | KeyCode::Up if self.focus == Focus::Logs => {
                self.step_record(false);
            }
            KeyCode::Enter if self.focus == Focus::Logs => self.toggle_at_cursor(),
            KeyCode::Backspace
            | KeyCode::Enter
            | KeyCode::Left
            | KeyCode::Right
            | KeyCode::Up
            | KeyCode::Down
            | KeyCode::Home
            | KeyCode::End
            | KeyCode::PageUp
            | KeyCode::PageDown
            | KeyCode::Tab
            | KeyCode::BackTab
            | KeyCode::Delete
            | KeyCode::Insert
            | KeyCode::F(_)
            | KeyCode::Char(_)
            | KeyCode::Null
            | KeyCode::Esc
            | KeyCode::CapsLock
            | KeyCode::ScrollLock
            | KeyCode::NumLock
            | KeyCode::PrintScreen
            | KeyCode::Pause
            | KeyCode::Menu
            | KeyCode::KeypadBegin
            | KeyCode::Media(_)
            | KeyCode::Modifier(_) => self.key_tabs(code),
        }
    }

    /// `key` while the metadata toggles are open.
    fn key_meta(&mut self, code: KeyCode) {
        match code {
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => {
                self.pick =
                    self.pick.saturating_add(1).checked_rem(Col::ALL.len()).unwrap_or_default();
            }
            KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => {
                let back = self.pick.saturating_add(Col::ALL.len()).saturating_sub(1);
                self.pick = back.checked_rem(Col::ALL.len()).unwrap_or_default();
            }
            KeyCode::Enter | KeyCode::Char(' ') => self.act(Act::Meta(self.pick)),
            KeyCode::Esc | KeyCode::Char('v') => self.input = None,
            KeyCode::Backspace
            | KeyCode::Left
            | KeyCode::Right
            | KeyCode::Home
            | KeyCode::End
            | KeyCode::PageUp
            | KeyCode::PageDown
            | KeyCode::Delete
            | KeyCode::Insert
            | KeyCode::F(_)
            | KeyCode::Char(_)
            | KeyCode::Null
            | KeyCode::CapsLock
            | KeyCode::ScrollLock
            | KeyCode::NumLock
            | KeyCode::PrintScreen
            | KeyCode::Pause
            | KeyCode::Menu
            | KeyCode::KeypadBegin
            | KeyCode::Media(_)
            | KeyCode::Modifier(_) => {}
        }
    }

    /// `key` while the help screen is open.
    fn key_help(&mut self, code: KeyCode) {
        match code {
            KeyCode::Char('?') | KeyCode::Esc => self.input = None,
            KeyCode::Char('j') | KeyCode::Down => self.pick = self.pick.saturating_add(1),
            KeyCode::Char('k') | KeyCode::Up => self.pick = self.pick.saturating_sub(1),
            KeyCode::Backspace
            | KeyCode::Enter
            | KeyCode::Left
            | KeyCode::Right
            | KeyCode::Home
            | KeyCode::End
            | KeyCode::PageUp
            | KeyCode::PageDown
            | KeyCode::Tab
            | KeyCode::BackTab
            | KeyCode::Delete
            | KeyCode::Insert
            | KeyCode::F(_)
            | KeyCode::Char(_)
            | KeyCode::Null
            | KeyCode::CapsLock
            | KeyCode::ScrollLock
            | KeyCode::NumLock
            | KeyCode::PrintScreen
            | KeyCode::Pause
            | KeyCode::Menu
            | KeyCode::KeypadBegin
            | KeyCode::Media(_)
            | KeyCode::Modifier(_) => {}
        }
    }

    /// `key` while the filter or the search is being typed into.
    fn key_text(&mut self, code: KeyCode) {
        let typed = if self.input == Some(Input::Filter) {
            &mut self.filter
        } else {
            &mut self.search
        };
        match code {
            KeyCode::Char(ch) => typed.push(ch),
            KeyCode::Backspace => _ = typed.pop(),
            KeyCode::Enter | KeyCode::Esc => self.input = None,
            KeyCode::Left
            | KeyCode::Right
            | KeyCode::Up
            | KeyCode::Down
            | KeyCode::Home
            | KeyCode::End
            | KeyCode::PageUp
            | KeyCode::PageDown
            | KeyCode::Tab
            | KeyCode::BackTab
            | KeyCode::Delete
            | KeyCode::Insert
            | KeyCode::F(_)
            | KeyCode::Null
            | KeyCode::CapsLock
            | KeyCode::ScrollLock
            | KeyCode::NumLock
            | KeyCode::PrintScreen
            | KeyCode::Pause
            | KeyCode::Menu
            | KeyCode::KeypadBegin
            | KeyCode::Media(_)
            | KeyCode::Modifier(_) => {}
        }
    }

    /// `key` in the problems tab; any other key goes on to `key_tests`.
    fn key_tabs(&mut self, code: KeyCode) {
        let problems =
            self.focus == Focus::Logs && matches!(self.container, ContainerTab::Problems { .. });
        match code {
            KeyCode::Enter | KeyCode::Left | KeyCode::Right if problems => {
                let rows = self.problem_rows();
                let Some(row) = rows.get(self.problems_sel) else {
                    return;
                };
                let unfolded = rows
                    .get(self.problems_sel.saturating_add(1))
                    .is_some_and(|next| next.depth == 1);
                match (&row.item, code) {
                    (Some(problem), KeyCode::Enter) if problem["path"] == "" => {
                        self.msg = "no file to open: the build failed without one".into();
                    }
                    (Some(problem), KeyCode::Enter) if problem["resolved"] == false => {
                        self.msg = format!("{} isn't in this worktree", text(&problem["path"]));
                    }
                    (Some(problem), KeyCode::Enter) => {
                        self.edit(text(&problem["path"]), problem["line"].as_u64().unwrap_or(1));
                    }
                    (Some(_), KeyCode::Left) => {
                        self.problems_sel = rows
                            .get(..self.problems_sel)
                            .unwrap_or_default()
                            .iter()
                            .rposition(|above| above.depth == 0)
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
            KeyCode::Char('w') if problems => {
                let kinds = ["error", "warning", "lint", "todo"];
                let next = self
                    .problems_kind
                    .and_then(|kind| kinds.iter().position(|x| *x == kind))
                    .map_or_else(|| Some(kinds[0]), |i| kinds.get(i.saturating_add(1)).copied());
                (self.problems_kind, self.problems_sel) = (next, 0);
            }
            KeyCode::Char('b') if problems && !self.problems.at("new_totals").is_null() => {
                self.act(Act::ProblemsNew(!self.problems_new));
            }
            KeyCode::Char('u') if problems => self.fetch_problems(true),
            KeyCode::Backspace
            | KeyCode::Enter
            | KeyCode::Left
            | KeyCode::Right
            | KeyCode::Up
            | KeyCode::Down
            | KeyCode::Home
            | KeyCode::End
            | KeyCode::PageUp
            | KeyCode::PageDown
            | KeyCode::Tab
            | KeyCode::BackTab
            | KeyCode::Delete
            | KeyCode::Insert
            | KeyCode::F(_)
            | KeyCode::Char(_)
            | KeyCode::Null
            | KeyCode::Esc
            | KeyCode::CapsLock
            | KeyCode::ScrollLock
            | KeyCode::NumLock
            | KeyCode::PrintScreen
            | KeyCode::Pause
            | KeyCode::Menu
            | KeyCode::KeypadBegin
            | KeyCode::Media(_)
            | KeyCode::Modifier(_) => self.key_tests(code),
        }
    }

    /// `key` in the tests tab; any other key goes on to `key_actions`.
    fn key_tests(&mut self, code: KeyCode) {
        let on_tests = self.focus == Focus::Logs && self.container == ContainerTab::Tests;
        match code {
            KeyCode::Enter if on_tests => {
                let rows = self.test_rows();
                let selected = self.test_at(&rows).and_then(|at| rows.get(at));
                match (self.enter_opens(&rows), selected) {
                    (Some(act), _) => self.act(act),
                    (None, Some((TestRow::Group(key), _))) => {
                        _ = self.open.remove(key) || self.open.insert(key.clone());
                    }
                    (None, Some(_)) => self.msg = "only a failed test opens in the logs".into(),
                    (None, None) => self.msg = "no failed test to open".into(),
                }
            }
            KeyCode::Left if on_tests => {
                let rows = self.test_rows();
                let Some((at, (_, row))) =
                    self.test_at(&rows).and_then(|at| Some((at, rows.get(at)?)))
                else {
                    return;
                };
                if row.item.is_some() || !self.open.remove(&row.key) {
                    let above = rows.get(..at).unwrap_or_default();
                    if let Some((name, _)) =
                        above.iter().rfind(|(_, candidate)| candidate.depth < row.depth)
                    {
                        self.test_sel = Some(name.clone());
                    }
                }
            }
            KeyCode::Right if on_tests => {
                let rows = self.test_rows();
                if let Some((TestRow::Group(key), _)) =
                    self.test_at(&rows).and_then(|at| rows.get(at))
                {
                    _ = self.open.insert(key.clone());
                }
            }
            KeyCode::Backspace
            | KeyCode::Enter
            | KeyCode::Left
            | KeyCode::Right
            | KeyCode::Up
            | KeyCode::Down
            | KeyCode::Home
            | KeyCode::End
            | KeyCode::PageUp
            | KeyCode::PageDown
            | KeyCode::Tab
            | KeyCode::BackTab
            | KeyCode::Delete
            | KeyCode::Insert
            | KeyCode::F(_)
            | KeyCode::Char(_)
            | KeyCode::Null
            | KeyCode::Esc
            | KeyCode::CapsLock
            | KeyCode::ScrollLock
            | KeyCode::NumLock
            | KeyCode::PrintScreen
            | KeyCode::Pause
            | KeyCode::Menu
            | KeyCode::KeypadBegin
            | KeyCode::Media(_)
            | KeyCode::Modifier(_) => self.key_actions(code),
        }
    }

    /// `key`'s keys that `key_tests` leaves: moving, running and the simulator; any other key goes
    /// on to `key_logs`. The filter, the search and the metadata columns open the logs tab, where
    /// their chips are.
    fn key_actions(&mut self, code: KeyCode) {
        if matches!(code, KeyCode::Char('f' | '/' | 'v')) {
            self.container = ContainerTab::Logs;
        }
        match code {
            KeyCode::Left => self.section_jump(false),
            KeyCode::Right => self.section_jump(true),
            KeyCode::Char('v') => self.act(Act::Edit(Input::Meta)),
            KeyCode::Char('j') | KeyCode::Down => self.step(true),
            KeyCode::Char('k') | KeyCode::Up => self.step(false),
            KeyCode::Char('r' | 'R') => {
                let (_, only) = self.r_runs().unwrap_or_default();
                self.act(Act::Run(only));
            }
            KeyCode::Char('F') if !self.failed_ids().is_empty() => {
                if self.live() && !self.shown_exec() {
                    self.msg = "this run isn't over: F reruns the failed tests once it is".into();
                } else {
                    self.act(Act::Run(self.failed_ids()));
                }
            }
            KeyCode::Char(' ')
                if self.focus == Focus::Logs && self.container == ContainerTab::Tests =>
            {
                let rows = self.test_rows();
                match self.test_at(&rows).and_then(|at| rows.get(at)) {
                    Some((row, _)) => self.act(Act::Check(row.clone())),
                    None => self.msg = "no test selected to mark".into(),
                }
            }
            KeyCode::Char('s') => self.act(Act::Stop),
            KeyCode::Char('o') => self.act(Act::Open),
            KeyCode::Char('P') => match self.current() {
                Some(it) if it.local => self.act(Act::Pin(it)),
                Some(it) => self.msg = format!("{} isn't a target of this worktree", it.name),
                None => {}
            },
            KeyCode::Char('m') => self.act(Act::Mark),
            KeyCode::Char('f') => self.act(Act::Edit(Input::Filter)),
            KeyCode::Char('/') => self.act(Act::Edit(Input::Search)),
            KeyCode::Char('d')
                if self
                    .sim_choice()
                    .is_some_and(|(_, choice)| !choice.at("physical").is_object()) =>
            {
                self.act(Act::Edit(Input::Device));
            }
            KeyCode::Char('h') => {
                if let Some((_, cur)) =
                    self.sim_choice().filter(|(_, choice)| !choice.at("physical").is_object())
                {
                    self.act(Act::Head(cur.at("head") != true));
                }
            }
            KeyCode::Char('i') if self.sim_choice().is_some() => {
                self.act(Act::Edit(Input::Runtime));
            }
            KeyCode::Backspace
            | KeyCode::Enter
            | KeyCode::Home
            | KeyCode::End
            | KeyCode::PageUp
            | KeyCode::PageDown
            | KeyCode::Tab
            | KeyCode::BackTab
            | KeyCode::Delete
            | KeyCode::Insert
            | KeyCode::F(_)
            | KeyCode::Char(_)
            | KeyCode::Null
            | KeyCode::Esc
            | KeyCode::CapsLock
            | KeyCode::ScrollLock
            | KeyCode::NumLock
            | KeyCode::PrintScreen
            | KeyCode::Pause
            | KeyCode::Menu
            | KeyCode::KeypadBegin
            | KeyCode::Media(_)
            | KeyCode::Modifier(_) => self.key_logs(code),
        }
    }

    /// `key_actions`' keys for the logs from anywhere: matches, marks, scrolling, folding and
    /// clearing.
    fn key_logs(&mut self, code: KeyCode) {
        match code {
            // `rows()` reverses matching lines; matching the row text instead would also hit the
            // metadata columns.
            KeyCode::Char('n') => {
                self.jump(true, |_, (line, _)| {
                    line.style.add_modifier.contains(Modifier::REVERSED)
                });
            }
            KeyCode::Char('N') => {
                self.jump(false, |_, (line, _)| {
                    line.style.add_modifier.contains(Modifier::REVERSED)
                });
            }
            KeyCode::Char('[') => {
                self.jump(true, |app, (_, i)| app.view.get(*i).is_some_and(Option::is_none));
            }
            KeyCode::Char(']') => {
                self.jump(false, |app, (_, i)| app.view.get(*i).is_some_and(Option::is_none));
            }
            KeyCode::Char('g') | KeyCode::Home => self.scroll = usize::MAX,
            KeyCode::Char('G') | KeyCode::End => {
                (self.scroll, self.cursor) = (0, 0);
                if let Some(log) = &mut self.log {
                    log.jumped = false;
                    if let LogLoad::Cut
                    | LogLoad::Loading { land: Land::Record(_), .. }
                    | LogLoad::Failed { land: Land::Record(_), .. } = log.load
                    {
                        let id = log.id.clone();
                        self.load_log(id, Land::Bottom);
                    }
                }
            }
            KeyCode::PageUp => self.scroll = self.scroll.saturating_add(self.page),
            KeyCode::PageDown => self.scroll = self.scroll.saturating_sub(self.page),
            KeyCode::Char('e') => {
                self.expanded = match self.expanded {
                    Expanded::Rows(_) => Expanded::All,
                    Expanded::All => Expanded::Rows(HashSet::new()),
                };
            }
            KeyCode::Char('c') => {
                self.view.clear();
                self.rows_built = None;
                self.expanded.fold_rows();
                self.scroll = 0;
                if let Some(Log { load: load @ LogLoad::Cut, .. }) = &mut self.log {
                    *load = LogLoad::Loaded { end: 0, silent: false };
                }
            }
            KeyCode::Backspace
            | KeyCode::Enter
            | KeyCode::Left
            | KeyCode::Right
            | KeyCode::Up
            | KeyCode::Down
            | KeyCode::Tab
            | KeyCode::BackTab
            | KeyCode::Delete
            | KeyCode::Insert
            | KeyCode::F(_)
            | KeyCode::Char(_)
            | KeyCode::Null
            | KeyCode::Esc
            | KeyCode::CapsLock
            | KeyCode::ScrollLock
            | KeyCode::NumLock
            | KeyCode::PrintScreen
            | KeyCode::Pause
            | KeyCode::Menu
            | KeyCode::KeypadBegin
            | KeyCode::Media(_)
            | KeyCode::Modifier(_) => {}
        }
    }

    pub(super) fn mouse(&mut self, mouse: MouseEvent) {
        let at = Position::new(mouse.column, mouse.row);
        let last = self.list().0.len().saturating_sub(1);
        match mouse.kind {
            MouseEventKind::ScrollUp if self.list_open() => {
                self.highlight(self.highlighted().unwrap_or_default().saturating_sub(3));
            }
            MouseEventKind::ScrollDown if self.list_open() => {
                let next = self.highlighted().map_or(0, |pick| pick.saturating_add(3));
                self.highlight(next.min(last));
            }
            MouseEventKind::ScrollUp if self.input == Some(Input::Help) => {
                self.pick = self.pick.saturating_sub(3);
            }
            MouseEventKind::ScrollDown if self.input == Some(Input::Help) => {
                self.pick = self.pick.saturating_add(3);
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some((_, act)) =
                    self.hits.iter().rev().find(|(rect, _)| rect.contains(at)).cloned()
                {
                    if self.logs_area.contains(at)
                        && !matches!(act, Act::Cancel | Act::Pick(_) | Act::Pin(_) | Act::Meta(_))
                    {
                        self.focus = Focus::Logs;
                    }
                    self.act(act);
                }
            }
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                if self.sidebar
                    && self.list_room >= 3
                    && self.can_select()
                    && self.running_area.contains(at) =>
            {
                self.focus = Focus::Running;
                self.step(mouse.kind == MouseEventKind::ScrollDown);
            }
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                if self.container != ContainerTab::Logs && self.logs_area.contains(at) =>
            {
                self.focus = Focus::Logs;
                self.step(mouse.kind == MouseEventKind::ScrollDown);
            }
            MouseEventKind::ScrollUp if self.logs_area.contains(at) => {
                self.scroll = self.scroll.saturating_add(3);
            }
            MouseEventKind::ScrollDown if self.logs_area.contains(at) => {
                self.scroll = self.scroll.saturating_sub(3);
            }
            MouseEventKind::Down(_)
            | MouseEventKind::Up(_)
            | MouseEventKind::Drag(_)
            | MouseEventKind::Moved
            | MouseEventKind::ScrollUp
            | MouseEventKind::ScrollDown
            | MouseEventKind::ScrollLeft
            | MouseEventKind::ScrollRight => {}
        }
    }

    /// The shown process's row in the running block.
    pub(super) fn run_row(&self) -> Option<usize> {
        let id = text(&self.shown()?["id"]);
        self.running
            .iter()
            .position(|row| row.run().is_some_and(|run| text(&run["id"]) == id))
    }

    /// The selected row of the running block: `run_sel`'s dib, else the run on show, also when that
    /// dib is gone.
    pub(super) fn sel_row(&self) -> Option<usize> {
        let dib = match self.run_sel {
            RunSel::Shown => None,
            RunSel::Dib(id) => self.running.iter().position(|row| row.dib() == Some(id)),
        };
        dib.or_else(|| self.run_row())
    }

    pub(super) fn can_select(&self) -> bool {
        self.running.iter().any(|row| row.run().is_some() || row.dib().is_some())
    }

    fn next_dib(&mut self) {
        if self.list_room < 3 {
            self.msg = TOO_SHORT.into();
            return;
        }
        let at = self.sel_row();
        let mut dibs = self
            .running
            .iter()
            .enumerate()
            .filter_map(|(row, kind)| kind.dib().map(|id| (Some(row), id)));
        let below = dibs.clone().find(|(row, _)| *row > at);
        match below.or_else(|| dibs.next()) {
            Some((_, id)) => self.act(Act::Lease(id)),
            None => self.msg = "no dibs".into(),
        }
    }

    /// Focuses a block; what shows stays.
    pub(super) fn focus_on(&mut self, focus: Focus) {
        self.focus = focus;
        if focus == Focus::Logs {
            self.cursor = self.scroll;
        }
    }

    /// Moves one row within the focused list. The running block moves over the runs only: down from
    /// the last recent one shows more of them; from a run that has no row, it moves to the last row
    /// when that run has ended, else to the first.
    fn step(&mut self, down: bool) {
        let to = |at: Option<usize>, len: usize| match at {
            None => 0,
            Some(pos) if down => pos.saturating_add(1).min(len.saturating_sub(1)),
            Some(pos) => pos.saturating_sub(1),
        };
        match self.focus {
            Focus::Running => {
                let at = self.sel_row();
                let older = |row| matches!(row, &RunRow::Unfolded { older: true });
                if down
                    && at.is_some_and(|row| row.saturating_add(1) == self.running.len())
                    && self.running.iter().any(older)
                {
                    self.act(Act::Older);
                }
                self.recent_from = None;
                let ended = self.shown().is_some_and(|run| !run["ended_at"].is_null());
                let mut runs = self.running.iter().enumerate().filter_map(|(row, kind)| {
                    kind.run().map(|run| (row, text(&run["id"]).to_owned()))
                });
                let next = match at {
                    Some(from) if down => runs.find(|(row, _)| *row > from),
                    Some(from) => runs.rfind(|(row, _)| *row < from),
                    None if ended => runs.next_back(),
                    None => runs.next(),
                };
                if let Some((_, id)) = next {
                    self.act(Act::Show(id));
                }
            }
            Focus::Logs => match self.container {
                ContainerTab::Problems { .. } => {
                    self.act(Act::Problem(to(Some(self.problems_sel), self.problem_rows().len())));
                }
                ContainerTab::Tests => {
                    let rows = self.test_rows();
                    if let Some((row, _)) = rows.get(to(self.test_at(&rows), rows.len())) {
                        self.act(Act::Test(row.clone()));
                    }
                }
                ContainerTab::Logs => {}
            },
        }
    }

    /// In the running block: the first run of the next section, or of the previous one (from a
    /// section's first run) / this one. An open "recent" is a section.
    fn section_jump(&mut self, next: bool) {
        if self.focus != Focus::Running {
            return;
        }
        self.recent_from = None;
        let (secs, ids): (Vec<&str>, Vec<&str>) = self
            .running
            .iter()
            .filter_map(|row| match row {
                RunRow::Run(section, run) => Some((*section, text(&run["id"]))),
                RunRow::RecentRun(run, _) => Some(("recent", text(&run["id"]))),
                RunRow::Section(_)
                | RunRow::Gap
                | RunRow::About(_)
                | RunRow::Slot(..)
                | RunRow::Dib(..)
                | RunRow::HeldAlone
                | RunRow::Alone(_)
                | RunRow::Folded(..)
                | RunRow::Unfolded { .. } => None,
            })
            .unzip();
        let on_show = self.shown().map_or("", |run| text(&run["id"]));
        let at = ids.iter().position(|id| *id == on_show).unwrap_or(0);
        let Some(&cur) = secs.get(at) else { return };
        let sec = |i: usize| secs.get(i).copied();
        let to = if next {
            (at.saturating_add(1)..secs.len()).find(|&i| sec(i) != Some(cur))
        } else {
            let start = (0..at).rev().take_while(|&i| sec(i) == Some(cur)).last().unwrap_or(at);
            let prev = if start == at { start.checked_sub(1) } else { Some(start) };
            prev.map(|last| {
                (0..=last).rev().take_while(|&i| sec(i) == sec(last)).last().unwrap_or(last)
            })
        };
        if let Some(id) = to.and_then(|i| ids.get(i)) {
            self.act(Act::Show((*id).to_owned()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::mpsc;

    #[test]
    fn p_opens_the_problems_and_p_again_goes_back() {
        let mut app = App::new(mpsc::channel().0, "/w".into());
        app.problems = json!({});
        _ = app.key(KeyCode::Char('p'));
        assert!(app.container == ContainerTab::Problems { from_tests: false });
        assert!(app.focus == Focus::Logs);
        _ = app.key(KeyCode::Char('p'));
        assert!(app.container == ContainerTab::Logs && app.focus == Focus::Logs);
    }

    #[test]
    fn t_goes_to_the_tests_and_p_comes_back_to_them() {
        let mut app = App::new(mpsc::channel().0, "/w".into());
        app.runs = vec![json!({
            "id": "t1", "target": "app-tests", "dir": "/w", "kind": "test", "state": "exited",
            "since": 0_i32, "ended_at": 1_i32, "tests": {"failed": 0_i32}
        })];
        app.run = Some("t1".into());
        app.container = ContainerTab::Problems { from_tests: false };
        app.problems = json!({});
        _ = app.key(KeyCode::Char('t'));
        assert!(app.container == ContainerTab::Tests && app.focus == Focus::Logs);
        _ = app.key(KeyCode::Char('p'));
        assert!(app.container == ContainerTab::Problems { from_tests: true }, "p: the problems");
        _ = app.key(KeyCode::Char('p'));
        assert!(app.container == ContainerTab::Tests, "p again: where it came from");
        _ = app.key(KeyCode::Char('t'));
        assert!(app.container == ContainerTab::Logs, "t again: the logs");
        _ = app.key(KeyCode::Char('2'));
        assert!(app.container == ContainerTab::Tests, "2: the tests");
    }
}

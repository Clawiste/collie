use super::fmt::text;
use super::{Act, App, Col, ContainerTab, Expanded, Focus, Input, Prompt, TABS};
use crate::daemon::At as _;
use ratatui_core::layout::Position;
use ratatui_core::style::Modifier;
use ratatui_crossterm::crossterm::event::{KeyCode, MouseButton, MouseEvent, MouseEventKind};
use std::collections::HashSet;

/// Every key and mouse action as the help screen (`?`) lists them: where it works, the key, what
/// it does. Here, beside `key`, so a key added to one is added to the other.
pub(super) const KEYS: [(&str, &str, &str); 54] = [
    ("anywhere", "q", "quit"),
    ("anywhere", "?", "these keys; ? or esc closes"),
    ("anywhere", "tab \u{21e7}tab", "next / previous block"),
    ("anywhere", "1-4", "targets, tests, history, dibs"),
    ("anywhere", "z", "hide / show the sidebar"),
    ("anywhere", "j/k \u{2191}/\u{2193}", "move in the focused list"),
    ("anywhere", "r", "run, build or restart"),
    ("anywhere", "F", "rerun the failed tests"),
    ("anywhere", "s", "stop"),
    ("anywhere", "o", "open its port or simulator"),
    ("anywhere", "t", "report / logs"),
    ("anywhere", "p", "problems / back"),
    ("anywhere", "f", "filter the logs"),
    ("anywhere", "/", "search the logs"),
    ("anywhere", "v", "metadata columns"),
    ("running, history", "\u{2190}/\u{2192}", "previous / next section"),
    ("logs", "j/k \u{2191}/\u{2193}", "move the cursor a record"),
    ("logs", "enter", "expand / fold the record"),
    ("logs", "esc", "back to the sidebar"),
    ("logs, from anywhere", "m", "add a mark"),
    ("logs, from anywhere", "[ ]", "older / newer mark"),
    ("logs, from anywhere", "n N", "older / newer match"),
    ("logs, from anywhere", "e", "expand all / none"),
    ("logs, from anywhere", "c", "clear"),
    ("logs, from anywhere", "g G", "top / end (home end)"),
    ("logs, from anywhere", "pgup pgdn", "a page up / down"),
    ("report", "j/k \u{2191}/\u{2193}", "select a failure"),
    ("report", "enter", "open it in the logs"),
    ("report", "r", "rerun it"),
    ("tests tab", "enter", "fold / open a failure"),
    ("tests tab", "\u{2190}/\u{2192}", "fold / unfold"),
    ("tests tab", "space", "mark a test or group"),
    ("tests tab", "r", "run it, or the marked"),
    ("tests tab", "esc", "unmark all"),
    ("problems", "enter", "edit at the line / fold"),
    ("problems", "\u{2190}/\u{2192}", "fold / unfold"),
    ("problems", "b", "new only / all"),
    ("problems", "w", "next kind"),
    ("problems", "u", "rescan"),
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
        if let Some(input) = self.input {
            self.key_text(input, code);
            return true;
        }
        if let Some(prompt) = &self.prompt {
            let picked = match (prompt, code) {
                (Prompt::Take(_, _, only), KeyCode::Char('y')) => Some(Act::Take(only.clone())),
                (Prompt::Lease(id), KeyCode::Char('x')) => Some(Act::Release(*id)),
                (Prompt::Lease(id), KeyCode::Char('n')) => Some(Act::Renew(*id)),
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
            KeyCode::Char(digit @ '1'..='4') => {
                if let Some(&(tab, ..)) = TABS.get("1234".find(digit).unwrap_or_default()) {
                    self.act(Act::Tab(tab));
                }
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
                if self
                    .shown()
                    .is_some_and(|proc| proc["kind"] == "test" || !proc["tests"].is_null()) =>
            {
                self.act(Act::View(!self.report_on()));
            }
            KeyCode::Char('p') => {
                self.act(Act::Problems(self.container != ContainerTab::Problems));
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
            | KeyCode::Modifier(_) => self.key_focused(code),
        }
        true
    }

    /// `key` in the focused logs, a test run's report or the dibs tab; any other key, and every
    /// key on the problems tab, goes on to `key_tabs`.
    fn key_focused(&mut self, code: KeyCode) {
        if self.focus == Focus::Logs && self.container == ContainerTab::Problems {
            return self.key_tabs(code);
        }
        match code {
            KeyCode::Char('j') | KeyCode::Down if self.focus == Focus::Logs && self.report_on() => {
                self.report_sel = self
                    .report_sel
                    .saturating_add(1)
                    .min(self.report_failures().len().saturating_sub(1));
            }
            KeyCode::Char('k') | KeyCode::Up if self.focus == Focus::Logs && self.report_on() => {
                self.report_sel = self.report_sel.saturating_sub(1);
            }
            KeyCode::Enter if self.focus == Focus::Logs && self.report_on() => {
                let failure = self.report_failures().get(self.report_sel).map(|test| {
                    (
                        text(test.at("process")).to_owned(),
                        test.at("failure").at("cursor").as_str().map(String::from),
                    )
                });
                let build = self
                    .shown()
                    .filter(|proc| proc["stage"] == "unbuilt" && !proc["ended_at"].is_null())
                    .map(|proc| (text(&proc["id"]).to_owned(), None));
                if let Some((id, cursor)) = failure.or(build) {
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
                if let Some(id) = self.status.at("leases").at(self.dibs_sel).at("id").as_u64() {
                    self.act(Act::Lease(id));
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
            | KeyCode::Modifier(_) => self.key_tabs(code),
        }
    }

    /// `key` while the runtime or device list is open.
    fn key_list(&mut self, code: KeyCode) {
        let device = self.input == Some(Input::Device);
        let last = self.list().0.len().saturating_sub(1);
        match code {
            KeyCode::Down | KeyCode::Tab => {
                self.pick = if self.pick >= last {
                    0
                } else {
                    self.pick.saturating_add(1)
                }
            }
            KeyCode::Up | KeyCode::BackTab => {
                self.pick = if self.pick == 0 {
                    last
                } else {
                    self.pick.saturating_sub(1)
                }
            }
            KeyCode::Char('j') if !device => self.pick = self.pick.saturating_add(1).min(last),
            KeyCode::Char('k') if !device => self.pick = self.pick.saturating_sub(1),
            // ponytail: pages by the log pane's height, which the list's height tracks; store the
            // list height if they drift
            KeyCode::PageDown => self.pick = self.pick.saturating_add(self.page.max(1)).min(last),
            KeyCode::PageUp => self.pick = self.pick.saturating_sub(self.page.max(1)),
            KeyCode::Char(ch) if device => {
                self.device.push(ch);
                self.pick = 0;
            }
            KeyCode::Backspace if device => {
                _ = self.device.pop();
                self.pick = 0;
            }
            KeyCode::Enter => self.act(Act::Pick(self.pick)),
            KeyCode::Esc => self.input = None,
            KeyCode::Backspace
            | KeyCode::Left
            | KeyCode::Right
            | KeyCode::Home
            | KeyCode::End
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
    const fn key_help(&mut self, code: KeyCode) {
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

    /// `key` while `input`, the filter or the search, is being typed into.
    fn key_text(&mut self, input: Input, code: KeyCode) {
        let typed = if input == Input::Filter {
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
        let problems = self.focus == Focus::Logs && self.container == ContainerTab::Problems;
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
        match code {
            KeyCode::Enter if self.focus == Focus::Tests => {
                let rows = self.tree_rows();
                let Some(row) = rows.get(self.test_sel) else {
                    return;
                };
                match &row.item {
                    Some(test) if test.at("status") == "failed" => self.act(Act::Failure(
                        text(test.at("process")).into(),
                        test.at("failure").at("cursor").as_str().map(String::from),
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
                    let above = rows.get(..self.test_sel).unwrap_or_default();
                    let parent = above.iter().rposition(|candidate| candidate.depth < row.depth);
                    self.test_sel = parent.unwrap_or(self.test_sel);
                }
            }
            KeyCode::Right if self.focus == Focus::Tests => {
                if let Some(row) =
                    self.tree_rows().get(self.test_sel).filter(|candidate| candidate.item.is_none())
                {
                    _ = self.open.insert(row.key.clone());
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
        if matches!(code, KeyCode::Char('f' | '/' | 'v'))
            && (self.container == ContainerTab::Problems || self.report_on())
        {
            (self.container, self.logs_for) =
                (ContainerTab::Process, self.shown().map(|proc| text(&proc["id"]).to_owned()));
        }
        match code {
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
                    .and_then(|test| test["id"].as_str().map(String::from));
                self.act(Act::Run(id.into_iter().collect()));
            }
            KeyCode::Char('r' | 'R') if self.focus == Focus::Tests && self.marked().is_empty() => {
                let id = self.tree_rows().get(self.test_sel).and_then(|row| self.row_id(row));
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
            KeyCode::Char('G') | KeyCode::End => self.scroll = 0,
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
            MouseEventKind::ScrollUp if self.list_open() => self.pick = self.pick.saturating_sub(3),
            MouseEventKind::ScrollDown if self.list_open() => {
                self.pick = self.pick.saturating_add(3).min(last);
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
                        && !matches!(act, Act::Cancel | Act::Pick(_) | Act::Meta(_))
                    {
                        self.focus = Focus::Logs;
                    }
                    self.act(act);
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
                self.step(mouse.kind == MouseEventKind::ScrollDown);
            }
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                if self.container == ContainerTab::Problems && self.logs_area.contains(at) =>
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

    /// The pinned run's row in the history.
    pub(super) fn run_row(&self) -> Option<usize> {
        let id = self.run.as_ref()?;
        self.runs.iter().position(|run| text(&run["id"]) == id)
    }

    /// The pinned process's row in the running block.
    pub(super) fn live_row(&self) -> Option<usize> {
        let id = self.run.as_ref()?;
        self.running.iter().position(|(_, proc)| text(&proc["id"]) == id)
    }

    /// The dibs tab's selectable rows: leases, not queue waiters.
    pub(super) fn leases(&self) -> usize {
        self.status.at("leases").as_array().map_or(0, Vec::len)
    }

    /// The logs keep what shows; the targets tab shows its selection's latest run; the running
    /// block and the history pin their first row unless one is.
    pub(super) fn focus_on(&mut self, focus: Focus) {
        match focus {
            Focus::Logs => {
                self.focus = focus;
                self.cursor = self.scroll;
            }
            Focus::Running => self.act(Act::Live(self.live_row().unwrap_or(0))),
            Focus::Targets => self.act(Act::Select(self.sel)),
            Focus::History => self.act(Act::Past(self.run_row().unwrap_or(0))),
            Focus::Tests | Focus::Dibs => self.focus = focus,
        }
    }

    /// Tab order, as the sidebar stacks them: the open tab → running → logs, skipping an empty
    /// list.
    fn cycle_focus(&mut self, back: bool) {
        let order = [self.tab, Focus::Running, Focus::Logs];
        let at = order.iter().position(|focus| *focus == self.focus).unwrap_or(0);
        for step in 1..order.len() {
            let i = if back {
                at.saturating_add(order.len()).saturating_sub(step)
            } else {
                at.saturating_add(step)
            };
            let Some(&next) = order.get(i.checked_rem(order.len()).unwrap_or_default()) else {
                continue;
            };
            let empty = match next {
                Focus::Running => self.running.is_empty(),
                Focus::Targets => self.items.is_empty(),
                Focus::History => self.runs.is_empty(),
                Focus::Dibs => self.leases() == 0,
                Focus::Tests | Focus::Logs => false,
            };
            if !empty {
                return self.focus_on(next);
            }
        }
    }

    /// Moves one row within the focused list; to the first row of the running block or the history
    /// while the pin is elsewhere.
    fn step(&mut self, down: bool) {
        let to = |at: Option<usize>, len: usize| match at {
            None => 0,
            Some(pos) if down => pos.saturating_add(1).min(len.saturating_sub(1)),
            Some(pos) => pos.saturating_sub(1),
        };
        match self.focus {
            Focus::Running => self.act(Act::Live(to(self.live_row(), self.running.len()))),
            Focus::Targets => self.act(Act::Select(to(Some(self.sel), self.items.len()))),
            Focus::History => self.act(Act::Past(to(self.run_row(), self.runs.len()))),
            Focus::Dibs => self.dibs_sel = to(Some(self.dibs_sel), self.leases()),
            Focus::Tests => self.act(Act::Test(to(Some(self.test_sel), self.tree_rows().len()))),
            Focus::Logs if self.container == ContainerTab::Problems => {
                self.act(Act::Problem(to(Some(self.problems_sel), self.problem_rows().len())));
            }
            Focus::Logs => {}
        }
    }

    /// In the running block or the history: the first row of the next section, or of the previous
    /// one (from a section's first row) / this one.
    fn section_jump(&mut self, next: bool) {
        let (secs, at): (Vec<&str>, usize) = match self.focus {
            Focus::Running => (
                self.running.iter().map(|(section, _)| *section).collect(),
                self.live_row().unwrap_or(0),
            ),
            Focus::History => (
                self.runs.iter().map(|run| self.run_place(run)).collect(),
                self.run_row().unwrap_or(0),
            ),
            Focus::Targets | Focus::Tests | Focus::Dibs | Focus::Logs => return,
        };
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
        if let Some(i) = to {
            self.act(if self.focus == Focus::Running {
                Act::Live(i)
            } else {
                Act::Past(i)
            });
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
        assert!(app.container == ContainerTab::Problems && app.focus == Focus::Logs);
        _ = app.key(KeyCode::Char('p'));
        assert!(app.container == ContainerTab::Process && app.focus == Focus::Logs);
    }

    #[test]
    fn t_goes_from_the_problems_to_a_test_runs_report() {
        let mut app = App::new(mpsc::channel().0, "/w".into());
        app.runs = vec![json!({
            "id": "t1", "target": "app-tests", "dir": "/w", "kind": "test", "state": "exited",
            "since": 0_i32, "ended_at": 1_i32, "tests": {"failed": 0_i32}
        })];
        (app.run, app.container) = (Some("t1".into()), ContainerTab::Problems);
        _ = app.key(KeyCode::Char('t'));
        assert!(app.report_on() && app.container == ContainerTab::Process);
        _ = app.key(KeyCode::Char('t'));
        assert!(!app.report_on(), "t again: the logs");
    }
}

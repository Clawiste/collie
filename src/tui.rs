use crate::daemon::{At as _, Coded, state_dir, worktree};
use crate::eco::{Level, Source, Target};
use crate::logs::Record;
use crate::{request_with, send_with};
use anyhow::Result;
use ratatui_core::layout::Rect;
use ratatui_core::terminal::Terminal;
use ratatui_crossterm::CrosstermBackend;
use ratatui_crossterm::crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyEventKind,
};
use ratatui_crossterm::crossterm::execute;
use ratatui_crossterm::crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

mod act;
mod draw;
mod fmt;
mod help;
mod input;
mod log_view;
mod problems;
mod sidebar;
mod state;
mod test_tree;

use fmt::utc_offset;

pub(crate) use draw::progress_text;
pub(crate) use fmt::ago;
pub(crate) use sidebar::quiet_text;

const VIEW_CAP: usize = 5000;
/// How long a message (`msg`) shows before it clears itself.
const MSG_FOR: Duration = Duration::from_secs(4);
/// Below this width the sidebar moves from a side column to a band on top.
const WIDE: u16 = 100;
/// Below this width the filter chips get their own line and buttons drop their words.
const NARROW: u16 = 70;

/// The running block's sections, in order: this worktree's non-agent processes, its agents'
/// processes, processes in the repo's other worktrees, processes in other repos. `section` says
/// `elsewhere` for the last two; `place` splits it.
const SECTIONS: [&str; 4] = ["yours", "agents", "other worktrees", "other projects"];

/// The sidebar's tabs, in strip order (keys `1`–`5`), with a label and a short one for a narrow
/// strip.
const TABS: [(Focus, &str, &str); 5] = [
    (Focus::Targets, "targets", "tgt"),
    (Focus::Tests, "tests", "test"),
    (Focus::History, "history", "hist"),
    (Focus::Dibs, "dibs", "dibs"),
    (Focus::Problems, "problems", "prob"),
];

/// A row in the targets tab, a target detected in this worktree; or, as `current` gives it, a
/// pinned process.
#[derive(Clone)]
struct Item {
    name: String,
    dir: PathBuf,
    local: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Input {
    Filter,
    Search,
    /// The destination list is open: simulator runtimes, then physical devices.
    Runtime,
    /// The simulator device list is open.
    Device,
    /// The metadata toggles are open.
    Meta,
    /// The key help is open (`?`).
    Help,
}

/// The running block, one of the `TABS`, or the logs.
#[derive(Clone, Copy, PartialEq)]
enum Focus {
    Running,
    Targets,
    Tests,
    History,
    Dibs,
    Problems,
    Logs,
}

#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "lowercase")]
enum Col {
    Time,
    Level,
    Source,
    Pid,
}

impl Col {
    const ALL: [Self; 4] = [Self::Time, Self::Level, Self::Source, Self::Pid];

    const fn label(self) -> &'static str {
        match self {
            Self::Time => "Time",
            Self::Level => "Level",
            Self::Source => "Source",
            Self::Pid => "PID",
        }
    }
}

/// Which metadata columns go on the line under each log record; kept in `tui.json` in the state
/// dir.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
struct Meta {
    shown: BTreeSet<Col>,
}

impl Default for Meta {
    fn default() -> Self {
        Self {
            shown: BTreeSet::from([Col::Time, Col::Level, Col::Source]),
        }
    }
}

enum Expanded {
    Rows(HashSet<usize>),
    All,
}

impl Expanded {
    fn fold_rows(&mut self) {
        if let Self::Rows(rows) = self {
            rows.clear();
        }
    }
}

enum Prompt {
    /// The target, its holder, and the tests to run (`Act::Run`).
    Take(Item, String, Vec<String>),
    Lease(u64),
}

#[derive(Clone)]
enum Act {
    Select(usize),
    /// Run the target: only these tests (`run`'s `only`), all when empty.
    Run(Vec<String>),
    Take(Vec<String>),
    Stop,
    Mark,
    Open,
    Level(Option<Level>),
    Source(Option<Source>),
    Lease(u64),
    Release(u64),
    Renew(u64),
    Cancel,
    Toggle(usize),
    Edit(Input),
    /// A simulator runtime id.
    Runtime(String),
    /// Row `i` of the open runtime or device list.
    Pick(usize),
    /// Open the target's simulator in `DeviceHub` on its next runs.
    Head(bool),
    /// Slim the target's next new simulators (the stored setting), or not.
    Slim(bool),
    /// Flip metadata column `i` of `Col::ALL`.
    Meta(usize),
    /// Focus the logs with the cursor on this row, counted from the bottom.
    Cursor(usize),
    /// Show row `i` of the history.
    Past(usize),
    /// Show row `i` of the running block.
    Live(usize),
    /// Open this tab, showing the sidebar.
    Tab(Focus),
    /// Hide or show the sidebar.
    Sidebar,
    /// Select row `i` of the tests tab.
    Test(usize),
    /// Mark or unmark row `i` of the tests tab.
    Check(usize),
    /// Select row `i` of the problems tab.
    Problem(usize),
    /// Show only the problems this branch added (true), or all.
    ProblemsNew(bool),
    /// Show only problems of this kind; again, all.
    ProblemsKind(&'static str),
    /// Show the report (true) or the logs of a test run.
    View(bool),
    /// Open a test failure of this process in its logs at this cursor; without one, its error
    /// records.
    Failure(String, Option<String>),
}

/// A row of the tests tab (a test target at depth 0, a group of its tests, or a test) or of the
/// problems tab (a file, or a problem in it).
struct TreeRow {
    depth: usize,
    /// The target's name; for a group or test the target's name, a tab, and its path joined by the
    /// results' `sep`. A problems row's starts `problems\t`.
    key: String,
    label: String,
    /// On a test's or a problem's row.
    item: Option<Value>,
    failed: usize,
    total: usize,
}

struct App {
    /// Feeds `on_event` from background requests (`sims`); a `redraw` after an editor ran.
    tx: mpsc::Sender<Value>,
    /// This worktree: the git root of the pane's cwd, else the cwd; resolved.
    root: PathBuf,
    local: Vec<Target>,
    /// Local targets that run on a simulator, by name: the daemon's current choice (`targets`'
    /// `sim`, null without Xcode).
    sim: HashMap<String, Value>,
    /// `sims`' runtimes; None while loading.
    runtimes: Option<Vec<Value>>,
    /// `sims`' physical devices.
    physical: Vec<Value>,
    /// Filter typed into the device list, and the highlighted row of the open list.
    device: String,
    pick: usize,
    items: Vec<Item>,
    status: Value,
    sel: usize,
    /// `None` is a mark rule.
    view: Vec<Option<Record>>,
    expanded: Expanded,
    proc_id: Option<String>,
    filter: String,
    search: String,
    input: Option<Input>,
    level: Option<Level>,
    source: Option<Source>,
    prompt: Option<Prompt>,
    msg: String,
    /// `msg` as last drawn and when it first showed, so it clears `MSG_FOR` after.
    msg_since: Option<(String, Instant)>,
    /// Why the targets tab is empty (`sidebar::no_targets`), from the last `targets` event.
    no_targets: String,
    /// Log rows scrolled up from the bottom; 0 follows new output.
    scroll: usize,
    page: usize,
    /// Clickable regions of the last frame.
    hits: Vec<(Rect, Act)>,
    logs_area: Rect,
    /// The running block and the tab block as last drawn, for the wheel; empty when not drawn.
    running_area: Rect,
    tabs_area: Rect,
    /// The selected lease in the dibs tab.
    dibs_sel: usize,
    meta: Meta,
    /// Whether the sidebar (running block and tabs) shows; kept in `tui.json`.
    sidebar: bool,
    /// The open tab: one of `TABS`.
    tab: Focus,
    /// Seconds east of UTC, for log timestamps.
    utc_offset: i64,
    /// The shown process's pid, kept after it exits (status then reports none).
    pid: Option<u64>,
    focus: Focus,
    /// The log cursor's row, counted from the bottom like `scroll`.
    cursor: usize,
    /// Ended runs from `history`, oldest first; fetched on (re)connect.
    history: Vec<Value>,
    /// The history tab's rows: see `rebuild_runs`.
    runs: Vec<Value>,
    /// The running block's rows, with their section: see `rebuild_running`.
    running: Vec<(&'static str, Value)>,
    /// The id of the process picked in the running block or the history; its log shows instead of
    /// the selected target's latest.
    run: Option<String>,
    /// Each local test target's results (`tests`' target form, null for none), by name, with the
    /// newest ended run they were fetched after.
    results: HashMap<String, (String, Value)>,
    /// The tests tab's unfolded rows, by `TreeRow::key`.
    open: HashSet<String>,
    /// Marked tests and groups as `<target>\t<test or group id>` (`row_id`), all of one target.
    marks: HashSet<String>,
    test_sel: usize,
    /// `t`'s choice between the report and the logs of a test run, for the session; None:
    /// `report_on`'s default.
    report: Option<bool>,
    /// The shown process's results (`tests`' process form, null for none), by its id.
    report_data: Option<(String, Value)>,
    /// The selected failure in the report.
    report_sel: usize,
    /// The process whose failure was opened in its logs: they show instead of its report, leaving
    /// `report` as it is.
    logs_for: Option<String>,
    /// `problems`' last answer for this worktree (null before the first), and whether a request is
    /// out.
    problems: Value,
    fetching: bool,
    /// The problems tab's view: new ones only (`b`), one kind only (`w`); and its selected row.
    problems_new: bool,
    problems_kind: Option<&'static str>,
    problems_sel: usize,
    /// The newest ended run of a target in this worktree when the problems were asked for.
    problems_after: Option<String>,
    /// `repo`'s answers, by dir.
    repos: std::cell::RefCell<HashMap<PathBuf, Option<PathBuf>>>,
}

/// `targets` as an event for `App::on_event`. A broken collie.toml (`bad_config`) mustn't keep the
/// pane shut: the event then carries no targets and the error, and the next one (on a change `run`
/// polls for, or a reconnect) picks a fixed file up.
/// `start` as in `request_with`.
fn targets_event(start: bool) -> Value {
    match request_with("targets", json!({}), start) {
        Ok(v) => json!({"event": "targets", "data": v.at("targets"), "msg": ""}),
        Err(e) => {
            let fix = if e.downcast_ref::<Coded>().is_some_and(|c| c.0 == "bad_config") {
                " (fix it; the pane picks it up)"
            } else {
                ""
            };
            json!({"event": "targets", "data": [], "msg": format!("{e:#}{fix}").replace('\n', " ")})
        }
    }
}

pub(crate) fn run() -> Result<()> {
    let root = worktree(&std::env::current_dir()?);
    // Resolved once, as process dirs are in `section`: a cwd reached through a symlink must still
    // match.
    let root = std::fs::canonicalize(&root).unwrap_or(root);
    let targets = targets_event(true);
    let (tx, rx) = mpsc::channel();
    let app_tx = tx.clone();
    let poll_tx = tx.clone();
    let events = send_with("subscribe", json!({}), true)?;
    // Targets come and go without the daemon hearing of it: an Xcode project has none until its
    // workspace exists (a new worktree, before `tuist generate`), a scheme is added, collie.toml is
    // fixed or broken.
    drop(std::thread::spawn(move || poll_targets(&poll_tx)));
    drop(std::thread::spawn(move || {
        let mut events = Some(events);
        loop {
            for frame in events.take().into_iter().flatten().map_while(Result::ok) {
                if tx.send(frame).is_err() {
                    return;
                }
            }
            if tx.send(json!({"event": "gone"})).is_err() {
                return;
            }
            // Waits for a daemon instead of starting one (as `send` would): the pane mustn't bring
            // back a daemon someone just stopped. Its first status frame, and a fresh `targets`,
            // replace the stale state.
            while events.is_none() {
                std::thread::sleep(Duration::from_secs(1));
                events = send_with("subscribe", json!({}), false).ok();
            }
            if tx.send(targets_event(false)).is_err() {
                return;
            }
        }
    }));
    let mut app = App::new(app_tx, root);
    (app.meta, app.sidebar) = load_ui(&state_dir().join("tui.json"));
    if !app.sidebar {
        app.focus = Focus::Logs;
    }
    app.on_event(&targets);
    restore_on_panic();
    let res = (|| -> Result<()> {
        let mut term = enter()?;
        execute!(std::io::stdout(), EnableMouseCapture)?;
        loop {
            // Each status replaces the one before, so only the newest of a batch is handled:
            // handling every one let a busy daemon queue them faster than the pane got through
            // them, at full CPU and ever more memory.
            let frames: Vec<Value> = rx.try_iter().collect();
            let newest = frames.iter().rposition(|f| f.at("event") == "status");
            let lagged = frames.iter().any(|f| f.at("event") == "status" && f.at("lagged") == true);
            let redraw = frames.iter().any(|f| f.at("event") == "redraw");
            // A process that came and went within the batch is in none but a skipped frame:
            // `on_event` must still reload history for it.
            let ids = |f: &Value| {
                f.at("data")
                    .at("processes")
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|p| p["id"].clone())
                    .collect::<Vec<_>>()
            };
            let dropped = newest.is_some_and(|n| {
                let last = frames.get(n).map(ids).unwrap_or_default();
                frames
                    .iter()
                    .filter(|f| f.at("event") == "status")
                    .flat_map(ids)
                    .any(|id| !last.contains(&id))
            });
            let before = std::mem::take(&mut app.msg);
            for (i, mut frame) in frames.into_iter().enumerate() {
                if frame.at("event") == "status" && Some(i) != newest {
                    continue;
                }
                if Some(i) == newest && lagged {
                    *frame.at_mut("lagged") = true.into();
                }
                if Some(i) == newest && dropped {
                    *frame.at_mut("dropped") = true.into();
                }
                app.on_event(&frame);
            }
            app.settle_msg(before);
            if redraw {
                term.clear()?;
            }
            _ = term.draw(|f| app.draw(f))?;
            if !event::poll(Duration::from_millis(100))? {
                continue;
            }
            let said = std::mem::take(&mut app.msg);
            match event::read()? {
                Event::Key(k) if k.kind == KeyEventKind::Press && !app.key(k.code) => return Ok(()),
                Event::Mouse(m) => app.mouse(m),
                Event::Key(_)
                | Event::FocusGained
                | Event::FocusLost
                | Event::Paste(_)
                | Event::Resize(..) => {}
            }
            app.settle_msg(said);
        }
    })();
    drop(execute!(std::io::stdout(), DisableMouseCapture));
    restore();
    res
}

fn restore_on_panic() {
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore();
        hook(info);
    }));
}

fn enter() -> std::io::Result<Terminal<CrosstermBackend<std::io::Stdout>>> {
    enable_raw_mode()?;
    execute!(std::io::stdout(), EnterAlternateScreen)?;
    Terminal::new(CrosstermBackend::new(std::io::stdout()))
}

fn restore() {
    let left = disable_raw_mode().and_then(|()| execute!(std::io::stdout(), LeaveAlternateScreen));
    if let Err(e) = left {
        eprintln!("Failed to restore terminal: {e}");
    }
}

/// Sends a `targets_event` on `tx` whenever the targets change, until the pane is gone.
fn poll_targets(tx: &mpsc::Sender<Value>) {
    let mut last = None;
    loop {
        std::thread::sleep(Duration::from_secs(2));
        // Without `sims`, which would rerun simctl on every ask.
        let now = match request_with("targets", json!({"sims": false}), false) {
            Ok(v) => Some(v.at("targets").clone()),
            Err(e) if e.downcast_ref::<Coded>().is_some() => Some(format!("{e:#}").into()),
            Err(_) => None,
        };
        // A daemon from before `sims` ignores it and runs simctl on each ask, so it's asked only
        // once a minute until it's restarted.
        if now
            .as_ref()
            .and_then(Value::as_array)
            .is_some_and(|ts| ts.iter().any(|t| t.get("sim").is_some()))
        {
            std::thread::sleep(Duration::from_secs(58));
            continue;
        }
        if now.is_some() && now != last {
            last = now;
            if tx.send(targets_event(false)).is_err() {
                return;
            }
        }
    }
}

/// `tui.json` in `path`: the metadata columns and whether the sidebar shows (default: shown).
fn load_ui(path: &Path) -> (Meta, bool) {
    let v = std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .unwrap_or_default();
    (
        serde_json::from_value(v.at("meta").clone()).unwrap_or_default(),
        v.at("sidebar").as_bool().unwrap_or(true),
    )
}

/// Writes the whole file, so every save passes both keys.
fn save_ui(path: &Path, meta: &Meta, sidebar: bool) -> std::io::Result<()> {
    std::fs::create_dir_all(path.parent().unwrap_or_else(|| Path::new(".")))?;
    std::fs::write(path, json!({"meta": meta, "sidebar": sidebar}).to_string())
}

impl App {
    fn new(tx: mpsc::Sender<Value>, root: PathBuf) -> Self {
        Self {
            tx,
            root,
            local: vec![],
            sim: HashMap::new(),
            runtimes: None,
            physical: vec![],
            device: String::new(),
            pick: 0,
            items: vec![],
            status: json!({}),
            sel: 0,
            view: vec![],
            expanded: Expanded::Rows(HashSet::new()),
            proc_id: None,
            filter: String::new(),
            search: String::new(),
            input: None,
            level: None,
            source: None,
            prompt: None,
            msg: String::new(),
            msg_since: None,
            no_targets: String::new(),
            scroll: 0,
            page: 1,
            hits: vec![],
            logs_area: Rect::default(),
            running_area: Rect::default(),
            tabs_area: Rect::default(),
            dibs_sel: 0,
            meta: Meta::default(),
            sidebar: true,
            tab: Focus::Targets,
            utc_offset: utc_offset(),
            pid: None,
            focus: Focus::Targets,
            cursor: 0,
            history: vec![],
            runs: vec![],
            running: vec![],
            run: None,
            results: HashMap::new(),
            open: HashSet::new(),
            marks: HashSet::new(),
            test_sel: 0,
            report: None,
            report_data: None,
            report_sel: 0,
            logs_for: None,
            problems: Value::Null,
            fetching: false,
            problems_new: false,
            problems_kind: None,
            problems_sel: 0,
            problems_after: None,
            repos: std::cell::RefCell::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tui_json_keeps_meta_and_sidebar() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/tmp/tui/tui.json");
        drop(std::fs::remove_dir_all(path.parent().unwrap()));
        assert!(load_ui(&path).1, "shown without a file");
        let mut with_pid = Meta::default();
        _ = with_pid.shown.insert(Col::Pid);
        save_ui(&path, &with_pid, false).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            r#"{"meta":["time","level","source","pid"],"sidebar":false}"#
        );
        let (mut meta, sidebar) = load_ui(&path);
        assert!(meta.shown.contains(&Col::Pid) && !sidebar);
        _ = meta.shown.remove(&Col::Time);
        save_ui(&path, &meta, sidebar).unwrap();
        let (resaved_meta, resaved_sidebar) = load_ui(&path);
        assert_eq!(
            (resaved_meta.shown, resaved_sidebar),
            ([Col::Level, Col::Source, Col::Pid].into(), false),
            "a meta save keeps the sidebar"
        );
        // A file from before the sidebar holds only `meta`.
        std::fs::write(&path, r#"{"meta":["pid"]}"#).unwrap();
        let (old_meta, old_sidebar) = load_ui(&path);
        assert!(old_meta.shown == [Col::Pid].into() && old_sidebar);
        std::fs::write(&path, r#"{"meta":{"pid":true}}"#).unwrap();
        assert_eq!(
            load_ui(&path).0.shown,
            Meta::default().shown,
            "an old map-shaped meta falls back to the defaults"
        );
    }
}

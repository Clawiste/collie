use crate::daemon::{At as _, Coded, state_dir, worktree};
use crate::eco::{Level, Source, Target};
use crate::logs::Record;
use crate::{request_with, send_with};
use anyhow::Result;
use ratatui_core::layout::Rect;
use ratatui_core::terminal::Terminal;
use ratatui_core::text::Line;
use ratatui_crossterm::CrosstermBackend;
use ratatui_crossterm::crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyEventKind, MouseEventKind,
};
use ratatui_crossterm::crossterm::execute;
use ratatui_crossterm::crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use serde_json::{Value, json};
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::env;
use std::fs;
use std::io;
use std::mem;
use std::panic;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

mod act;
#[cfg(test)]
mod bottom_screens;
mod draw;
mod fmt;
mod help;
mod input;
mod loads;
#[cfg(test)]
mod loads_tests;
mod log_view;
mod picker;
mod problems;
#[cfg(test)]
mod recent_tests;
mod running;
#[cfg(test)]
mod running_screens;
#[cfg(test)]
mod screens;
mod sends;
mod sidebar;
mod state;
mod test_tree;
#[cfg(test)]
mod testkit;

use fmt::{text, utc_offset};
use sends::{Action, Turn};

pub(crate) use draw::progress_text;
pub(crate) use fmt::{SEP, ago};
pub(crate) use sidebar::quiet_text;

const VIEW_CAP: usize = 5000;
/// How long a message (`msg`) shows before it clears itself.
const MSG_FOR: Duration = Duration::from_secs(4);
/// How often an unchanged pane redraws anyway: its ages (`ago`) count seconds, and `msg` clears.
const IDLE_REDRAW: Duration = Duration::from_secs(1);
/// How long a load may take before the pane says so instead of what it showed until then.
const LOADING_AFTER: Duration = Duration::from_millis(300);
/// How long a `status` that a run left waits for the history: until then the run looks live.
const STATUS_WAITS: Duration = Duration::from_secs(2);
/// Below this width the running list stands under the container instead of in a column on the left.
const WIDE: u16 = 100;
/// Below this width the filter chips get their own line and buttons drop their words.
const NARROW: u16 = 70;

/// The running block's sections, in order: this worktree's non-agent processes, its agents'
/// processes, processes in the repo's other worktrees, processes in other repos. `section` says
/// `elsewhere` for the last two; `place` splits it.
const SECTIONS: [&str; 4] = ["yours", "agents", "other worktrees", "other projects"];

/// How many finished runs "recent" shows once opened, and how many more each time.
const RECENT_STEP: usize = 6;

const TOO_SHORT: &str = "the pane is too short for the running list";

/// A target detected in this worktree; or, as `current` gives it, a picked process.
#[derive(Clone, PartialEq)]
struct Item {
    name: String,
    dir: PathBuf,
    local: bool,
}

#[derive(Clone, PartialEq)]
enum Input {
    Filter,
    Search,
    /// The target list is open.
    Targets {
        search: String,
        /// The targets whose name contains `search`, each with its latest run (null: never run):
        /// see `find_targets`.
        rows: Vec<(Item, Value)>,
        /// The highlighted row; None once its target is gone, until the person moves or types.
        pick: Option<usize>,
    },
    /// The destination list is open: simulator runtimes, then physical devices.
    Runtime,
    /// The simulator device list is open.
    Device,
    /// The metadata toggles are open.
    Meta,
    /// The key help is open (`?`).
    Help,
}

/// The running block, or the container (its logs, problems or tests tab).
#[derive(Clone, Copy, PartialEq)]
enum Focus {
    Running,
    Logs,
}

/// What is selected in the running block.
#[derive(Clone, Copy, Debug, PartialEq)]
enum RunSel {
    /// The run on show, live or recent (`App::shown`).
    Shown,
    /// A dib, by its lease's id; the run on show stays.
    Dib(u64),
}

/// The running block's last group, the finished runs of this repository; `tui.json` keeps whether
/// it is open.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Recent {
    Folded,
    /// At most this many of them show.
    Open(usize),
}

/// A row of the running block: see `rebuild_running`. A finished run comes with its label: its
/// name, then its branch (else its worktree's folder) when it ran in another worktree.
enum RunRow {
    Section(&'static str),
    Gap,
    /// A live process and its section.
    Run(&'static str, Value),
    /// Under a run: where it runs, whose it is and what it waits for.
    About(String),
    /// Under the run with this id: the build slot it holds.
    Slot(String, String),
    /// A lease, under the live run with this id that holds it; None: no run does.
    Dib(Option<String>, Value),
    HeldAlone,
    /// A waiter without a run, or the remote Mac's slots.
    Alone(String),
    /// "recent" folded, with the run that ended last.
    Folded(Value, String),
    /// "recent" open; `older`: there are more runs than it shows.
    Unfolded {
        older: bool,
    },
    RecentRun(Value, String),
}

impl RunRow {
    /// The run that selecting this row shows; None for a row that can't be selected.
    const fn run(&self) -> Option<&Value> {
        match self {
            Self::Run(_, run) | Self::RecentRun(run, _) => Some(run),
            Self::Section(_)
            | Self::Gap
            | Self::About(_)
            | Self::Slot(..)
            | Self::Dib(..)
            | Self::HeldAlone
            | Self::Alone(_)
            | Self::Folded(..)
            | Self::Unfolded { .. } => None,
        }
    }

    fn dib(&self) -> Option<u64> {
        match self {
            Self::Dib(_, lease) => lease["id"].as_u64(),
            Self::Section(_)
            | Self::Gap
            | Self::Run(..)
            | Self::About(_)
            | Self::Slot(..)
            | Self::HeldAlone
            | Self::Alone(_)
            | Self::Folded(..)
            | Self::Unfolded { .. }
            | Self::RecentRun(..) => None,
        }
    }
}

/// The container's tab: the shown process's logs, this worktree's problems, or the test results of
/// the target on show (only while it `has_tests`).
#[derive(Clone, Copy, PartialEq)]
enum ContainerTab {
    Logs,
    /// `from_tests`: `p` goes back to the tests, else to the logs.
    Problems {
        from_tests: bool,
    },
    Tests,
}

/// What a failed test run that comes on show does to the container: the person's last choice
/// between a target's logs and its tests (`t`, `2` or a click on a tab), for the session.
#[derive(Clone, Copy, PartialEq)]
enum OnFailure {
    OpenTests,
    StayOnLogs,
}

/// Why a load failed: with `again`, the next status asks again, else it is final.
struct Failure {
    why: String,
    again: bool,
}

struct Log {
    id: String,
    /// The person jumped to it, so its lines stay in view and its results don't open over it, until
    /// `G`.
    jumped: bool,
    load: LogLoad,
}

enum LogLoad {
    Loading {
        /// The number of the request whose answer is waited for: the answer to an earlier one for
        /// the same run lacks what came after it.
        ask: u64,
        since: Instant,
        land: Land,
        /// The records streamed meanwhile, with the offset just past each.
        held: VecDeque<(u64, Record)>,
        /// Records were missed meanwhile. The answer is used and followed by one more request:
        /// asking anew each time would never show an answer while records keep being missed.
        again: bool,
    },
    Loaded {
        /// The offset the answer read up to: a record up to there may still be streamed after it.
        end: u64,
        silent: bool,
    },
    /// The records from a jump on fill the view, or newer ones were missed: those stay out until
    /// the person goes to the end.
    Cut,
    Failed {
        land: Land,
        failure: Failure,
    },
}

/// Where a log's answer puts the view.
#[derive(Clone)]
enum Land {
    /// On the last records, following new ones.
    Bottom,
    /// Where the person is by then: the lines on show are this log's, loaded up to this offset.
    Stay(u64),
    /// On the record at this log cursor, at the top.
    Record(String),
}

/// `former`: an older run's results, on show until newer ones are there.
enum Results {
    Loading {
        since: Instant,
        former: Option<Rc<Value>>,
        /// Why the last request for the same run's results failed, if one did.
        why: Option<String>,
    },
    /// Null for none.
    Loaded(Rc<Value>),
    Failed {
        failure: Failure,
        former: Option<Rc<Value>>,
    },
}

impl Results {
    const fn shown(&self) -> Option<&Rc<Value>> {
        match self {
            Self::Loaded(results) => Some(results),
            Self::Loading { former, .. } | Self::Failed { former, .. } => former.as_ref(),
        }
    }

    const fn why(&self) -> Option<&String> {
        match self {
            Self::Loaded(_) => None,
            Self::Loading { why, .. } => why.as_ref(),
            Self::Failed { failure, .. } => Some(&failure.why),
        }
    }
}

enum HistoryLoad {
    Done,
    Loading {
        since: Instant,
        /// The answer may lack a run that ended after the request: ask once more.
        again: bool,
        /// The newest `status` event since a run left the status, and since when one waits: it
        /// applies with the history that has that run, or after `STATUS_WAITS`.
        status: Option<(Instant, Value)>,
    },
    Failed(Failure),
}

/// A row of the tests tab, by its `TreeRow::key`. A failed test is listed above the tree and again
/// in it, and a test can have the key of the group beside it. Several tests of a run can share a
/// key, so theirs has which of them it is, counted from 1.
#[derive(Clone, PartialEq)]
enum TestRow {
    Failure(String, usize),
    Test(String, usize),
    Group(String),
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

#[derive(Clone, PartialEq)]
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

/// What `rows()` reads besides the view, so its cache is rebuilt when one changes.
#[derive(PartialEq)]
struct RowsKey {
    width: usize,
    filter: String,
    search: String,
    level: Option<Level>,
    source: Option<Source>,
    meta: BTreeSet<Col>,
    pid: Option<u64>,
    utc_offset: i64,
    expanded: Expanded,
}

enum Prompt {
    /// The target, its holder, and the tests to run (`Act::Run`).
    Take(Item, String, Vec<String>),
}

#[derive(Clone)]
enum Act {
    /// Open the target list.
    Targets,
    /// Pin this target, or unpin it.
    Pin(Item),
    /// Run the target: only these tests (`run`'s `only`), all when empty.
    Run(Vec<String>),
    /// Take this target over from its holder and run it, as `Run` does.
    Take(Item, Vec<String>),
    Stop,
    Mark,
    Open,
    Level(Option<Level>),
    Source(Option<Source>),
    /// Select this lease in the running block, showing the block.
    Lease(u64),
    Release(u64),
    Renew(u64),
    Cancel,
    Toggle(usize),
    Edit(Input),
    /// A simulator runtime id.
    Runtime(String),
    /// Row `i` of the open target, runtime or device list.
    Pick(usize),
    /// Open the target's simulator in `DeviceHub` on its next runs.
    Head(bool),
    /// Slim the target's next new simulators (the stored setting), or not.
    Slim(bool),
    /// Flip metadata column `i` of `Col::ALL`.
    Meta(usize),
    /// Focus the logs with the cursor on this row, counted from the bottom.
    Cursor(usize),
    /// Show this run of the running block, by its id.
    Show(String),
    /// Open or fold "recent"; open it, showing the sidebar, when that is hidden.
    Recent,
    Older,
    /// Hide or show the sidebar; below `WIDE`, fold it to a line or unfold it.
    Sidebar,
    /// Select this row of the tests tab.
    Test(TestRow),
    /// Mark or unmark this row of the tests tab.
    Check(TestRow),
    /// Select row `i` of the problems tab.
    Problem(usize),
    /// Show only the problems this branch added (true), or all.
    ProblemsNew(bool),
    /// Show only problems of this kind; again, all.
    ProblemsKind(&'static str),
    /// Open this tab of the container.
    View(ContainerTab),
    /// Open a test failure of this process in its logs at this cursor; without one, its error
    /// records.
    Failure(String, Option<String>),
}

/// A row of the tests tab (a group of tests, or a test) or of the problems tab (a file, or a
/// problem in it).
struct TreeRow {
    depth: usize,
    /// The target's name, a tab, and the group's or test's path joined by the results' `sep`. A
    /// problems row's starts `problems\t`.
    key: String,
    label: String,
    /// On a test's or a problem's row.
    item: Option<Value>,
    failed: usize,
    total: usize,
}

/// `test_rows()`'s last answer with what it read, so it is built again when one of those changes.
/// Results are the same only as the very same `Rc`: a run fetched twice may answer differently.
struct TestRows {
    target: String,
    results: Option<Rc<Value>>,
    open: HashSet<String>,
    rows: Rc<[(TestRow, TreeRow)]>,
}

struct App {
    /// Feeds `on_event` from background requests (`sims`, `run`, `history`); a `redraw` after an
    /// editor ran.
    tx: mpsc::Sender<Value>,
    /// Asks `load_logs` for a log: the request's number and its params.
    loader: mpsc::Sender<(u64, Value)>,
    asked_logs: u64,
    /// This worktree: the git root of the pane's cwd, else the cwd; resolved.
    root: PathBuf,
    local: Vec<Target>,
    /// The pinned ones of `items`.
    pins: Vec<Item>,
    /// Local targets that run on a simulator, by name: the daemon's current choice (`targets`'
    /// `sim`, null without Xcode).
    sim: HashMap<String, Value>,
    /// `sims`' runtimes; None while loading.
    runtimes: Option<Vec<Value>>,
    /// `sims`' physical devices.
    physical: Vec<Value>,
    /// Filter typed into the device list, and the highlighted row of the open list (the target list
    /// holds its own).
    device: String,
    pick: usize,
    /// This worktree's targets, as the target list orders them: see `rebuild_items`.
    items: Vec<Item>,
    /// The test ones of `items`, as of the last list that wasn't empty: `targets` is empty for a
    /// moment while a manifest is rewritten.
    test_targets: Vec<Item>,
    status: Value,
    /// The last `status` before the daemon went, for the runs that ended meanwhile.
    before_gone: Value,
    /// The chosen target, kept while `items` lacks it; None until `rebuild_items` sets the default.
    sel: Option<Item>,
    /// `None` is a mark rule.
    view: Vec<Option<Record>>,
    /// `rows()`'s last answer.
    rows_cache: Vec<(Line<'static>, usize)>,
    /// What `rows_cache` was built from and how many view entries it covers. Set to None where the
    /// view is replaced rather than appended to, so it is built again.
    rows_built: Option<(RowsKey, usize)>,
    expanded: Expanded,
    log: Option<Log>,
    filter: String,
    search: String,
    input: Option<Input>,
    level: Option<Level>,
    source: Option<Source>,
    prompt: Option<Prompt>,
    /// Questions that came up while something else was open.
    asked: Vec<Prompt>,
    /// The runs the daemon hasn't answered yet, each with the tests it was limited to.
    starting: Vec<(Item, Vec<String>)>,
    /// The other requests it hasn't answered yet, in the order they were made.
    actions: Vec<Action>,
    /// What became of those that failed, and when each first showed, so it clears `MSG_FOR` after.
    failed: Vec<(String, Option<Instant>)>,
    /// Every run and action without an answer, which the next one and quitting wait for.
    sending: Vec<Turn>,
    msg: String,
    /// `msg` as last drawn and when it first showed, so it clears `MSG_FOR` after.
    msg_since: Option<(String, Instant)>,
    /// Why there are no targets (`sidebar::no_targets`), from the last `targets` event.
    no_targets: String,
    /// Log rows scrolled up from the bottom; 0 follows new output.
    scroll: usize,
    page: usize,
    /// Clickable regions of the last frame.
    hits: Vec<(Rect, Act)>,
    logs_area: Rect,
    /// The running block as last drawn, for the wheel; empty when not drawn.
    running_area: Rect,
    list_room: u16,
    run_sel: RunSel,
    meta: Meta,
    /// Whether the sidebar (the running block) shows; kept in `tui.json`.
    sidebar: bool,
    recent: Recent,
    /// The running block's first row in view, counted from the line of an open "recent", from
    /// opening it or showing more of it until the next move; None follows the selection.
    recent_from: Option<usize>,
    /// `tui.json`; None until `run` loads it, so a test never writes the person's.
    ui_file: Option<PathBuf>,
    /// Seconds east of UTC, for log timestamps.
    utc_offset: i64,
    /// The shown process's pid, kept after it exits (status then reports none).
    pid: Option<u64>,
    focus: Focus,
    /// The log cursor's row, counted from the bottom like `scroll`.
    cursor: usize,
    /// Ended runs from `history`, oldest first; fetched on (re)connect.
    history: Vec<Value>,
    history_load: HistoryLoad,
    /// Every ended run, the last to end first: see `rebuild_runs`.
    runs: Vec<Value>,
    /// The running block's rows: see `rebuild_running`.
    running: Vec<RunRow>,
    /// The id of the process picked in the running block; its log shows instead of the selected
    /// target's latest.
    run: Option<String>,
    /// Each local test target's results (`tests`' target form), by name, with the newest ended run
    /// they were asked for after.
    results: HashMap<String, (String, Results)>,
    /// The tests tab's unfolded rows, by `TreeRow::key`.
    open: HashSet<String>,
    tests_built: RefCell<Option<TestRows>>,
    /// Marked tests and groups as `<target>\t<test or group id>` (`row_id`), all of one target.
    marks: HashSet<String>,
    /// The selected row of the tests tab; None until the person moves into it.
    test_sel: Option<TestRow>,
    /// The container's tab; it stays open as other processes are picked, until one is an ended test
    /// run with failures (`sync_picked`).
    container: ContainerTab,
    on_failure: OnFailure,
    /// The shown process's results (`tests`' process form), by its id.
    report_data: Option<(String, Results)>,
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
    repos: RefCell<HashMap<PathBuf, Option<PathBuf>>>,
}

/// `targets` as an event for `App::on_event`. A broken collie.toml (`bad_config`) mustn't keep the
/// pane shut: the event then carries no targets and the error, and the next one (on a change `run`
/// polls for, or a reconnect) picks a fixed file up.
/// `start` as in `request_with`.
fn targets_event(start: bool) -> Value {
    match request_with("targets", json!({}), start) {
        Ok(reply) => json!({"event": "targets", "data": reply.at("targets"), "msg": ""}),
        Err(err) => {
            let (data, fix) = match err.downcast_ref::<Coded>().map(|coded| &*coded.0) {
                None | Some("unavailable") => (Value::Null, ""),
                Some("bad_config") => (json!([]), " (fix it; the pane picks it up)"),
                Some(_) => (json!([]), ""),
            };
            json!({"event": "targets", "data": data,
                "msg": format!("{err:#}{fix}").replace('\n', " ")})
        }
    }
}

/// Hands a batch of daemon `frames` to `app`: of its statuses only the newest, marked `lagged` or
/// `dropped` for what the ones skipped carried.
fn on_frames(app: &mut App, frames: Vec<Value>) {
    // Each status replaces the one before, so only the newest of a batch is handled: handling
    // every one let a busy daemon queue them faster than the pane got through them, at full CPU
    // and ever more memory.
    let newest = frames.iter().rposition(|frame| frame.at("event") == "status");
    let lagged = frames
        .iter()
        .any(|frame| frame.at("event") == "status" && frame.at("lagged") == true);
    // A process that came and went within the batch is in none but a skipped frame: `on_event`
    // must still reload history for it.
    let ids = |frame: &Value| {
        frame
            .at("data")
            .at("processes")
            .as_array()
            .into_iter()
            .flatten()
            .map(|proc| proc["id"].clone())
            .collect::<Vec<_>>()
    };
    let dropped = newest.is_some_and(|n| {
        let last = frames.get(n).map(ids).unwrap_or_default();
        frames
            .iter()
            .filter(|frame| frame.at("event") == "status")
            .flat_map(ids)
            .any(|id| !last.contains(&id))
    });
    let before = mem::take(&mut app.msg);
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
}

pub(crate) fn run() -> Result<()> {
    let root = worktree(&env::current_dir()?);
    // Resolved once, as process dirs are in `section`: a cwd reached through a symlink must still
    // match.
    let real_root = fs::canonicalize(&root).unwrap_or(root);
    let targets = targets_event(true);
    let (tx, rx) = mpsc::channel();
    let app_tx = tx.clone();
    let poll_tx = tx.clone();
    let subscribe = |start| send_with("subscribe", json!({}), start, None, |_| {});
    let events = subscribe(true)?;
    // Targets come and go without the daemon hearing of it: an Xcode project has none until its
    // workspace exists (a new worktree, before `tuist generate`), a scheme is added, collie.toml is
    // fixed or broken.
    drop(thread::spawn(move || poll_targets(&poll_tx)));
    drop(thread::spawn(move || {
        let (mut pending, mut first) = (Some(events), None);
        loop {
            let rest = pending.take().into_iter().flatten().map_while(Result::ok);
            for frame in first.take().into_iter().chain(rest) {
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
            while pending.is_none() {
                thread::sleep(Duration::from_secs(1));
                pending = subscribe(false).ok().and_then(|mut frames| {
                    first = Some(frames.next()?.ok()?);
                    Some(frames)
                });
            }
            let loaded = targets_event(false);
            if loaded.at("data").is_null() {
                (pending, first) = (None, None);
            } else if tx.send(loaded).is_err() {
                return;
            }
        }
    }));
    let mut app = App::new(app_tx, real_root);
    let ui_file = state_dir().join("tui.json");
    (app.meta, app.sidebar, app.recent) = load_ui(&ui_file);
    app.ui_file = Some(ui_file);
    if !app.sidebar {
        app.focus = Focus::Logs;
    }
    app.on_event(&targets);
    restore_on_panic();
    let res = (|| -> Result<()> {
        let mut term = enter()?;
        execute!(io::stdout(), EnableMouseCapture)?;
        let (mut dirty, mut drawn) = (true, Instant::now());
        loop {
            let frames: Vec<Value> = rx.try_iter().collect();
            let redraw = frames.iter().any(|frame| frame.at("event") == "redraw");
            dirty |= frames.iter().any(|frame| {
                frame.at("event") != "log"
                    || app.log_id() == Some(text(frame.at("data").at("process")))
            });
            on_frames(&mut app, frames);
            dirty |= app.settle_loads(drawn);
            if redraw {
                term.clear()?;
            }
            if dirty || drawn.elapsed() >= IDLE_REDRAW {
                let (msg_before_draw, open_before_draw) = (app.msg.clone(), app.input.is_some());
                // Before the draw, so a load that turns `LOADING_AFTER` old during it draws again.
                drawn = Instant::now();
                _ = term.draw(|frame| app.draw(frame))?;
                dirty = app.msg != msg_before_draw || app.input.is_some() != open_before_draw;
            }
            // A quick answer shows at once instead of up to 100 ms late.
            let quick = app.loads().any(|since| since.elapsed() < LOADING_AFTER);
            if !event::poll(Duration::from_millis(if quick { 10 } else { 100 }))? {
                continue;
            }
            let said = mem::take(&mut app.msg);
            dirty |= match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press && !app.key(key.code) => {
                    return Ok(());
                }
                Event::Mouse(mouse) => {
                    app.mouse(mouse);
                    !matches!(mouse.kind, MouseEventKind::Moved | MouseEventKind::Drag(_))
                }
                Event::Key(_) | Event::Resize(..) => true,
                Event::FocusGained | Event::FocusLost | Event::Paste(_) => false,
            };
            app.settle_msg(said);
        }
    })();
    drop(execute!(io::stdout(), DisableMouseCapture));
    restore();
    for lost in app.lost_by_quitting(&rx) {
        eprintln!("{lost}");
    }
    res
}

fn restore_on_panic() {
    let hook = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        restore();
        hook(info);
    }));
}

fn enter() -> io::Result<Terminal<CrosstermBackend<io::Stdout>>> {
    enable_raw_mode()?;
    execute!(io::stdout(), EnterAlternateScreen)?;
    Terminal::new(CrosstermBackend::new(io::stdout()))
}

fn restore() {
    let left = disable_raw_mode().and_then(|()| execute!(io::stdout(), LeaveAlternateScreen));
    if let Err(err) = left {
        eprintln!("Failed to restore terminal: {err}");
    }
}

/// Sends a `targets_event` on `tx` whenever the targets change, until the pane is gone.
fn poll_targets(tx: &mpsc::Sender<Value>) {
    let mut last = None;
    loop {
        thread::sleep(Duration::from_secs(2));
        // Without `sims`, which would rerun simctl on every ask.
        let now = match request_with("targets", json!({"sims": false}), false) {
            Ok(reply) => Some(reply.at("targets").clone()),
            Err(err)
                if err.downcast_ref::<Coded>().is_some_and(|coded| coded.0 != "unavailable") =>
            {
                Some(format!("{err:#}").into())
            }
            Err(_) => None,
        };
        // A daemon from before `sims` ignores it and runs simctl on each ask, so it's asked only
        // once a minute until it's restarted.
        if now
            .as_ref()
            .and_then(Value::as_array)
            .is_some_and(|ts| ts.iter().any(|target| target.get("sim").is_some()))
        {
            thread::sleep(Duration::from_secs(58));
            continue;
        }
        if now.is_some() && now != last {
            let loaded = targets_event(false);
            if loaded.at("data").is_null() {
                continue;
            }
            last = now;
            if tx.send(loaded).is_err() {
                return;
            }
        }
    }
}

/// `tui.json` in `path`: the metadata columns, whether the sidebar shows (default: shown) and
/// "recent" (default: folded).
fn load_ui(path: &Path) -> (Meta, bool, Recent) {
    let saved = fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .unwrap_or_default();
    (
        serde_json::from_value(saved.at("meta").clone()).unwrap_or_default(),
        saved.at("sidebar").as_bool().unwrap_or(true),
        if saved.at("recent") == true {
            Recent::Open(RECENT_STEP)
        } else {
            Recent::Folded
        },
    )
}

impl App {
    fn save_ui(&self) -> io::Result<()> {
        let Some(path) = &self.ui_file else {
            return Ok(());
        };
        fs::create_dir_all(path.parent().unwrap_or_else(|| Path::new(".")))?;
        let recent = matches!(self.recent, Recent::Open(_));
        fs::write(
            path,
            json!({"meta": self.meta, "sidebar": self.sidebar, "recent": recent}).to_string(),
        )
    }

    fn new(tx: mpsc::Sender<Value>, root: PathBuf) -> Self {
        let (loader, asked) = mpsc::channel();
        let answers = tx.clone();
        drop(thread::spawn(move || loads::load_logs(&asked, &answers)));
        Self {
            tx,
            loader,
            asked_logs: 0,
            root,
            local: vec![],
            pins: vec![],
            sim: HashMap::new(),
            runtimes: None,
            physical: vec![],
            device: String::new(),
            pick: 0,
            items: vec![],
            test_targets: vec![],
            status: json!({}),
            before_gone: Value::Null,
            sel: None,
            view: vec![],
            rows_cache: vec![],
            rows_built: None,
            expanded: Expanded::Rows(HashSet::new()),
            log: None,
            filter: String::new(),
            search: String::new(),
            input: None,
            level: None,
            source: None,
            prompt: None,
            asked: vec![],
            starting: vec![],
            actions: vec![],
            failed: vec![],
            sending: vec![],
            msg: String::new(),
            msg_since: None,
            no_targets: String::new(),
            scroll: 0,
            page: 1,
            hits: vec![],
            logs_area: Rect::default(),
            running_area: Rect::default(),
            list_room: u16::MAX,
            run_sel: RunSel::Shown,
            meta: Meta::default(),
            sidebar: true,
            recent: Recent::Folded,
            recent_from: None,
            ui_file: None,
            utc_offset: utc_offset(),
            pid: None,
            focus: Focus::Running,
            cursor: 0,
            history: vec![],
            history_load: HistoryLoad::Done,
            runs: vec![],
            running: vec![],
            run: None,
            results: HashMap::new(),
            open: HashSet::new(),
            tests_built: RefCell::default(),
            marks: HashSet::new(),
            test_sel: None,
            container: ContainerTab::Logs,
            on_failure: OnFailure::OpenTests,
            report_data: None,
            problems: Value::Null,
            fetching: false,
            problems_new: false,
            problems_kind: None,
            problems_sel: 0,
            problems_after: None,
            repos: RefCell::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tui_json_keeps_meta_sidebar_and_recent() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/tmp/tui/tui.json");
        drop(fs::remove_dir_all(path.parent().unwrap()));
        let (_, shown, folded) = load_ui(&path);
        assert!(shown && folded == Recent::Folded, "without a file");
        let mut app = App::new(mpsc::channel().0, "/w".into());
        app.ui_file = Some(path.clone());
        _ = app.meta.shown.insert(Col::Pid);
        (app.sidebar, app.recent) = (false, Recent::Open(12));
        app.save_ui().unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            r#"{"meta":["time","level","source","pid"],"recent":true,"sidebar":false}"#
        );
        (app.meta, app.sidebar, app.recent) = load_ui(&path);
        assert!(app.meta.shown.contains(&Col::Pid) && !app.sidebar);
        assert_eq!(app.recent, Recent::Open(RECENT_STEP), "open, not how far");
        app.act(Act::Meta(0));
        let (resaved_meta, resaved_sidebar, resaved_recent) = load_ui(&path);
        assert_eq!(
            (resaved_meta.shown, resaved_sidebar, resaved_recent),
            ([Col::Level, Col::Source, Col::Pid].into(), false, Recent::Open(RECENT_STEP)),
            "a meta save keeps the others"
        );
        // A file from before the sidebar holds only `meta`.
        fs::write(&path, r#"{"meta":["pid"]}"#).unwrap();
        let (old_meta, old_sidebar, _) = load_ui(&path);
        assert!(old_meta.shown == [Col::Pid].into() && old_sidebar);
        fs::write(&path, r#"{"meta":{"pid":true}}"#).unwrap();
        assert_eq!(
            load_ui(&path).0.shown,
            Meta::default().shown,
            "an old map-shaped meta falls back to the defaults"
        );
    }
}

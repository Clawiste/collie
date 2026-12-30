use crate::builds::{Slots, Usage};
use crate::eco::{self, Sim, Target};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::value::Index;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::env;
use std::error::Error;
use std::fmt;
use std::fs;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process;
use std::process::Command;
use std::sync::PoisonError;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::Notify;
use tokio::sync::broadcast;
use tokio::task;

/// `eprintln!` into daemon.log, its first line stamped with the UTC time.
macro_rules! elog {
    ($($arg:tt)*) => {
        eprintln!("{} {}", $crate::daemon::stamp($crate::daemon::now_ms()), format_args!($($arg)*))
    };
}
pub(crate) use elog;

mod desktop;
mod dibs;
mod exec;
mod feed;
mod handover;
mod herdr;
mod history;
mod leases;
mod lifecycle;
mod methods;
mod output;
mod pins;
mod prepare;
mod problems;
mod profiles;
mod remote;
mod remote_copy;
mod remote_mirror;
mod remote_watch;
mod results;
mod run;
mod run_leases;
mod serve;
mod services;
mod sim_devices;
mod sim_templates;
mod sims;
mod slots;
mod stop;
#[cfg(test)]
mod testkit;
mod update;
mod update_swap;
mod wait;

use feed::Feed;
use leases::Leases;
use remote_copy::LostFiles;
use update::Swap;

pub(crate) use exec::inherit_stdio_only;
pub(crate) use feed::ascii;
pub(crate) use handover::check_handover;
#[cfg(test)]
pub(crate) use output::group;
pub(crate) use remote_copy::lost_files;
pub(crate) use serve::{resume, start, wait_gone};
pub(crate) use update::can_be_held;

/// The commit this binary was built from (`build.rs`); a `[remote]` takes work only at the same
/// one.
const VERSION: &str = env!("COLLIE_COMMIT");

fn home() -> PathBuf {
    env::var_os("HOME").map(PathBuf::from).unwrap_or_default()
}

pub(crate) fn state_dir() -> PathBuf {
    env::var_os("COLLIE_STATE_DIR")
        .map_or_else(|| home().join(".local/state/collie"), PathBuf::from)
}

/// Run logs. Disposable, so in the user's cache dir, which cleaners (and macOS under storage
/// pressure) may empty; beside the state when `COLLIE_STATE_DIR` isolates a daemon (tests).
pub(crate) fn logs_dir() -> PathBuf {
    if let Some(dir) = env::var_os("COLLIE_STATE_DIR") {
        return PathBuf::from(dir).join("logs");
    }
    let cache = match env::var_os("XDG_CACHE_HOME").filter(|dir| !dir.is_empty()) {
        _ if cfg!(target_os = "macos") => home().join("Library/Caches"),
        Some(dir) => PathBuf::from(dir),
        None => home().join(".cache"),
    };
    cache.join("collie/logs")
}

pub(crate) fn socket_path() -> PathBuf {
    state_dir().join("collie.sock")
}

/// When this binary was built: its file's modification time, Unix ms; 0 when unreadable. A daemon
/// takes it at start, so a rebuild since shows as a newer client.
pub(crate) fn build_time() -> u64 {
    env::current_exe().map_or(0, |binary| built_at(&binary))
}

fn built_at(binary: &Path) -> u64 {
    let modified = fs::metadata(binary).and_then(|meta| meta.modified());
    modified.map_or(0, |time| unix_ms(time.duration_since(UNIX_EPOCH).unwrap_or_default()))
}

pub(crate) fn now_ms() -> u64 {
    unix_ms(SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default())
}

fn unix_ms(since_epoch: Duration) -> u64 {
    u64::try_from(since_epoch.as_millis()).unwrap_or(u64::MAX)
}

/// Unix ms `ms` as RFC 3339 UTC with milliseconds, e.g. `2026-11-19T14:03:22.123Z`.
pub(crate) fn stamp(ms: u64) -> String {
    let (days, rem) = (ms.div_euclid(86_400_000), ms % 86_400_000);
    // Hinnant's civil_from_days:
    // https://howardhinnant.github.io/date_algorithms.html#civil_from_days
    let z = days.saturating_add(719_468);
    let (era, doe) = (z.div_euclid(146_097), z % 146_097);
    let yoe = doe
        .saturating_sub(doe.div_euclid(1460))
        .saturating_add(doe.div_euclid(36_524))
        .saturating_sub(doe.div_euclid(146_096))
        .div_euclid(365);
    let doy = doe.saturating_sub(
        yoe.saturating_mul(365)
            .saturating_add(yoe.div_euclid(4))
            .saturating_sub(yoe.div_euclid(100)),
    );
    let mp = doy.saturating_mul(5).saturating_add(2).div_euclid(153);
    let day = doy
        .saturating_sub(mp.saturating_mul(153).saturating_add(2).div_euclid(5))
        .saturating_add(1);
    let month = if mp < 10 {
        mp.saturating_add(3)
    } else {
        mp.saturating_sub(9)
    };
    let y = yoe
        .saturating_add(era.saturating_mul(400))
        .saturating_add(u64::from(month <= 2));
    format!(
        "{y:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem.div_euclid(3_600_000),
        rem.div_euclid(60_000) % 60,
        rem.div_euclid(1000) % 60,
        rem % 1000
    )
}

/// How long a building process, or a running one of a kind that ends by itself, may go without
/// output (`output_at`) before it is reported quiet.
const QUIET_MS: u64 = 5 * 60 * 1000;

/// Whether a process of `kind` ends by itself (test, build, task, exec), unlike an app or a server.
pub(crate) fn ends_by_itself(kind: &str) -> bool {
    matches!(kind, "test" | "build" | "task" | "exec")
}

/// Whether a process in `state` (as `Proc` serialises it) of `kind`, without output for `silent`
/// ms, is quiet: building, or running a kind that ends by itself, for `QUIET_MS` or more.
pub(crate) fn quiet(state: &str, kind: &str, silent: u64) -> bool {
    (state == "building" || state == "running" && ends_by_itself(kind)) && silent >= QUIET_MS
}

/// The process meant among `newest_first`: the newest, but when that one is `build_only`, a live
/// (not `ended`) run that isn't, which the build would hide. `newest` and the pane pick by it.
pub(crate) fn pick<'procs, T>(
    newest_first: &(impl Iterator<Item = &'procs T> + Clone),
    build_only: impl Fn(&T) -> bool,
    ended: impl Fn(&T) -> bool,
) -> Option<&'procs T> {
    let first = newest_first.clone().next()?;
    if !build_only(first) {
        return Some(first);
    }
    newest_first
        .clone()
        .find(|proc| !build_only(proc) && !ended(proc))
        .or(Some(first))
}

/// An error carrying a protocol error code such as `held`.
#[derive(Debug)]
pub(crate) struct Coded(pub String, pub String);

impl fmt::Display for Coded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.1)
    }
}

impl Error for Coded {}

pub(crate) fn coded(code: &str, msg: impl Into<String>) -> anyhow::Error {
    Coded(code.into(), msg.into()).into()
}

/// The `unavailable` of a daemon that moves to another build, with the params to change when the
/// request is sent again. Only it permits that: the daemon started nothing for the request.
#[derive(Debug)]
struct Moving(&'static str, Value);

impl fmt::Display for Moving {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl Error for Moving {}

/// `Value`'s `[]` as methods, for where `clippy::indexing_slicing` forbids the operator: `at` reads
/// like `self[i]`; `at_mut` is `&mut self[key]` but never panics.
pub(crate) trait At {
    /// `self[i]`: the value at key or index `i`; `Null` when it is missing or `self` is neither an
    /// object nor an array.
    fn at<I>(&self, i: I) -> &Value
    where
        I: Index;
    /// `&mut self[key]`: the value at `key`, inserted as `Null` when missing. A `self` that isn't
    /// an object becomes an empty one first (where `self[key]` would panic, unless it is `Null`).
    fn at_mut(&mut self, key: &str) -> &mut Value;
}

impl At for Value {
    fn at<I>(&self, i: I) -> &Value
    where
        I: Index,
    {
        static NULL: Value = Value::Null;
        self.get(i).unwrap_or(&NULL)
    }

    fn at_mut(&mut self, key: &str) -> &mut Value {
        if !self.is_object() {
            *self = Self::Object(serde_json::Map::new());
        }
        match self {
            Self::Object(map) => map.entry(key).or_insert(Self::Null),
            other @ (Self::Null
            | Self::Bool(_)
            | Self::Number(_)
            | Self::String(_)
            | Self::Array(_)) => other,
        }
    }
}

/// True when something accepts TCP connections on the loopback port.
pub(crate) fn port_open(port: u16) -> bool {
    [
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(Ipv6Addr::LOCALHOST),
    ]
    .into_iter()
    .any(|ip| {
        let addr = SocketAddr::new(ip, port);
        TcpStream::connect_timeout(&addr, Duration::from_millis(100)).is_ok()
    })
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum St {
    Building,
    /// Waiting for a physical device another holder has, before its run phase (built already if it
    /// has a build), or for a build slot (`awaits_slot`).
    Queued,
    Running,
    Exited,
    Crashed,
    /// Killed by collie when its run phase outlived its `timeout_ms`; not a crash.
    #[serde(rename = "timed-out")]
    TimedOut,
    /// Ended by collie: `stop`, a rerun or takeover, its dibs let go, or the daemon stopping;
    /// `signal` 15.
    Stopped,
}

/// How far a process got, whatever its `St`: it only moves forward.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
enum Stage {
    Unbuilt,
    /// Its run phase spawned; a `build` target's build succeeded.
    Built,
    /// Its app launched, or it runs without a simulator or device.
    Launched,
}

/// How much of its target a process does.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
enum Scope {
    Full,
    /// Some of its tests only (`run`'s `only`), so `tests` aren't the whole suite's.
    SomeTests,
    /// Its build only (the `build` method): no destination, no ports, no run phase.
    BuildOnly,
}

#[derive(Clone, Serialize, Deserialize)]
struct Proc {
    id: String,
    target: String,
    /// The target's kind; `exec` can't be rerun by name.
    kind: String,
    dir: PathBuf,
    state: St,
    code: Option<i32>,
    /// The signal that killed it; then `code` is null.
    signal: Option<i32>,
    pid: Option<u32>,
    holder: String,
    agent: Option<String>,
    /// The Herdr desktop terminal it was started from.
    terminal: Option<String>,
    leases: Vec<u64>,
    port: Option<u16>,
    simulator: Option<Sim>,
    device: Option<Sim>,
    since: u64,
    /// Unix ms; null while it runs.
    ended_at: Option<u64>,
    stage: Stage,
    /// Its newest output line says it waits on a lock another build holds (`eco::waits_for_lock`).
    blocked: bool,
    /// A test run's totals, `{"passed", "failed", "skipped", "duration_ms"}`: counted from its
    /// output while it runs (approximate), then the adapter's results when it has any; an exec's or
    /// a task's too, once its output reports a test. Null for other kinds and runners it can't
    /// count.
    tests: Option<Value>,
    scope: Scope,
    /// The `[profiles.*]` it runs with; null for none.
    profile: Option<String>,
    /// While it builds, how far, as `eco::Progress`: sent at most every 500 ms. Absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    progress: Option<Value>,
    /// The step count of its Xcode build, when that succeeded: the next build's estimated total.
    #[serde(skip_serializing_if = "Option::is_none")]
    steps: Option<u64>,
    /// The git branch of its dir when it started; null when detached or outside git.
    branch: Option<String>,
    /// The worktree its dir is in (`worktree`), when it started.
    worktree: PathBuf,
    /// The git common dir of its dir when it started, which all worktrees of a repo share; null
    /// outside git.
    repo: Option<String>,
    /// When a line of its output was last read or a phase started, Unix ms; for a `[remote]`
    /// mirror, when it last saw its twin's `output_at` move on (this clock, not the remote's).
    /// Null before either.
    output_at: Option<u64>,
    /// Its build problems' counts, `{"error", "warning", "lint"}` (the items are in
    /// `<id>.problems.json`); null for exec and a run stopped before it ended.
    problems: Option<Value>,
    /// CPU and memory of its process and all its descendants at the last sample; null while no
    /// process runs.
    usage: Option<Usage>,
    /// Queued for a build slot (`builds`), not for a device.
    awaits_slot: bool,
    /// Runs on the `[remote]` as `{"name": <its host>, "id": <its process there>}`, this one
    /// mirroring it; `id` is null while a queued process is moving there. Null when it runs here.
    remote: Option<Value>,
    /// The project files that changed in its copy on the `[remote]` while it ran there, `{"count",
    /// "files": [<the first 5>], "with": [<targets that ran there too>]}`; null when none did.
    not_copied_back: Option<LostFiles>,
    /// The state `finish` gives it, only ever `TimedOut` or `Stopped`: its run phase outlived its
    /// kill limit and is being killed, or its twin on the `[remote]` ended `stopped`. Not the state
    /// itself before then, which would count as ended while the process still lives.
    #[serde(skip)]
    ending: Option<St>,
    /// What starts it on the `[remote]` (`forward_request`), while it may still go there: not once
    /// it has held a build slot here.
    #[serde(skip)]
    forward: Option<Value>,
    #[serde(skip)]
    spec: Target,
}

impl Proc {
    const fn ended(&self) -> bool {
        matches!(self.state, St::Exited | St::Crashed | St::TimedOut | St::Stopped)
    }
}

struct State {
    procs: Vec<Proc>,
    leases: Leases,
    /// Set once shutdown starts; runs claimed after it are refused.
    stopping: bool,
    /// Processes whose log is still being written (a phase's output not yet drained), so `logs
    /// --follow` knows when an old process's log is complete.
    writing: HashSet<String>,
    /// When `prune` last started, Unix ms.
    pruned_at: u64,
    slots: Slots,
    swap: Swap,
}

struct Daemon {
    st: Mutex<State>,
    tx: broadcast::Sender<Value>,
    dir: PathBuf,
    /// `logs_dir()`.
    logs: PathBuf,
    /// `build_time()` at start.
    built: u64,
    /// Woken on every `changed`, so a process queued for a build slot looks again.
    wake: Notify,
    feed: Feed,
}

type Shared = Arc<Daemon>;

impl Daemon {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.st.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn snapshot(&self) -> Value {
        let st = self.lock();
        let mut snapshot = json!({
            "pid": process::id(),
            "processes": st.procs,
            "leases": st.leases.held,
            "queue": st.leases.queue,
            "builds": st.slots
        });
        let waiting = update::waiting(&st);
        drop(st);
        if let Some(update) = waiting {
            *snapshot.at_mut("update") = update;
        }
        snapshot
    }

    fn changed(&self) {
        drop(self.tx.send(json!({"event": "status", "data": self.snapshot()})));
        self.wake.notify_waiters();
        self.feed.state_changed();
    }

    fn log_path(&self, id: &str) -> PathBuf {
        self.logs.join(format!("{id}.log"))
    }
}

pub(crate) fn who(holder: &str, agent: Option<&str>) -> String {
    agent.map_or_else(|| holder.into(), |name| format!("{holder} ({name})"))
}

/// Processes named `target` (without one: held by `holder`), narrowed to cwd's repo when any are in
/// it, else (with a target) to those in the caller's `worktree`, or outside git (None) to those
/// under cwd while they are all in one worktree. Oldest first. A target that
/// is a process's id picks that one, in any worktree.
fn select<'procs>(
    procs: &'procs [Proc],
    cwd: &Path,
    worktree: Option<&Path>,
    target: Option<&str>,
    holder: &str,
) -> Vec<&'procs Proc> {
    if let Some(proc) = procs.iter().find(|proc| target == Some(proc.id.as_str())) {
        return vec![proc];
    }
    let mut selected: Vec<_> = procs
        .iter()
        .filter(|proc| target.map_or(proc.holder == holder, |n| proc.spec.name == n))
        .collect();
    if selected.iter().any(|proc| cwd.starts_with(&proc.spec.dir)) {
        selected.retain(|proc| cwd.starts_with(&proc.spec.dir));
    } else if target.is_some() {
        selected.retain(|proc| {
            worktree.map_or_else(|| proc.spec.dir.starts_with(cwd), |w| proc.worktree == w)
        });
        if worktree.is_none()
            && selected
                .first()
                .is_some_and(|first| selected.iter().any(|proc| proc.worktree != first.worktree))
        {
            selected.clear();
        }
    }
    selected
}

fn newest(
    daemon: &Shared,
    cwd: &Path,
    worktree: Option<&Path>,
    target: Option<&str>,
    holder: &str,
) -> Result<String> {
    let st = daemon.lock();
    let found = select(&st.procs, cwd, worktree, target, holder);
    let build_only = |proc: &&Proc| target.is_some() && proc.scope == Scope::BuildOnly;
    if let Some(proc) = pick(&found.iter().rev(), build_only, |proc| proc.ended()) {
        return Ok(proc.id.clone());
    }
    let elsewhere: Vec<String> = st
        .procs
        .iter()
        .rev()
        .filter(|proc| target == Some(proc.spec.name.as_str()))
        .take(3)
        .map(|proc| format!("{} in {}", proc.id, proc.worktree.display()))
        .collect();
    drop(st);
    let searched = worktree.map_or_else(
        || format!("above or below {} (outside git)", cwd.display()),
        |w| format!("in {}", w.display()),
    );
    let also = if elsewhere.is_empty() {
        String::new()
    } else {
        format!(" {searched}; elsewhere: {} (name one by its id)", elsewhere.join(", "))
    };
    Err(coded("not_found", format!("no process for {}{also}", target.unwrap_or(holder))))
}

async fn detect(cwd: &Path) -> Result<Vec<Target>> {
    let dir = cwd.to_path_buf();
    task::spawn_blocking(move || eco::detect_all(&dir)).await?
}

/// The repo a simulator choice or a pin is stored under: its git common dir, so all worktrees of a
/// repo share it.
fn repo_of(dir: &Path) -> String {
    common_dir(dir).unwrap_or_else(|| dir.to_string_lossy().into())
}

/// The git dir that all worktrees of `dir`'s repo share; None outside git.
fn common_dir(dir: &Path) -> Option<String> {
    git(dir, &["rev-parse", "--path-format=absolute", "--git-common-dir"])
}

/// `git <args>`'s stdout in `dir`, trimmed; None when it fails or prints nothing.
fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let mut cmd = Command::new("git");
    // A repo with git's fsmonitor on (seen with git 2.54): some of these start its daemon, which
    // stays.
    let output = inherit_stdio_only(&mut cmd).arg("-C").arg(dir).args(args).output().ok()?;
    let out = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (output.status.success() && !out.is_empty()).then_some(out)
}

/// The git toplevel of the worktree `dir` is in; None outside git.
fn toplevel(dir: &Path) -> Option<PathBuf> {
    git(dir, &["rev-parse", "--show-toplevel"]).map(PathBuf::from)
}

/// The worktree `dir` is in (its git toplevel), else `dir`.
pub(crate) fn worktree(dir: &Path) -> PathBuf {
    toplevel(dir).unwrap_or_else(|| dir.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::leases::Lease;
    use super::testkit::*;
    use super::*;

    #[test]
    fn a_name_picks_this_worktrees_processes_and_an_id_any() {
        let build = |id: &str, dir: &str, worktree: &str| {
            let mut proc = my_app(id, vec![], &Lease::default(), false);
            (proc.spec.name, proc.spec.dir, proc.worktree) =
                ("build".into(), dir.into(), worktree.into());
            proc
        };
        let nested = "/wa/.claude/worktrees/x";
        let procs = vec![
            build("pkg-1", "/wa/pkg", "/wa"),
            build("wb-1", "/wb", "/wb"),
            build("nest-1", nested, nested),
            build("sub-1", "/proj/sub", "/proj/sub"),
        ];
        let ids = |cwd: &str, worktree: Option<&str>, target: Option<&str>| {
            select(&procs, Path::new(cwd), worktree.map(Path::new), target, "w1:p1")
                .iter()
                .map(|proc| proc.id.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            ids("/wa", Some("/wa"), Some("build")),
            ["pkg-1"],
            "a sub-package's, from the worktree root; not a nested worktree's"
        );
        assert_eq!(
            ids(&format!("{nested}/src"), Some(nested), Some("build")),
            ["nest-1"],
            "the dir cwd is in"
        );
        assert!(
            ids("/wc", Some("/wc"), Some("build")).is_empty(),
            "never another worktree's by name"
        );
        assert_eq!(ids("/wc", Some("/wc"), Some("wb-1")), ["wb-1"], "an id, in any worktree");
        assert_eq!(ids("/proj", None, Some("build")), ["sub-1"], "outside git, those under cwd");
        let spread = [
            procs.clone(),
            vec![build("sub-2", "/proj/other", "/proj/other")],
        ]
        .concat();
        assert!(
            select(&spread, Path::new("/proj"), None, Some("build"), "w1:p1").is_empty(),
            "never several worktrees' at once"
        );
        assert_eq!(
            ids("/wc", Some("/wc"), None),
            ["pkg-1", "wb-1", "nest-1", "sub-1"],
            "without a target, all the holder's"
        );
        let mut st = state(Leases::default());
        st.procs = procs[..3].to_vec();
        let daemon: Shared = Arc::new(Daemon {
            st: Mutex::new(st),
            tx: broadcast::channel(1).0,
            dir: scratch(),
            logs: scratch(),
            built: 0,
            wake: Notify::default(),
            feed: Feed::default(),
        });
        let err = newest(&daemon, Path::new("/wc"), Some(Path::new("/wc")), Some("build"), "w1:p1")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("nest-1 in /wa/.claude/worktrees/x, wb-1 in /wb, pkg-1 in /wa"),
            "the others, newest first: {err}"
        );
    }

    #[test]
    fn a_name_means_the_live_full_run_over_a_newer_build_only_one() {
        let app = |id: &str, scope: Scope, ended: bool| {
            let mut proc = my_app(id, vec![], &Lease::default(), true);
            (proc.scope, proc.worktree) = (scope, proc.spec.dir.clone());
            if ended {
                (proc.state, proc.ended_at) = (St::Exited, Some(1));
            }
            proc
        };
        let mut st = state(Leases::default());
        st.procs = vec![
            app("full", Scope::Full, false),
            app("build", Scope::BuildOnly, true),
        ];
        let dir = st.procs[0].spec.dir.clone();
        let name = st.procs[0].spec.name.clone();
        let daemon: Shared = Arc::new(Daemon {
            st: Mutex::new(st),
            tx: broadcast::channel(1).0,
            dir: scratch(),
            logs: scratch(),
            built: 0,
            wake: Notify::default(),
            feed: Feed::default(),
        });
        let newest_id = |of: &Shared| newest(of, &dir, Some(&dir), Some(&name), "w1:p1").unwrap();
        assert_eq!(
            newest_id(&daemon),
            "full",
            "the running app, not the build that ended after it"
        );
        daemon.lock().procs[0].state = St::Exited;
        assert_eq!(newest_id(&daemon), "build", "with nothing live, the newest");
        daemon.lock().procs = vec![
            app("full", Scope::Full, false),
            app("rerun", Scope::Full, true),
        ];
        assert_eq!(newest_id(&daemon), "rerun", "an ended full run is the newest still");
        daemon.lock().procs = vec![
            app("full", Scope::Full, false),
            app("build", Scope::BuildOnly, true),
        ];
        let unnamed = newest(&daemon, &dir, Some(&dir), None, "w1:p1").unwrap();
        assert_eq!(unnamed, "build", "no name: the newest, whatever its target");
    }

    #[test]
    fn a_stamp_is_utc_rfc3339_with_milliseconds() {
        assert_eq!(stamp(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(stamp(1_795_097_002_123), "2026-11-19T14:03:22.123Z");
        assert_eq!(stamp(1_709_251_199_999), "2024-02-29T23:59:59.999Z", "a leap day");
        assert_eq!(stamp(951_868_800_000), "2000-03-01T00:00:00.000Z", "after a 400-year leap day");
    }
}

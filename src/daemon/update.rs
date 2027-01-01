use super::handover::{Frozen, Handover, Terms, raw};
use super::herdr::{Pane, open_panes};
use super::methods::send;
use super::stop::started;
use super::update_swap::{check, unavailable};
use super::{At as _, Moving, Proc, Shared, St, State, built_at, coded, ends_by_itself, now_ms};
use crate::eco::Sim;
use anyhow::{Context as _, Error, Result, bail, ensure};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::future;
use std::mem;
use std::os::fd::RawFd;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::copy;
use tokio::io::sink as discard;
use tokio::net::unix::OwnedWriteHalf;
use tokio::net::unix::pipe::Receiver;
use tokio::sync::watch;
use tokio::task;
use tokio::time;

tokio::task_local! {
    /// The request that `working` answers.
    pub(super) static REQUEST: u64;
}

/// Work that takes no longer isn't named as what an update waits for.
const BRIEF: Duration = Duration::from_secs(1);

pub(super) struct Run {
    pub(super) terms: Terms,
    pub(super) frozen: Option<Frozen>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Doing {
    Works,
    Waits,
    Held,
    Unread,
}

pub(super) struct Request {
    method: String,
    holder: Option<String>,
    doing: Doing,
    since: Instant,
}

struct Claimed {
    holder: String,
    waits_since: Option<u64>,
}

#[derive(Default)]
pub(super) struct Swap {
    claimed: Option<Claimed>,
    closed: watch::Sender<bool>,
    pub(super) requests: BTreeMap<u64, Request>,
    last_request: u64,
    pub(super) runs: HashMap<String, Run>,
    forgotten: BTreeMap<String, Instant>,
    pub(super) draining: usize,
    pub(super) unread: usize,
    pub(super) drained: Vec<RawFd>,
    /// Those that ran or held something when an update closed the daemon.
    pub(super) panes: Vec<Pane>,
}

impl Swap {
    pub(super) fn closed(&self) -> bool {
        *self.closed.borrow()
    }

    pub(super) fn begin(&mut self, id: &str, terms: Terms) {
        drop(self.runs.insert(id.to_owned(), Run { terms, frozen: None }));
    }

    pub(super) fn end(&mut self, id: &str) {
        drop(self.runs.remove(id));
    }

    pub(super) fn freeze(&mut self, id: &str, frozen: Frozen) {
        if let Some(run) = self.runs.get_mut(id) {
            run.frozen = Some(frozen);
        }
    }
}

pub(super) async fn closed(daemon: &Shared) {
    let mut closed = daemon.lock().swap.closed.subscribe();
    if closed.wait_for(|on| *on).await.is_err() {
        future::pending::<()>().await;
    }
}

/// Reads `pipe` and drops what it gives: a closed one would kill the process still holding it with
/// SIGPIPE on its next write. An update hands it over.
pub(super) fn drain(daemon: &Shared, mut pipe: Receiver) {
    {
        let mut st = daemon.lock();
        st.swap.draining = st.swap.draining.saturating_add(1);
    }
    let owned = Arc::clone(daemon);
    drop(tokio::spawn(async move {
        let mut nothing = discard();
        let left = tokio::select! {
            _ = copy(&mut pipe, &mut nothing) => None,
            () = closed(&owned) => pipe.into_nonblocking_fd().ok(),
        };
        let mut st = owned.lock();
        st.swap.draining = st.swap.draining.saturating_sub(1);
        st.swap.drained.extend(left.map(raw));
    }));
}

pub(super) struct Working(Shared, u64);

impl Working {
    pub(super) fn begin(
        daemon: &Shared,
        method: &str,
        holder: Option<&str>,
        doing: Doing,
    ) -> Option<Self> {
        let mut st = daemon.lock();
        if st.swap.closed() {
            return None;
        }
        let key = st.swap.last_request.saturating_add(1);
        st.swap.last_request = key;
        let request = Request {
            method: method.to_owned(),
            holder: holder.map(Into::into),
            doing,
            since: Instant::now(),
        };
        drop(st.swap.requests.insert(key, request));
        drop(st);
        Some(Self(Arc::clone(daemon), key))
    }

    pub(super) fn now(&self, doing: Doing) {
        if let Some(request) = self.0.lock().swap.requests.get_mut(&self.1) {
            request.doing = doing;
        }
    }
}

impl Drop for Working {
    fn drop(&mut self) {
        let claimed = {
            let mut st = self.0.lock();
            drop(st.swap.requests.remove(&self.1));
            st.swap.claimed.is_some()
        };
        if claimed {
            self.0.wake.notify_waiters();
        }
    }
}

const MOVING: &str = "the daemon is moving to another build; run it again";

pub(super) fn moving(resend: Value) -> Error {
    Moving(MOVING, resend).into()
}

/// Whether an update that waits may hold the request, which then names in `within` the run it was
/// made from.
pub(crate) fn can_be_held(method: &str, params: &Value) -> bool {
    match method {
        "run" | "build" | "exec" => true,
        "lease.acquire" => {
            matches!(params["resource"].as_str(), Some("simulator" | "postgres" | "redis"))
        }
        _ => false,
    }
}

/// The `COLLIE_RUN` of a `[prepare]` that request `key` runs outside any process.
pub(super) fn prepare_id(key: u64) -> String {
    format!("prepare-{key}")
}

/// `left` ends when the client is gone.
pub(super) async fn working(
    daemon: &Shared,
    method: &str,
    params: &Value,
    left: impl Future<Output = ()>,
    work: impl Future<Output = Result<Value>>,
) -> (Result<Value>, Option<Working>) {
    let doing = match method {
        _ if can_be_held(method, params) => Doing::Held,
        "wait" | "subscribe" | "events" => Doing::Waits,
        "logs" if params["follow"] == true => Doing::Waits,
        "lease.acquire" if params["wait"] == true => Doing::Waits,
        _ => Doing::Works,
    };
    let asked = Instant::now();
    let refused = || match (method, params["timeout_ms"].as_u64()) {
        ("subscribe", _) => coded("unavailable", MOVING),
        ("wait" | "lease.acquire", Some(ms)) if doing == Doing::Waits => {
            let gone = u64::try_from(asked.elapsed().as_millis()).unwrap_or(u64::MAX);
            moving(json!({"timeout_ms": ms.saturating_sub(gone)}))
        }
        _ => moving(json!({})),
    };
    let Some(guard) = Working::begin(daemon, method, params["holder"].as_str(), doing) else {
        return (Err(refused()), None);
    };
    if doing == Doing::Held {
        let key = guard.1;
        let admit = || {
            let mut st = daemon.lock();
            if st.swap.closed() {
                return Some(false);
            }
            if holds_runs(&st) && !awaits_run(&st, params["within"].as_str()) {
                return None;
            }
            if let Some(request) = st.swap.requests.get_mut(&key) {
                request.doing = Doing::Works;
            }
            drop(st);
            Some(true)
        };
        let held = async {
            loop {
                let woken = daemon.wake.notified();
                if let Some(admitted) = admit() {
                    return admitted;
                }
                woken.await;
            }
        };
        let admitted = if let Some(at_once) = admit() {
            at_once
        } else {
            tokio::select! {
                biased;
                () = left => {
                    let why = "it did not start: a waiting `collie daemon update` holds new runs. \
                        Run it again";
                    return (Err(coded("timeout", why)), Some(guard));
                }
                later = held => later,
            }
        };
        if !admitted {
            let why = "the daemon is moving to another build and started nothing; run it again";
            return (Err(Moving(why, json!({})).into()), Some(guard));
        }
    }
    let waits = doing == Doing::Waits;
    let answered = REQUEST.scope(guard.1, work);
    let res = if method == "events" {
        tokio::select! {
            res = answered => res,
            () = closed(daemon) => Err(refused()),
        }
    } else {
        // Never dropped halfway: dibs granted just then would be held by nobody, and a line half
        // written would run into the answer. Closing the daemon empties the queue, which ends its
        // wait, and `subscribe`, `wait` and `follow` end themselves; the last two say how to go on.
        let res = answered.await;
        let resumes = matches!(method, "wait" | "logs");
        let cut = waits && !resumes && res.is_err() && daemon.lock().swap.closed();
        if cut { Err(refused()) } else { res }
    };
    (res, Some(guard))
}

#[derive(Debug, PartialEq, Eq, Serialize)]
struct Awaited {
    name: String,
    holder: Option<String>,
}

/// What an update waits for, as its `waiting` frame and `status` show it. `target` names work that
/// is no process, which has no `id`; `device` is the one a run is queued for, and who holds it.
#[derive(Debug, PartialEq, Eq, Serialize)]
struct Blocker {
    id: Option<String>,
    target: String,
    holder: Option<String>,
    device: Option<Awaited>,
    #[serde(skip)]
    brief: bool,
}

impl Blocker {
    fn work(name: &str, holder: Option<&str>) -> Self {
        Self {
            id: None,
            target: name.into(),
            holder: holder.map(Into::into),
            device: None,
            brief: false,
        }
    }
}

/// The running process groups that `groups.json` lacks: just spawned, or `ps` failed then. The next
/// daemon would not stop them if the update killed this one.
fn unrecorded(st: &State) -> Vec<u32> {
    st.procs
        .iter()
        .filter(|proc| proc.remote.is_none() && proc.state == St::Running)
        .filter(|proc| st.writing.contains(&proc.id))
        .filter_map(|proc| proc.pid)
        .filter(|pid| !st.leases.groups.iter().any(|(group, _)| group == pid))
        .collect()
}

fn queued_for<'st>(st: &'st State, proc: &Proc) -> Option<&'st Sim> {
    let mut queue = st.leases.queue.iter();
    let waiter = queue.find(|waiter| waiter.process.as_ref() == Some(&proc.id))?;
    waiter.device.as_ref().filter(|_| proc.state == St::Queued)
}

fn holds_runs(st: &State) -> bool {
    let waits = st.swap.claimed.as_ref().is_some_and(|claimed| claimed.waits_since.is_some());
    waits && !st.stopping && !st.procs.iter().any(|proc| queued_for(st, proc).is_some())
}

/// The runs that are no longer listed, but whose log is still being written.
fn forgotten(st: &State) -> BTreeSet<String> {
    let writing = st.writing.iter().chain(st.swap.runs.keys());
    writing
        .filter(|id| !st.procs.iter().any(|proc| proc.id == **id))
        .cloned()
        .collect()
}

fn blocks(st: &State) -> Vec<Blocker> {
    let unrecorded = unrecorded(st);
    let writes = |id: &String| st.writing.contains(id) || st.swap.runs.contains_key(id);
    let blocking = |proc: &&Proc| {
        if proc.ended() {
            return writes(&proc.id);
        }
        proc.remote.is_some()
            || proc.state != St::Running
            || ends_by_itself(&proc.kind)
            || proc.ending.is_some()
            || !st.writing.contains(&proc.id)
            || proc.pid.is_none_or(|pid| unrecorded.contains(&pid))
    };
    let of_procs = st.procs.iter().filter(blocking).map(|proc| Blocker {
        id: Some(proc.id.clone()),
        device: queued_for(st, proc).map(|device| Awaited {
            name: device.name.clone(),
            holder: st.leases.device_lease(&device.udid).map(|lease| lease.holder.clone()),
        }),
        ..Blocker::work(&proc.target, Some(&proc.holder))
    });
    let mut found: Vec<Blocker> = of_procs.collect();
    found.extend(forgotten(st).into_iter().map(|id| Blocker {
        id: Some(id.clone()),
        brief: st.swap.forgotten.get(&id).is_none_or(|seen| seen.elapsed() < BRIEF),
        ..Blocker::work(&id, None)
    }));
    let queue = st.leases.queue.iter().filter(|waiter| waiter.process.is_none());
    let mut queued: Vec<&str> = queue.map(|waiter| waiter.holder.as_str()).collect();
    for request in st.swap.requests.values() {
        let holder = request.holder.as_deref();
        let working = match request.doing {
            Doing::Works => true,
            // One that hasn't joined the queue may still be granted its dibs at once.
            Doing::Waits if request.method == "lease.acquire" => {
                let place = queued.iter().position(|waiter| holder == Some(waiter));
                place.map(|at| queued.swap_remove(at)).is_none()
            }
            Doing::Waits | Doing::Held | Doing::Unread => false,
        };
        if working {
            found.push(Blocker {
                brief: request.since.elapsed() < BRIEF,
                ..Blocker::work(&request.method, holder)
            });
        }
    }
    for (on, work) in [
        (st.leases.creating > 0, "simulator creation"),
        (st.leases.to_retire().next().is_some(), "simulator removal"),
        (st.leases.removing > 0, "container removal"),
    ] {
        found.extend(on.then(|| Blocker::work(work, None)));
    }
    found
}

/// Whether an update can't go ahead before the run, or the `[prepare]`, `within` ends.
fn awaits_run(st: &State, within: Option<&str>) -> bool {
    let mut requests = st.swap.requests.iter();
    let prepares = requests.any(|(key, request)| {
        request.doing == Doing::Works && within == Some(prepare_id(*key).as_str())
    });
    let live = st.procs.iter().any(|proc| within == Some(&proc.id) && !proc.ended());
    prepares || live && blocks(st).iter().any(|work| work.id.as_deref() == within)
}

fn awaited(st: &State) -> Option<Value> {
    let named: Vec<Blocker> = blocks(st).into_iter().filter(|work| !work.brief).collect();
    (!named.is_empty()).then(|| json!({"holds_runs": holds_runs(st), "for": named}))
}

pub(super) fn waiting(st: &State) -> Option<Value> {
    let claimed = st.swap.claimed.as_ref()?;
    let since = claimed.waits_since?;
    let mut update = awaited(st)?;
    *update.at_mut("holder") = claimed.holder.as_str().into();
    *update.at_mut("since") = since.into();
    Some(update)
}

struct Claim<'run>(&'run Shared);

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        {
            let mut st = self.0.lock();
            if st.swap.closed() {
                return;
            }
            st.swap.claimed = None;
        }
        self.0.changed();
    }
}

async fn record_groups(daemon: &Shared) -> Result<()> {
    let missing = unrecorded(&daemon.lock());
    for pid in missing {
        if let Some(at) = task::spawn_blocking(move || started(pid)).await? {
            let mut st = daemon.lock();
            if unrecorded(&st).contains(&pid) {
                st.leases.groups.push((pid, at));
                st.leases.save();
            }
        }
    }
    Ok(())
}

async fn close(daemon: &Shared, id: &Value, w: &mut OwnedWriteHalf) -> Result<()> {
    let mut told = Value::Null;
    let mut waited = false;
    let mut open: Option<Vec<Pane>> = None;
    loop {
        // Before looking: what ends in between must still wake it.
        let woken = daemon.wake.notified();
        record_groups(daemon).await?;
        let (clear, data) = {
            let mut st = daemon.lock();
            ensure!(!st.stopping, coded("stopping", "the daemon is stopping"));
            let clear = blocks(&st).is_empty();
            if clear && let Some(late) = open.take() {
                let mut panes = mem::take(&mut st.swap.panes);
                panes.extend(late);
                panes.retain(|pane| {
                    st.leases.held.iter().any(|lease| lease.holder == pane.id)
                        || st.procs.iter().any(|proc| !proc.ended() && proc.holder == pane.id)
                });
                st.swap.panes = panes;
                _ = st.swap.closed.send_replace(true);
                for waiter in mem::take(&mut st.leases.queue) {
                    st.slots.leave(&format!("dibs:{}", waiter.id));
                }
                return Ok(());
            }
            let gone = forgotten(&st);
            st.swap.forgotten.retain(|run, _| gone.contains(run));
            for run in gone {
                _ = st.swap.forgotten.entry(run).or_insert_with(Instant::now);
            }
            let data = awaited(&st);
            drop(st);
            (clear, data)
        };
        if clear {
            if mem::take(&mut waited) {
                // herdr (0.5.11) stops listing a pane up to 100 ms before it tells that it closed.
                let now = open_panes().await.unwrap_or_default();
                daemon.lock().swap.panes = now;
                time::sleep(Duration::from_millis(200)).await;
            }
            open = Some(open_panes().await.unwrap_or_default());
            continue;
        }
        open = None;
        waited = true;
        if let Some(waits) = data
            && waits != told
        {
            send(w, &json!({"id": id, "event": "waiting", "data": waits})).await?;
            told = waits;
            daemon.changed();
        }
        // Again after 1 s: a deleted simulator or container wakes nobody, nor does a `ps` that
        // would now work, or a request that is named only after that long.
        drop(time::timeout(Duration::from_secs(1), woken).await);
    }
}

pub(super) async fn ready(
    daemon: &Shared,
    request: &Value,
    w: &mut OwnedWriteHalf,
    left: impl Future<Output = ()>,
) -> Result<Option<PathBuf>> {
    let params = request.at("params");
    let binary = PathBuf::from(params["binary"].as_str().context("missing binary")?);
    if built_at(&binary) == daemon.built {
        return Ok(None);
    }
    record_groups(daemon).await?;
    {
        let mut st = daemon.lock();
        let within = params["within"].as_str();
        if let Some(job) = within.filter(|_| awaits_run(&st, within)) {
            let why = format!(
                "{job} started this update, which would wait for {job} to end: run `collie daemon \
                update` outside it"
            );
            bail!(coded("bad_request", why));
        }
        if let Some(Claimed { holder, .. }) = &st.swap.claimed {
            let why = format!("another `collie daemon update` is under way ({holder})");
            bail!(coded("busy", why));
        }
        st.swap.claimed = Some(Claimed {
            holder: params["holder"].as_str().unwrap_or_default().to_owned(),
            waits_since: None,
        });
    }
    let _claim = Claim(daemon);
    let (owned, tried) = (Arc::clone(daemon), binary.clone());
    let checking = task::spawn_blocking(move || {
        let file = owned.dir.join("handover.json");
        let now = Handover::of(&mut owned.lock(), -1);
        let checked = now.write(&file).and_then(|()| check(&tried, &file));
        drop(fs::remove_file(&file));
        checked
    });
    let (early, refused) = tokio::join!(open_panes(), checking);
    if let Err(err) = refused? {
        return Err(unavailable(&err));
    }
    {
        let mut st = daemon.lock();
        st.swap.panes = early.unwrap_or_default();
        if let Some(claimed) = &mut st.swap.claimed {
            claimed.waits_since = Some(now_ms());
        }
    }
    tokio::select! {
        biased;
        () = left => bail!("its client left"),
        closed = close(daemon, request.at("id"), w) => closed?,
    }
    daemon.changed();
    Ok(Some(binary))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::Daemon;
    use crate::daemon::feed::Feed;
    use crate::daemon::leases::{Lease, Waiter};
    use crate::daemon::methods::{answer, subscribe};
    use crate::daemon::testkit::*;
    use std::pin::pin;
    use std::process;
    use std::sync::Mutex;
    use tokio::io::{AsyncBufReadExt as _, BufReader};
    use tokio::net::UnixStream;
    use tokio::sync::{Notify, broadcast};

    fn daemon(st: State) -> Shared {
        Arc::new(Daemon {
            st: Mutex::new(st),
            tx: broadcast::channel(16).0,
            dir: scratch(),
            logs: scratch(),
            built: 0,
            wake: Notify::default(),
            feed: Feed::default(),
        })
    }

    #[tokio::test]
    async fn a_process_whose_group_was_not_recorded_is_recorded_before_an_update() {
        let mut st = carrying();
        st.procs.first_mut().unwrap().pid = Some(process::id());
        st.leases.groups.clear();
        let asked = daemon(st);
        record_groups(&asked).await.unwrap();
        let at = started(process::id()).unwrap();
        assert_eq!(asked.lock().leases.groups, [(process::id(), at)]);
    }

    #[tokio::test]
    async fn an_update_that_gives_up_wakes_the_runs_it_held() {
        let asked = daemon(carrying());
        let woken = asked.wake.notified();
        drop(Claim(&asked));
        assert!(time::timeout(Duration::ZERO, woken).await.is_ok(), "they look again at once");
    }

    /// What blocks an update of `carrying()` after `change`, as `(id, target, holder)`.
    fn blocking(change: impl FnOnce(&mut State)) -> Vec<(Option<String>, String, Option<String>)> {
        let mut st = carrying();
        change(&mut st);
        let named = blocks(&st).into_iter();
        named.map(|work| (work.id, work.target, work.holder)).collect()
    }

    #[test]
    fn only_what_cannot_be_handed_over_blocks_an_update() {
        assert_eq!(blocking(|_| ()), [], "a running app is handed over");
        let app = [(Some("app-1".into()), "MyApp".into(), Some("w1:p1".into()))];
        let of_app = |change: fn(&mut Proc)| blocking(|st| change(st.procs.first_mut().unwrap()));
        assert_eq!(of_app(|proc| proc.kind = "test".into()), app, "a test");
        assert_eq!(of_app(|proc| proc.kind = "exec".into()), app, "an exec");
        assert_eq!(of_app(|proc| proc.state = St::Building), app, "a build");
        assert_eq!(of_app(|proc| proc.state = St::Queued), app, "a queued run");
        assert_eq!(of_app(|proc| proc.remote = Some(json!({}))), app, "a remote's mirror");
        assert_eq!(of_app(|proc| proc.ending = Some(St::Stopped)), app, "a stop");
        assert_eq!(of_app(|proc| proc.pid = None), app, "a run without its process yet");
        assert_eq!(of_app(|proc| proc.state = St::Exited), app, "an ended run's log");
        assert_eq!(blocking(|st| st.writing.clear()), app, "a run whose output is over");
        let ungrouped = blocking(|st| st.leases.groups.clear());
        assert_eq!(ungrouped, app, "a process the next daemon could not stop");
        let forgotten = [(Some("app-1".into()), "app-1".into(), None)];
        assert_eq!(blocking(|st| st.procs.clear()), forgotten, "a forgotten run's log");

        let own = |what: &str| [(None, what.to_owned(), None)];
        let created = blocking(|st| st.leases.creating = 1);
        assert_eq!(created, own("simulator creation"));
        let retired = blocking(|st| st.leases.devices.push("left-over".into()));
        assert_eq!(retired, own("simulator removal"));
        let removed = blocking(|st| st.leases.removing = 1);
        assert_eq!(removed, own("container removal"));
    }

    fn asking(method: &str, holder: Option<&str>, doing: Doing) -> Request {
        Request {
            method: method.into(),
            holder: holder.map(Into::into),
            doing,
            since: Instant::now(),
        }
    }

    #[test]
    fn an_update_waits_for_the_requests_being_worked_on() {
        let request = |holder: Option<&str>, method: &str, doing| {
            let asked = asking(method, holder, doing);
            blocking(|st| drop(st.swap.requests.insert(1, asked)))
        };
        let run = [(None, "stop".into(), Some("w1:p2".into()))];
        assert_eq!(request(Some("w1:p2"), "stop", Doing::Works), run);
        let sweep = [(None, "container sweep".into(), None)];
        assert_eq!(request(None, "container sweep", Doing::Works), sweep);
        assert_eq!(request(Some("w1:p2"), "wait", Doing::Waits), [], "it is told instead");
        assert_eq!(request(Some("w1:p2"), "run", Doing::Held), [], "it did not start");
        let dib = [(None, "lease.acquire".into(), Some("w1:p2".into()))];
        let unqueued = request(Some("w1:p2"), "lease.acquire", Doing::Waits);
        assert_eq!(unqueued, dib, "a dib about to be queued");
        let queued = blocking(|st| {
            let asked = asking("lease.acquire", Some("w1:p2"), Doing::Waits);
            drop(st.swap.requests.insert(1, asked));
            st.leases.queue.push(waiter("w1:p2", None, None));
        });
        assert_eq!(queued, [], "a queued dib is told instead");
    }

    fn waiter(holder: &str, device: Option<Sim>, process: Option<&str>) -> Waiter {
        Waiter {
            id: 1,
            holder: holder.into(),
            agent: None,
            resource: "device".into(),
            device,
            pid: None,
            name: None,
            priority: None,
            preferred: None,
            since: 0,
            process: process.map(Into::into),
            tx: None,
        }
    }

    #[test]
    fn new_runs_are_held_unless_a_run_is_queued_for_a_device() {
        let updating = |change: fn(&mut State)| {
            let mut st = carrying();
            st.swap.claimed = Some(Claimed {
                holder: "w1:p9".into(),
                waits_since: Some(5),
            });
            change(&mut st);
            st
        };
        let queue = |st: &mut State| {
            st.procs.first_mut().unwrap().state = St::Queued;
            let waits = waiter("w1:p1", Some(phone()), Some("app-1"));
            st.leases.queue.push(waits);
        };
        let hold = |st: &mut State| {
            st.leases.held.push(Lease {
                holder: "w1:p2".into(),
                resource: "device".into(),
                device: Some(phone()),
                ..Default::default()
            });
        };
        let test = |st: &mut State| {
            let mut test = st.procs.first().unwrap().clone();
            (test.id, test.kind, test.state) = ("test-2".into(), "test".into(), St::Running);
            test.target = "test".into();
            st.procs.push(test);
        };
        let named = json!({"id": "app-1", "target": "MyApp", "holder": "w1:p1",
            "device": {"name": "Test iPhone", "holder": "w1:p2"}});
        let tested = json!({"id": "test-2", "target": "test", "holder": "w1:p1", "device": null});

        let quiet = updating(|_| ());
        assert_eq!(waiting(&quiet), None, "nothing is in the way");
        let mut queued = updating(|_| ());
        queue(&mut queued);
        hold(&mut queued);
        let expected = json!({"holder": "w1:p9", "since": 5_i32, "holds_runs": false,
            "for": [named]});
        assert_eq!(waiting(&queued), Some(expected), "a run queued for a device");
        test(&mut queued);
        let both = json!({"holder": "w1:p9", "since": 5_i32, "holds_runs": false,
            "for": [named, tested]});
        assert_eq!(waiting(&queued), Some(both), "also while a test runs");

        let mut tests = updating(|_| ());
        test(&mut tests);
        let alone = json!({"holder": "w1:p9", "since": 5_i32, "holds_runs": true, "for": [tested]});
        assert_eq!(waiting(&tests), Some(alone), "a test alone");
        assert!(
            holds_runs(&updating(|st| {
                let app = st.procs.first_mut().unwrap();
                (app.state, app.awaits_slot) = (St::Queued, true);
            })),
            "a run queued for a build slot"
        );
        let granted = updating(|st| st.procs.first_mut().unwrap().state = St::Building);
        assert!(holds_runs(&granted), "a run that got its device");
        let dib = updating(|st| st.leases.queue.push(waiter("w1:p2", Some(phone()), None)));
        assert!(holds_runs(&dib), "a dib queued for a device is no run");
        assert!(!holds_runs(&carrying()), "no update waits");
        assert!(!holds_runs(&updating(|st| st.stopping = true)), "a stopping daemon refuses");
        let checking = updating(|st| {
            st.swap.claimed = Some(Claimed {
                holder: "w1:p9".into(),
                waits_since: None,
            });
        });
        assert!(!holds_runs(&checking), "the new build is still being checked");
        assert_eq!(waiting(&checking), None);
    }

    #[tokio::test]
    async fn a_line_being_sent_when_an_update_closes_the_daemon_is_finished() {
        let asked = daemon(carrying());
        let (client, stream) = UnixStream::pair().unwrap();
        let (_reader, mut w) = stream.into_split();
        let own = Arc::clone(&asked);
        drop(tokio::spawn(async move {
            let work = subscribe(&own, &mut w);
            let (res, _guard) =
                working(&own, "subscribe", &json!({}), future::pending(), work).await;
            send(&mut w, &answer(&own, &json!(1_i32), res)).await.unwrap();
        }));
        let mut lines = BufReader::new(client).lines();
        drop(lines.next_line().await.unwrap());
        let more_than_a_socket_holds = "x".repeat(4_000_000);
        let event = json!({"event": "log", "data": more_than_a_socket_holds});
        assert_eq!(asked.tx.send(event.clone()).unwrap(), 1, "it is subscribed");
        assert!(!lines.get_mut().fill_buf().await.unwrap().is_empty(), "a part of it came");
        _ = asked.lock().swap.closed.send_replace(true);
        let mut next = async || {
            let line = time::timeout(Duration::from_secs(20), lines.next_line()).await;
            serde_json::from_str::<Value>(&line.unwrap().unwrap().unwrap()).unwrap()
        };
        assert!(next().await == event, "the line is whole");
        assert_eq!(next().await["error"]["code"], "unavailable");
    }

    #[tokio::test]
    async fn a_held_request_goes_on_once_the_update_waits_for_its_run() {
        let mut st = carrying();
        st.swap.claimed = Some(Claimed {
            holder: "w1:p9".into(),
            waits_since: Some(5),
        });
        let asked = daemon(st);
        let params = json!({"holder": "w1:p1", "within": "app-1"});
        let work = async { Ok(json!("started")) };
        let mut held = pin!(working(&asked, "exec", &params, future::pending(), work));
        let early = time::timeout(Duration::from_millis(50), &mut held).await;
        assert!(early.is_err(), "the update doesn't wait for a running app");
        asked.lock().procs.first_mut().unwrap().ending = Some(St::Stopped);
        asked.changed();
        let (answer, _guard) = time::timeout(Duration::from_secs(20), held).await.unwrap();
        assert_eq!(answer.unwrap(), "started", "the app is being stopped, which it waits for");
    }

    #[test]
    fn only_a_run_that_an_update_waits_for_lets_its_requests_through() {
        let within = |change: fn(&mut Proc), id| {
            let mut st = carrying();
            change(st.procs.first_mut().unwrap());
            awaits_run(&st, id)
        };
        let test = |proc: &mut Proc| proc.kind = "test".into();
        assert!(within(test, Some("app-1")), "a test the update waits for");
        assert!(!within(test, Some("app-2")), "an id nobody has");
        assert!(!within(test, None), "a request from no run");
        assert!(!within(|_| (), Some("app-1")), "an app the update keeps");
        let ended = |proc: &mut Proc| proc.state = St::Exited;
        assert!(!within(ended, Some("app-1")), "an ended run whose log is still written");
        let mut forgotten = carrying();
        forgotten.procs.clear();
        assert!(!awaits_run(&forgotten, Some("app-1")), "a forgotten run");
        let mut preparing = carrying();
        drop(preparing.swap.requests.insert(1, asking("run", None, Doing::Works)));
        drop(preparing.swap.requests.insert(2, asking("run", None, Doing::Held)));
        assert!(awaits_run(&preparing, Some("prepare-1")), "a [prepare] that runs");
        assert!(!awaits_run(&preparing, Some("prepare-2")), "a held run has none");
        assert!(!awaits_run(&preparing, Some("prepare-3")), "one that is over");
    }

    #[test]
    fn a_request_is_named_once_it_took_a_second() {
        let mut st = carrying();
        let mut asked = asking("stop", Some("w1:p2"), Doing::Works);
        asked.since = asked.since.checked_add(BRIEF).unwrap();
        drop(st.swap.requests.insert(1, asked));
        assert_eq!(awaited(&st), None);
        asked = asking("stop", Some("w1:p2"), Doing::Works);
        asked.since = asked.since.checked_sub(Duration::from_secs(1)).unwrap();
        drop(st.swap.requests.insert(1, asked));
        let named = json!({"id": null, "target": "stop", "holder": "w1:p2", "device": null});
        assert_eq!(awaited(&st), Some(json!({"holds_runs": false, "for": [named]})));
    }

    #[test]
    fn a_forgotten_run_is_named_once_its_log_took_a_second_to_close() {
        let mut st = carrying();
        st.procs.clear();
        assert_eq!(awaited(&st), None, "just forgotten");
        let later = Instant::now().checked_add(BRIEF).unwrap();
        _ = st.swap.forgotten.insert("app-1".into(), later);
        assert_eq!(awaited(&st), None, "still brief");
        let earlier = Instant::now().checked_sub(BRIEF).unwrap();
        _ = st.swap.forgotten.insert("app-1".into(), earlier);
        let named = json!({"id": "app-1", "target": "app-1", "holder": null, "device": null});
        assert_eq!(awaited(&st), Some(json!({"holds_runs": false, "for": [named]})));
    }
}

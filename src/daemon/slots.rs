use super::dibs::drop_leases;
use super::herdr::agent_name;
use super::leases::{Lease, Leases, TTL_MS, Waiter};
use super::serve::background;
use super::stop::{started, survivors};
use super::{Shared, St, State, coded, now_ms};
use crate::builds::{self, Slots, Usage};
use anyhow::{Result, bail};
use serde_json::Value;
use std::collections::HashMap;
use std::process;
use std::sync::Arc;
use std::time::Duration;
use tokio::task;
use tokio::time;
use tokio::time::sleep;

/// At start: build dibs whose pid still runs as the process recorded take their slots back, oldest
/// first (possibly past the cap, which then holds the queue until they end); the rest ended while
/// the daemon was down and go.
pub(super) fn seat_build_dibs(
    leases: &mut Leases,
    slots: &mut Slots,
    started: impl Fn(u32) -> Option<String>,
) {
    let held: Vec<(u32, String)> = leases
        .held
        .iter()
        .filter_map(|lease| Some((lease.pid?, lease.pid_started.clone()?)))
        .collect();
    let live = survivors(&held, started);
    drop(leases.remove(
        |lease| lease.resource == "build" && !lease.pid.is_some_and(|pid| live.contains(&pid)),
        now_ms(),
    ));
    let mut seated: Vec<&Lease> =
        leases.held.iter().filter(|lease| lease.resource == "build").collect();
    seated.sort_by_key(|lease| lease.acquired_at);
    slots.running = seated.iter().map(|lease| format!("dibs:{}", lease.id)).collect();
}

/// A build slot process `.1` holds; given back on drop, so every way a phase ends frees it.
pub(super) struct Slot(Shared, pub(super) String);

impl Slot {
    /// Queues `id` for a slot and waits its turn (state `queued`, `awaits_slot`); None when it was
    /// stopped meanwhile, or moved to the remote (`moved`).
    pub(super) async fn take(daemon: &Shared, id: &str) -> Option<Self> {
        daemon.lock().slots.queued.push(id.into());
        loop {
            // Armed before looking, so a `changed` between the look and the await still wakes it.
            let woken = daemon.wake.notified();
            tokio::pin!(woken);
            _ = woken.as_mut().enable();
            let (got, flipped) = {
                let mut st = daemon.lock();
                let State { procs, slots, .. } = &mut *st;
                let got = match procs.iter_mut().find(|proc| proc.id == id) {
                    None => {
                        slots.queued.retain(|entry| entry != id);
                        (Some(None), true)
                    }
                    // Moved (`watch_remote`): its mirror carries on.
                    Some(proc)
                        if proc.remote.as_ref().is_some_and(|twin| !twin["id"].is_null()) =>
                    {
                        (Some(None), false)
                    }
                    // Moving: out of the queue meanwhile, so it can't also start here; put back if
                    // the move fails.
                    Some(proc) if proc.remote.is_some() => (None, false),
                    Some(proc) if slots.may_start(id) => {
                        slots.running.push(slots.queued.remove(0));
                        (proc.awaits_slot, proc.forward) = (false, None);
                        (Some(Some(Self(Arc::clone(daemon), id.into()))), true)
                    }
                    Some(proc) if !proc.awaits_slot => {
                        // The last phase's group is gone: a stop while queued mustn't kill whatever
                        // reuses its pid.
                        (proc.state, proc.pid, proc.awaits_slot) = (St::Queued, None, true);
                        (None, true)
                    }
                    Some(_) => (None, false),
                };
                drop(st);
                got
            };
            if flipped {
                daemon.changed();
            }
            if let Some(grant) = got {
                return grant;
            }
            woken.await;
        }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.lock().slots.running.retain(|entry| entry != &self.1);
        self.0.changed();
    }
}

/// Who holds each build slot: a process's target, or a build dib's name (else its holder).
pub(super) fn slot_holders(st: &State) -> Vec<String> {
    let dib = |id: &str| {
        st.leases
            .held
            .iter()
            .find(|lease| lease.id.to_string() == id)
            .map(|lease| lease.name.clone().unwrap_or_else(|| lease.holder.clone()))
    };
    let named = |entry: &String| {
        entry.strip_prefix("dibs:").map_or_else(
            || st.procs.iter().find(|proc| &proc.id == entry).map(|proc| proc.target.clone()),
            dib,
        )
    };
    st.slots.running.iter().filter_map(named).collect()
}

/// One look at build dib `id`'s turn: the dib once `pid` holds one or a slot is free for it; Err
/// once `pid` ended or is gone from the queue, or (without `wait`) when no slot is free; None while
/// it waits on.
fn try_grant(
    daemon: &Shared,
    id: u64,
    pid: u32,
    key: &str,
    at: &str,
    wait: bool,
) -> Option<Result<Lease>> {
    let mut guard = daemon.lock();
    let st = &mut *guard;
    let busy = (!wait).then(|| {
        let ahead = st.slots.queued.iter().position(|entry| entry == key).unwrap_or(0);
        let (running, cap, who) =
            (st.slots.running.len(), st.slots.cap, slot_holders(st).join(", "));
        let held = st.slots.short_of.map_or(String::new(), |what| {
            format!(", no other starts while the machine is short of {what}")
        });
        format!(
            "no build slot free for you now: {running} of {cap} busy ({who}), {ahead} queued \
            ahead{held}; pass --wait to queue"
        )
    });
    let State { leases, slots, .. } = st;
    let queued = leases.queue.iter().position(|w| w.id == id);
    let got = match (leases.held.iter().find(|lease| lease.pid == Some(pid)), queued) {
        (Some(lease), _) => Some(Ok(lease.clone())),
        // `watch_builds` saw the pid exit, or the holder's pane closed.
        (None, None) => Some(Err(coded(
            "not_found",
            format!("process {pid} ended before it got a build slot"),
        ))),
        (None, Some(i)) if slots.may_start(key) => {
            let w = leases.queue.remove(i);
            let now = now_ms();
            let lease = Lease {
                id,
                holder: w.holder,
                agent: w.agent,
                resource: w.resource,
                pid: w.pid,
                pid_started: Some(at.to_owned()),
                name: w.name,
                priority: w.priority,
                acquired_at: now,
                expires_at: now.saturating_add(TTL_MS),
                ..Default::default()
            };
            leases.held.push(lease.clone());
            leases.save();
            slots.running.push(key.to_owned());
            Some(Ok(lease))
        }
        (None, Some(_)) => busy.map(|why| Err(coded("busy", why))),
    };
    if got.is_some() {
        leases.queue.retain(|w| w.id != id);
        slots.leave(key);
    }
    drop(guard);
    got
}

/// A build slot for process `pid`, which collie doesn't run (a CI job): a build dib, held until
/// released or `pid` exits (`watch_builds`). With `wait`, queued for one (priority `ci`: ahead of
/// every build without one), like a process (`Slot::take`); the dib takes the waiter's id. The dib
/// `pid` already holds, if it has one.
pub(super) async fn build_dib(daemon: &Shared, params: &Value, holder: &str) -> Result<Lease> {
    if ["preferred", "device", "runtime", "image"]
        .iter()
        .any(|key| !params[key].is_null())
    {
        bail!(coded(
            "bad_request",
            "dibs on a build slot take --pid, --wait, --timeout, --priority and --name only"
        ));
    }
    let pid = params["pid"].as_u64().and_then(|n| u32::try_from(n).ok()).ok_or_else(|| {
        coded(
            "bad_request",
            "dibs on a build slot need --pid <pid>, the process that holds it",
        )
    })?;
    // pid 1's tree is the whole machine (cap pinned at 1, everything slowed); the daemon's own
    // counts collie's twice.
    if pid <= 1 || pid == process::id() {
        bail!(coded(
            "bad_request",
            format!("process {pid} can't hold a build slot; pass the job's own process")
        ));
    }
    let priority = match params["priority"].as_str() {
        None | Some("ci") => params["priority"].as_str().map(String::from),
        Some(other) => {
            bail!(coded("bad_request", format!("unknown priority {other}; the only one is ci")))
        }
    };
    let at = task::spawn_blocking(move || started(pid))
        .await?
        .ok_or_else(|| coded("not_found", format!("no process {pid}")))?;
    let (wait, name, agent) = (
        params["wait"] == true,
        params["name"].as_str().map(String::from),
        agent_name(holder).await,
    );
    let id = {
        let mut st = daemon.lock();
        if let Some(lease) = st.leases.held.iter().find(|lease| lease.pid == Some(pid)) {
            return Ok(lease.clone());
        }
        let id = st.leases.reserve();
        let waiter = Waiter {
            id,
            holder: holder.into(),
            agent,
            resource: "build".into(),
            device: None,
            pid: Some(pid),
            name,
            priority,
            preferred: None,
            since: now_ms(),
            process: None,
            tx: None,
        };
        st.slots.enqueue(format!("dibs:{id}"), waiter.priority.is_some());
        st.leases.queue.push(waiter);
        id
    };
    daemon.changed();
    let key = format!("dibs:{id}");
    let turn = async {
        loop {
            // Armed before looking, so a `changed` between the look and the await still wakes it.
            let woken = daemon.wake.notified();
            tokio::pin!(woken);
            _ = woken.as_mut().enable();
            let got = try_grant(daemon, id, pid, &key, &at, wait);
            if let Some(grant) = got {
                daemon.changed();
                return grant;
            }
            woken.await;
        }
    };
    if let Some(ms) = params["timeout_ms"].as_u64().filter(|_| wait) {
        // Only `woken` awaits, and a pass that grants returns without awaiting, so a timeout never
        // cuts a grant short.
        if let Ok(got) = time::timeout(Duration::from_millis(ms), turn).await {
            return got;
        }
        let mut st = daemon.lock();
        st.leases.queue.retain(|w| w.id != id);
        st.slots.leave(&key);
        drop(st);
        daemon.changed();
        bail!(coded("timeout", "dibs not granted before timeout"));
    }
    turn.await
}

/// Every `builds::EVERY_MS`: each live process's usage, and the total with the build dibs' trees
/// into the build-slot cap, and the whole machine's load into whether another build may start;
/// build dibs whose pid exited are released. While the cap is lowered for
/// pressure, every slot holder but one runs at background priority, so that one always runs at full
/// speed.
pub(super) async fn watch_builds(daemon: Shared) -> ! {
    let path = builds::config_path();
    // True at start, so the first sample takes every slot holder out of background priority: build
    // dibs seated again after a restart may have been slowed by the previous daemon.
    let mut slowed = true;
    let mut ticks = builds::ticks();
    loop {
        sleep(Duration::from_millis(builds::EVERY_MS)).await;
        let (path_owned, cores, sampled) = (path.clone(), daemon.lock().slots.cores, now_ms());
        let Ok((rows, (knobs, err), (machine, ticks_now))) = task::spawn_blocking(move || {
            (builds::sample(), builds::knobs(&path_owned, cores), builds::machine_load(ticks))
        })
        .await
        else {
            continue;
        };
        ticks = ticks_now;
        let (priorities, live, ended) = {
            let mut st = daemon.lock();
            let State { procs, slots, leases, .. } = &mut *st;
            let (mut total, mut trees) = (Usage::default(), HashMap::new());
            // Not a remote process's mirror: its usage is the remote's, copied, and no load here.
            for pr in procs.iter_mut().filter(|pr| pr.remote.is_none()) {
                pr.usage = pr.pid.map(|pid| {
                    let tree = builds::tree(&rows, pid);
                    let usage = builds::usage(&rows, &tree);
                    drop(trees.insert(pr.id.clone(), tree));
                    usage
                });
                (total.cpu, total.mem) = (
                    total.cpu + pr.usage.map_or(0.0_f64, |usage| usage.cpu),
                    total.mem.saturating_add(pr.usage.map_or(0, |usage| usage.mem)),
                );
            }
            // A build dib's pid is gone once it is missing from a sample taken after the dib was
            // granted (or the waiter queued); a failed `ps` (no rows) says nothing.
            let gone = |pid: Option<u32>, since: u64| {
                since < sampled
                    && !rows.is_empty()
                    && pid.is_none_or(|own| !rows.iter().any(|row| row.0 == own))
            };
            let mut ended = vec![];
            for lease in leases.held.iter().filter(|lease| lease.resource == "build") {
                if gone(lease.pid, lease.acquired_at) {
                    ended.push(lease.id);
                    continue;
                }
                let tree = lease.pid.map_or(vec![], |pid| builds::tree(&rows, pid));
                let usage = builds::usage(&rows, &tree);
                (total.cpu, total.mem) =
                    (total.cpu + usage.cpu, total.mem.saturating_add(usage.mem));
                drop(trees.insert(format!("dibs:{}", lease.id), tree));
            }
            // Its client may be gone too (a cancelled job), and it would block the queue's head for
            // good.
            let left: Vec<u64> = leases
                .queue
                .iter()
                .filter(|w| w.resource == "build" && gone(w.pid, w.since))
                .map(|w| w.id)
                .collect();
            leases.queue.retain(|w| !left.contains(&w.id));
            for id in &left {
                slots.leave(&format!("dibs:{id}"));
            }
            let before = slots.limits();
            slots.config_error = err;
            slots.step(knobs, total);
            slots.step_machine(machine);
            let live = !trees.is_empty() || !left.is_empty() || before != slots.limits();
            // Every sample while slowed: compilers start all the time, and the oldest changes as
            // builds end.
            let prioritised = |entry: &String| {
                leases
                    .held
                    .iter()
                    .any(|lease| lease.priority.is_some() && *entry == format!("dibs:{}", lease.id))
            };
            let full = slots.running.iter().position(prioritised).unwrap_or(0);
            let priorities: Vec<(Vec<u32>, bool)> = if slots.slowed || slowed {
                slots
                    .running
                    .iter()
                    .enumerate()
                    .filter_map(|(i, id)| Some((trees.remove(id)?, slots.slowed && i != full)))
                    .collect()
            } else {
                vec![]
            };
            slowed = slots.slowed;
            drop(st);
            (priorities, live, ended)
        };
        if !ended.is_empty() {
            drop(
                drop_leases(&daemon, |ls| ls.remove(|lease| ended.contains(&lease.id), now_ms()))
                    .await,
            );
        }
        for (pids, bg) in priorities {
            for pid in pids {
                background(pid, bg);
            }
        }
        if live {
            daemon.changed();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::leases::Ask;
    use crate::daemon::testkit::*;

    #[test]
    fn restart_seats_build_dibs_whose_pid_still_runs_oldest_first() {
        let mut ls = Leases {
            held: vec![
                ci_dib(1, 10, "A", 5),
                ci_dib(2, 20, "B", 1),
                ci_dib(3, 30, "C", 0),
                ci_dib(4, 40, "D", 3),
            ],
            ..Default::default()
        };
        drop(ls.acquire(Ask { holder: "w1:p1", ..Default::default() }, false, 0).unwrap());
        let mut slots = Slots::default();
        // 10 and 40 still run; 20's pid now belongs to a later process, 30 is gone.
        let now = |pid: u32| {
            [(10, "A"), (20, "B2"), (40, "D")]
                .iter()
                .find(|(live, _)| *live == pid)
                .map(|(_, started)| started.to_string())
        };
        seat_build_dibs(&mut ls, &mut slots, now);
        assert_eq!(slots.running, ["dibs:4", "dibs:1"]);
        assert_eq!(
            ls.held.iter().map(|lease| lease.resource.as_str()).collect::<Vec<_>>(),
            ["build", "build", "port"],
            "other dibs stay"
        );
    }
}

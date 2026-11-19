use super::herdr::agent_name;
use super::leases::{Lease, Leases, TTL_MS, Waiter, drop_leases};
use super::serve::background;
use super::stop::{started, survivors};
use super::{D, Proc, St, State, coded, now_ms};
use crate::builds::{self, Slots, Usage};
use anyhow::{Result, bail};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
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
        .filter_map(|l| Some((l.pid?, l.pid_started.clone()?)))
        .collect();
    let live = survivors(&held, started);
    leases.remove(|l| l.resource == "build" && !l.pid.is_some_and(|p| live.contains(&p)), now_ms());
    let mut seated: Vec<&Lease> = leases.held.iter().filter(|l| l.resource == "build").collect();
    seated.sort_by_key(|l| l.acquired_at);
    slots.running = seated.iter().map(|l| format!("dibs:{}", l.id)).collect();
}

/// A build slot process `.1` holds; given back on drop, so every way a phase ends frees it.
pub(super) struct Slot(D, pub(super) String);

impl Slot {
    /// Queues `id` for a slot and waits its turn (state `queued`, `awaits_slot`); None when it was
    /// stopped meanwhile, or moved to the remote (`moved`).
    pub(super) async fn take(d: &D, id: &str) -> Option<Self> {
        d.lock().slots.queued.push(id.into());
        loop {
            // Armed before looking, so a `changed` between the look and the await still wakes it.
            let woken = d.wake.notified();
            tokio::pin!(woken);
            woken.as_mut().enable();
            let (got, flipped) = {
                let mut st = d.lock();
                let State { procs, slots, .. } = &mut *st;
                let got = match procs.iter_mut().find(|p| p.id == id) {
                    None => {
                        slots.queued.retain(|q| q != id);
                        (Some(None), true)
                    }
                    // Moved (`watch_remote`): its mirror carries on.
                    Some(p) if p.remote.as_ref().is_some_and(|r| !r["id"].is_null()) => {
                        (Some(None), false)
                    }
                    // Moving: out of the queue meanwhile, so it can't also start here; put back if
                    // the move fails.
                    Some(p) if p.remote.is_some() => (None, false),
                    Some(p) if slots.may_start(id) => {
                        slots.running.push(slots.queued.remove(0));
                        (p.awaits_slot, p.forward) = (false, None);
                        (Some(Some(Self(Arc::clone(d), id.into()))), true)
                    }
                    Some(p) if !p.awaits_slot => {
                        // The last phase's group is gone: a stop while queued mustn't kill whatever
                        // reuses its pid.
                        (p.state, p.pid, p.awaits_slot) = (St::Queued, None, true);
                        (None, true)
                    }
                    Some(_) => (None, false),
                };
                drop(st);
                got
            };
            if flipped {
                d.changed();
            }
            if let Some(got) = got {
                return got;
            }
            woken.await;
        }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.lock().slots.running.retain(|r| r != &self.1);
        self.0.changed();
    }
}

/// Who holds each build slot: a process's target, or a build dib's name (else its holder).
pub(super) fn slot_holders(st: &State) -> Vec<String> {
    let dib = |id: &str| {
        st.leases
            .held
            .iter()
            .find(|l| l.id.to_string() == id)
            .map(|l| l.name.clone().unwrap_or_else(|| l.holder.clone()))
    };
    let named = |r: &String| {
        r.strip_prefix("dibs:")
            .map_or_else(|| st.procs.iter().find(|p| &p.id == r).map(|p| p.target.clone()), dib)
    };
    st.slots.running.iter().filter_map(named).collect()
}

/// One look at build dib `id`'s turn: the dib once `pid` holds one or a slot is free for it; Err
/// once `pid` ended or is gone from the queue, or (without `wait`) when no slot is free; None while
/// it waits on.
fn try_grant(d: &D, id: u64, pid: u32, key: &str, at: &str, wait: bool) -> Option<Result<Lease>> {
    let mut guard = d.lock();
    let st = &mut *guard;
    let busy = (!wait).then(|| {
        let ahead = st.slots.queued.iter().position(|q| q == key).unwrap_or(0);
        let (running, cap, who) =
            (st.slots.running.len(), st.slots.cap, slot_holders(st).join(", "));
        format!(
            "no build slot free for you now: {running} of {cap} busy ({who}), {ahead} queued \
             ahead; pass --wait to queue"
        )
    });
    let State { leases, slots, .. } = st;
    let queued = leases.queue.iter().position(|w| w.id == id);
    let got = match (leases.held.iter().find(|l| l.pid == Some(pid)), queued) {
        (Some(l), _) => Some(Ok(l.clone())),
        // `watch_builds` saw the pid exit, or the holder's pane closed.
        (None, None) => Some(Err(coded(
            "not_found",
            format!("process {pid} ended before it got a build slot"),
        ))),
        (None, Some(i)) if slots.may_start(key) => {
            let w = leases.queue.remove(i);
            let now = now_ms();
            let l = Lease {
                id,
                holder: w.holder,
                agent: w.agent,
                resource: w.resource,
                pid: w.pid,
                pid_started: Some(at.to_owned()),
                name: w.name,
                priority: w.priority,
                acquired_at: now,
                expires_at: now + TTL_MS,
                ..Default::default()
            };
            leases.held.push(l.clone());
            leases.save();
            slots.running.push(key.to_owned());
            Some(Ok(l))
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
pub(super) async fn build_dib(d: &D, p: &Value, holder: &str) -> Result<Lease> {
    if ["preferred", "device", "runtime", "image"].iter().any(|k| !p[k].is_null()) {
        bail!(coded(
            "bad_request",
            "dibs on a build slot take --pid, --wait, --timeout, --priority and --name only"
        ));
    }
    let pid = p["pid"].as_u64().and_then(|n| u32::try_from(n).ok()).ok_or_else(|| {
        coded(
            "bad_request",
            "dibs on a build slot need --pid <pid>, the process that holds it",
        )
    })?;
    // pid 1's tree is the whole machine (cap pinned at 1, everything slowed); the daemon's own
    // counts collie's twice.
    if pid <= 1 || pid == std::process::id() {
        bail!(coded(
            "bad_request",
            format!("process {pid} can't hold a build slot; pass the job's own process")
        ));
    }
    let priority = match p["priority"].as_str() {
        None | Some("ci") => p["priority"].as_str().map(String::from),
        Some(other) => {
            bail!(coded("bad_request", format!("unknown priority {other}; the only one is ci")))
        }
    };
    let at = tokio::task::spawn_blocking(move || started(pid))
        .await?
        .ok_or_else(|| coded("not_found", format!("no process {pid}")))?;
    let (wait, name, agent) = (
        p["wait"] == true,
        p["name"].as_str().map(String::from),
        agent_name(holder).await,
    );
    let id = {
        let mut st = d.lock();
        if let Some(l) = st.leases.held.iter().find(|l| l.pid == Some(pid)) {
            return Ok(l.clone());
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
    d.changed();
    let key = format!("dibs:{id}");
    let turn = async {
        loop {
            // Armed before looking, so a `changed` between the look and the await still wakes it.
            let woken = d.wake.notified();
            tokio::pin!(woken);
            woken.as_mut().enable();
            let got = try_grant(d, id, pid, &key, &at, wait);
            if let Some(got) = got {
                d.changed();
                return got;
            }
            woken.await;
        }
    };
    if let Some(ms) = p["timeout_ms"].as_u64().filter(|_| wait) {
        // Only `woken` awaits, and a pass that grants returns without awaiting, so a timeout never
        // cuts a grant short.
        if let Ok(got) = tokio::time::timeout(Duration::from_millis(ms), turn).await {
            return got;
        }
        let mut st = d.lock();
        st.leases.queue.retain(|w| w.id != id);
        st.slots.leave(&key);
        drop(st);
        d.changed();
        bail!(coded("timeout", "dibs not granted before timeout"));
    }
    turn.await
}

/// Frees the build slots of processes that no longer run (ended, or gone from `procs`): their ids.
fn free_stuck(slots: &mut Slots, procs: &[Proc]) -> Vec<String> {
    let stuck: Vec<String> = slots
        .running
        .iter()
        .filter(|r| {
            !r.starts_with("dibs:") && procs.iter().find(|p| p.id == **r).is_none_or(Proc::ended)
        })
        .cloned()
        .collect();
    slots.running.retain(|r| !stuck.contains(r));
    for id in &stuck {
        elog!("collie: freed the build slot of {id}, which no longer runs");
    }
    stuck
}

/// Every `builds::EVERY_MS`: each live process's usage, and the total with the build dibs' trees
/// into the build-slot cap; build dibs whose pid exited are released. While the cap is lowered for
/// pressure, every slot holder but one runs at background priority, so that one always runs at full
/// speed.
pub(super) async fn watch_builds(d: D) -> ! {
    let path = builds::config_path();
    // True at start, so the first sample takes every slot holder out of background priority: build
    // dibs seated again after a restart may have been slowed by the previous daemon.
    let mut slowed = true;
    loop {
        sleep(Duration::from_millis(builds::EVERY_MS)).await;
        let (p, cores, sampled) = (path.clone(), d.lock().slots.cores, now_ms());
        let Ok((rows, (knobs, err))) =
            tokio::task::spawn_blocking(move || (builds::sample(), builds::knobs(&p, cores))).await
        else {
            continue;
        };
        let (priorities, live, ended) = {
            let mut st = d.lock();
            let State { procs, slots, leases, .. } = &mut *st;
            let (mut total, mut trees) = (Usage::default(), HashMap::new());
            // Not a remote process's mirror: its usage is the remote's, copied, and no load here.
            for pr in procs.iter_mut().filter(|pr| pr.remote.is_none()) {
                pr.usage = pr.pid.map(|pid| {
                    let tree = builds::tree(&rows, pid);
                    let u = builds::usage(&rows, &tree);
                    trees.insert(pr.id.clone(), tree);
                    u
                });
                (total.cpu, total.mem) = (
                    total.cpu + pr.usage.map_or(0.0, |u| u.cpu),
                    total.mem + pr.usage.map_or(0, |u| u.mem),
                );
            }
            // A build dib's pid is gone once it is missing from a sample taken after the dib was
            // granted (or the waiter queued); a failed `ps` (no rows) says nothing.
            let gone = |pid: Option<u32>, since: u64| {
                since < sampled
                    && !rows.is_empty()
                    && pid.is_none_or(|pid| !rows.iter().any(|r| r.0 == pid))
            };
            let mut ended = vec![];
            for l in leases.held.iter().filter(|l| l.resource == "build") {
                if gone(l.pid, l.acquired_at) {
                    ended.push(l.id);
                    continue;
                }
                let tree = l.pid.map_or(vec![], |pid| builds::tree(&rows, pid));
                let u = builds::usage(&rows, &tree);
                (total.cpu, total.mem) = (total.cpu + u.cpu, total.mem + u.mem);
                trees.insert(format!("dibs:{}", l.id), tree);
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
            let stuck = free_stuck(slots, procs);
            let before = (slots.cap, slots.slowed);
            slots.config_error = err;
            slots.step(knobs, total);
            let live = !trees.is_empty()
                || !left.is_empty()
                || !stuck.is_empty()
                || before != (slots.cap, slots.slowed);
            // Every sample while slowed: compilers start all the time, and the oldest changes as
            // builds end.
            let prioritised = |r: &String| {
                leases
                    .held
                    .iter()
                    .any(|l| l.priority.is_some() && *r == format!("dibs:{}", l.id))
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
            drop_leases(&d, |ls| ls.remove(|l| ended.contains(&l.id), now_ms())).await;
        }
        for (pids, bg) in priorities {
            for pid in pids {
                background(pid, bg);
            }
        }
        if live {
            d.changed();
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
        ls.acquire(Ask { holder: "w1:p1", ..Default::default() }, false, 0).unwrap();
        let mut slots = Slots::default();
        // 10 and 40 still run; 20's pid now belongs to a later process, 30 is gone.
        let now = |p: u32| {
            [(10, "A"), (20, "B2"), (40, "D")]
                .iter()
                .find(|(q, _)| *q == p)
                .map(|(_, s)| s.to_string())
        };
        seat_build_dibs(&mut ls, &mut slots, now);
        assert_eq!(slots.running, ["dibs:4", "dibs:1"]);
        assert_eq!(
            ls.held.iter().map(|l| l.resource.as_str()).collect::<Vec<_>>(),
            ["build", "build", "port"],
            "other dibs stay"
        );
    }
}

use super::leases::{Ask, Lease, TTL_MS};
use super::{Coded, Proc, State, coded, now_ms, who};
use crate::eco::{self, Sim, SimKind, Target};
use anyhow::{Result, bail};
use tokio::sync::oneshot;

/// Takes the lease `fits` picks (a simulator still of the wanted kind, or the chosen physical
/// device) out of a process `from` picks (the holder's own for this target), so stopping that
/// process for a restart keeps it, and a simulator stays booted with the app's data. Renews it:
/// each run gets a fresh TTL.
pub(super) fn carry(
    st: &mut State,
    from: impl Fn(&Proc) -> bool,
    fits: impl Fn(&Lease) -> bool,
) -> Option<Lease> {
    let State { procs, leases, .. } = st;
    procs.iter_mut().filter(|proc| from(proc)).find_map(|proc| {
        let id = leases
            .held
            .iter()
            .find(|lease| proc.leases.contains(&lease.id) && fits(lease))?
            .id;
        proc.leases.retain(|lease_id| *lease_id != id);
        leases.renew(id, now_ms())
    })
}

/// `carry`'s `from` for a simulator run of `target` by `holder`: the holder's own process of
/// `target`, and for a test also its ended test processes in `target`'s dir (any test target), so a
/// worktree's test runs share one booted device in turn. Never another test target's running
/// process.
pub(super) fn sim_source<'run>(
    target: &'run Target,
    holder: &'run str,
) -> impl Fn(&Proc) -> bool + 'run {
    move |proc| {
        proc.holder == holder
            && proc.spec.dir == target.dir
            && (proc.spec.name == target.name
                || target.kind == "test" && proc.spec.kind == "test" && proc.ended())
    }
}

/// `carry`'s pick for a simulator run: the device must still be of the wanted kind and slim
/// setting. A slim device whose runtime doesn't keep it across a reboot (before iOS 18.5) never
/// fits: it may have rebooted stock since.
// ponytail: so re-runs there slim a new device each time (about a minute); verify on carry if that
// bites.
pub(super) fn sim_fits<'want>(
    kind: &'want SimKind,
    slim: Option<&'want [String]>,
) -> impl Fn(&Lease) -> bool + 'want {
    move |lease| {
        lease.simulator.as_ref().is_some_and(|sim| {
            let persists =
                || eco::platform(&sim.platform).is_some_and(|pf| pf.slim_persists(&sim.runtime));
            sim.device == kind.device_name
                && sim.runtime == kind.runtime_name
                && sim.slim.as_deref() == slim
                && (slim.is_none() || persists())
        })
    }
}

/// A run of target `name` by `holder` on physical device `dev`; with `take`, taking the target over
/// from anyone.
pub(super) struct DeviceClaim<'claim> {
    pub(super) holder: &'claim str,
    pub(super) agent: Option<String>,
    pub(super) take: bool,
    pub(super) dev: &'claim Sim,
    pub(super) name: &'claim str,
}

/// The lease a run of `name` takes on physical device `dev`: carried from `holder`'s own process
/// for this target (with `take`, from anyone's), else `holder`'s free-standing lease on it (from
/// `dibs acquire device`), else a new one. Code `busy` while any other lease has the device; a run
/// doesn't queue for it.
fn lease_device(
    st: &mut State,
    same: impl Fn(&Proc) -> bool,
    claim: DeviceClaim<'_>,
) -> Result<Lease> {
    let DeviceClaim { holder, agent, take, dev, name } = claim;
    let on = |lease: &Lease| lease.device.as_ref().is_some_and(|device| device.udid == dev.udid);
    if let Some(lease) = carry(st, |proc| same(proc) && (take || proc.holder == holder), on) {
        // A take-over hands the device over with the target, so no waiter gets it while the old
        // process stops.
        let Some(x) = st.leases.held.iter_mut().find(|x| x.id == lease.id && x.holder != holder)
        else {
            return Ok(lease);
        };
        (x.holder, x.agent) = (holder.into(), agent);
        let saved = x.clone();
        st.leases.save();
        return Ok(saved);
    }
    let State { procs, leases, .. } = st;
    let free_standing = |lease: &Lease| {
        lease.holder == holder && !procs.iter().any(|proc| proc.leases.contains(&lease.id))
    };
    if let Some(held) = leases.held.iter_mut().find(|lease| on(lease) && free_standing(lease)) {
        // Now the process's: released when it ends, and dropped by a daemon restart like any run
        // lease.
        (held.run, held.expires_at) = (true, now_ms().saturating_add(TTL_MS));
        let lease = held.clone();
        leases.save();
        return Ok(lease);
    }
    if let Some(lease) = leases.device_lease(&dev.udid) {
        bail!(coded(
            "busy",
            format!(
                "{}: dibs held by {}; the CLI's `collie run`/`exec` queue for it (unless \
                --no-queue), or run on a simulator this once with `collie run \"{name}\" \
                --runtime <version>`",
                dev.name,
                who(&lease.holder, lease.agent.as_deref())
            )
        ));
    }
    let id = leases.reserve();
    Ok(leases.grant(Lease {
        id,
        holder: holder.into(),
        agent,
        device: Some(dev.clone()),
        run: true,
        acquired_at: now_ms(),
        ..Default::default()
    }))
}

pub(super) type Claimed = (Option<Lease>, Option<oneshot::Receiver<Lease>>);

/// `lease_device`; or, when that is `busy` and the run may queue (`queue`: its process id; the
/// CLI's runs, never the pane's), a waiter for the device tagged with the process, which
/// `lifecycle` awaits before the run phase.
pub(super) fn claim_device(
    st: &mut State,
    same: impl Fn(&Proc) -> bool,
    claim: DeviceClaim<'_>,
    queue: Option<&str>,
) -> Result<Claimed> {
    let (holder, agent, dev) = (claim.holder, claim.agent.clone(), claim.dev);
    match lease_device(st, same, claim) {
        Err(err)
            if queue.is_some()
                && err.downcast_ref::<Coded>().is_some_and(|coded| coded.0 == "busy") =>
        {
            let (_, rx) = st.leases.enqueue(
                Ask {
                    holder,
                    agent,
                    device: Some(dev.clone()),
                    ..Default::default()
                },
                queue.map(String::from),
                now_ms(),
            );
            Ok((None, Some(rx)))
        }
        granted => granted.map(|lease| (Some(lease), None)),
    }
}

/// Makes the lease a queued process `id` was handed its run lease (released with it, dropped by a
/// daemon restart), renewed. False when the process is gone (the lease is released) or the lease is
/// (it expired while the build ran).
pub(super) fn adopt(st: &mut State, id: &str, lease: &Lease) -> bool {
    let State { procs, leases, .. } = st;
    let Some(proc) = procs.iter_mut().find(|proc| proc.id == id) else {
        drop(leases.release(lease.id, now_ms()));
        return false;
    };
    let Some(x) = leases.held.iter_mut().find(|x| x.id == lease.id) else {
        return false;
    };
    (x.run, x.expires_at, x.process) = (true, now_ms().saturating_add(TTL_MS), None);
    proc.leases.push(lease.id);
    proc.device.clone_from(&lease.device);
    leases.save();
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builds::Slots;
    use crate::daemon::exec::finish;
    use crate::daemon::feed::Feed;
    use crate::daemon::leases::Leases;
    use crate::daemon::stop::stop_where;
    use crate::daemon::testkit::*;
    use crate::daemon::update::Swap;
    use crate::daemon::{Daemon, Shared, St};
    use serde_json::json;
    use std::collections::HashSet;
    use std::os::unix::process::ExitStatusExt as _;
    use std::process::ExitStatus;
    use std::sync::{Arc, Mutex};
    use tokio::sync::Notify;
    use tokio::sync::{broadcast, mpsc};

    #[test]
    fn restart_carries_the_simulator_and_release_retires_it() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut ls = Leases { retire: Some(tx), ..Default::default() };
        let port = ls.acquire(Ask { holder: "w1:p1", ..Default::default() }, false, 0).unwrap();
        let id = ls.reserve();
        let sim = Sim {
            udid: "U1".into(),
            name: format!("collie {id}"),
            device: "iPhone 18 Pro".into(),
            runtime: "iOS 27.0".into(),
            slim: None,
            platform: "ios".into(),
        };
        let sim_lease = ls.grant(Lease {
            id,
            holder: "w1:p1".into(),
            simulator: Some(sim),
            run: true,
            ..Default::default()
        });
        assert!(sim_lease.run, "marked at grant, with no window before it");
        let lease_json = json!(sim_lease);
        assert_eq!(
            (
                &lease_json["resource"],
                &lease_json["simulator"]["name"],
                lease_json.get("port")
            ),
            (&json!("simulator"), &json!(format!("collie {id}")), None)
        );

        let proc = my_app("APP-1", vec![port.id, sim_lease.id], &sim_lease, true);
        let mut st = State {
            procs: vec![proc],
            leases: ls,
            stopping: false,
            writing: HashSet::new(),
            pruned_at: 0,
            slots: Slots::default(),
            swap: Swap::default(),
        };
        let mine =
            |holder: &'static str| move |pr: &Proc| pr.target == "MyApp" && pr.holder == holder;
        assert!(
            carry(&mut st, mine("w1:p2"), sim_fits(&kind("iPhone 18 Pro"), None)).is_none(),
            "another holder gets a fresh device"
        );
        assert!(
            carry(&mut st, mine("w1:p1"), sim_fits(&kind("iPhone 17 Pro"), None)).is_none(),
            "a changed kind gets a fresh device"
        );
        let carried =
            carry(&mut st, mine("w1:p1"), sim_fits(&kind("iPhone 18 Pro"), None)).unwrap();
        assert_eq!(carried.id, sim_lease.id);
        assert!(carried.expires_at > TTL_MS, "the restart gets a fresh TTL");
        assert_eq!(
            st.leases.held.iter().find(|lease| lease.id == sim_lease.id).unwrap().expires_at,
            carried.expires_at
        );
        // what stop_where releases for the restart
        let ids = st.procs[0].leases.clone();
        assert_eq!(
            st.leases
                .remove(|lease| ids.contains(&lease.id), 0)
                .iter()
                .map(|lease| lease.id)
                .collect::<Vec<_>>(),
            [port.id]
        );
        _ = rx.try_recv().unwrap_err();
        drop(st.leases.release(sim_lease.id, 0));
        assert_eq!(rx.try_recv().unwrap(), "U1");
    }

    #[test]
    fn unlaunched_failure_keeps_the_simulator_but_an_app_exit_retires_it() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut ls = Leases { retire: Some(tx), ..Default::default() };
        let mut sim_lease = |udid: &str| {
            let id = ls.reserve();
            let sim = Sim {
                udid: udid.into(),
                name: format!("collie {id}"),
                device: "iPhone 18 Pro".into(),
                runtime: "iOS 27.0".into(),
                slim: None,
                platform: "ios".into(),
            };
            ls.grant(Lease {
                id,
                holder: "w1:p1".into(),
                simulator: Some(sim),
                run: true,
                ..Default::default()
            })
        };
        let (failed, exited) = (sim_lease("FAILED"), sim_lease("EXITED"));
        let mut building = my_app("APP-1", vec![failed.id], &failed, false);
        building.state = St::Building;
        let running = my_app("APP-2", vec![exited.id], &exited, true);
        let daemon: Shared = Arc::new(Daemon {
            st: Mutex::new(State {
                procs: vec![building, running],
                leases: ls,
                stopping: false,
                writing: HashSet::new(),
                pruned_at: 0,
                slots: Slots::default(),
                swap: Swap::default(),
            }),
            tx: broadcast::channel(1).0,
            dir: scratch(),
            logs: scratch(),
            built: 0,
            wake: Notify::default(),
            feed: Feed::default(),
        });
        finish(&daemon, "APP-1", Some(ExitStatus::from_raw(1 << 8)));
        finish(&daemon, "APP-2", Some(ExitStatus::from_raw(0)));
        assert_eq!(rx.try_recv().unwrap(), "EXITED");
        assert!(rx.try_recv().is_err(), "the build failure's device stays");
        let mut st = daemon.lock();
        assert_eq!(st.procs[0].state, St::Crashed);
        let carried = carry(
            &mut st,
            |proc| proc.id == "APP-1" && proc.holder == "w1:p1",
            sim_fits(&kind("iPhone 18 Pro"), None),
        );
        drop(st);
        assert_eq!(carried.map(|lease| lease.id), Some(failed.id));
    }

    #[test]
    fn a_test_run_carries_the_simulator_of_the_holders_ended_test_run() {
        let mut ls = Leases {
            retire: Some(mpsc::unbounded_channel().0),
            ..Default::default()
        };
        let mut lease = |udid: &str| {
            let id = ls.reserve();
            let sim = Sim {
                udid: udid.into(),
                name: format!("collie {id}"),
                device: "iPhone 18 Pro".into(),
                runtime: "iOS 27.0".into(),
                slim: None,
                platform: "ios".into(),
            };
            ls.grant(Lease {
                id,
                holder: "w1:p1".into(),
                simulator: Some(sim),
                run: true,
                ..Default::default()
            })
        };
        let (running, ended) = (lease("RUNNING"), lease("ENDED"));
        let test = |id: &str, name: &str, held: &Lease, state: St| {
            let mut proc = my_app(id, vec![held.id], held, false);
            (proc.target, proc.spec.name, proc.spec.kind, proc.state) =
                (name.into(), name.into(), "test".into(), state);
            proc
        };
        let procs = vec![
            test("F-1", "ListCoreTests", &running, St::Running),
            test("D-1", "SyncCoreTests", &ended, St::Exited),
        ];
        let target = procs[0].spec.clone();
        let mut st = State {
            procs,
            leases: ls,
            stopping: false,
            writing: HashSet::new(),
            pruned_at: 0,
            slots: Slots::default(),
            swap: Swap::default(),
        };
        let sim_kind = kind("iPhone 18 Pro");
        let fits = || sim_fits(&sim_kind, None);
        let search = Target {
            name: "SearchCoreTests".into(),
            ..target.clone()
        };
        assert!(
            carry(&mut st, sim_source(&search, "w1:p2"), fits()).is_none(),
            "another holder's"
        );
        let app = Target {
            name: "MyApp".into(),
            kind: "app".into(),
            ..target
        };
        assert!(
            carry(&mut st, sim_source(&app, "w1:p1"), fits()).is_none(),
            "an app run doesn't take a test's device"
        );
        let elsewhere = Target { dir: "/other".into(), ..search.clone() };
        assert!(
            carry(&mut st, sim_source(&elsewhere, "w1:p1"), fits()).is_none(),
            "another worktree's"
        );
        let carried = carry(&mut st, sim_source(&search, "w1:p1"), fits()).unwrap();
        assert_eq!(
            carried.id, ended.id,
            "the ended SyncCoreTests run's, never the running ListCoreTests run's"
        );
        assert!(st.procs[1].leases.is_empty() && st.procs[0].leases == [running.id]);
    }

    #[test]
    fn a_queued_run_waits_its_turn_with_dibs_waiters_and_adopts_its_lease() {
        let mut ls = Leases::default();
        let held = ls
            .acquire(
                Ask {
                    holder: "w1:p1",
                    device: Some(phone()),
                    ..Default::default()
                },
                false,
                0,
            )
            .unwrap();
        let mut st = state(ls);
        let claim = |state: &mut State, holder: &str, queue: Option<&str>| {
            claim_device(
                state,
                |_| false,
                DeviceClaim {
                    holder,
                    agent: None,
                    take: false,
                    dev: &phone(),
                    name: "x",
                },
                queue,
            )
        };
        let (lease, rx_a) = claim(&mut st, "claude:a", Some("a-1")).unwrap();
        assert!(lease.is_none());
        let (_, mut rx_dibs) = st.leases.enqueue(
            Ask {
                holder: "w1:p3",
                device: Some(phone()),
                ..Default::default()
            },
            None,
            0,
        );
        let (_, rx_b) = claim(&mut st, "claude:b", Some("b-1")).unwrap();
        assert_eq!(
            st.leases.queue.iter().map(|w| w.process.as_deref()).collect::<Vec<_>>(),
            [Some("a-1"), None, Some("b-1")]
        );
        let err = claim(&mut st, "w1:p9", None).unwrap_err();
        assert_eq!(
            err.downcast_ref::<Coded>().unwrap().0,
            "busy",
            "without `queue` (the pane's runs)"
        );
        // FIFO across run and dibs waiters; the run's lease becomes its run lease.
        drop(st.leases.release(held.id, 0));
        let got = rx_a.unwrap().try_recv().unwrap();
        assert!(!got.run);
        st.procs.push(my_app("a-1", vec![], &held, false));
        assert!(adopt(&mut st, "a-1", &got));
        assert!(
            st.leases.held.iter().any(|entry| entry.id == got.id && entry.run)
                && st.procs[0].leases == [got.id]
        );
        drop(st.leases.release(got.id, 0));
        let dibs = rx_dibs.try_recv().unwrap();
        drop(st.leases.release(dibs.id, 0));
        // A process gone by the time its turn comes releases the lease.
        let late = rx_b.unwrap().try_recv().unwrap();
        assert!(!adopt(&mut st, "b-1", &late));
        assert!(st.leases.device_lease(&phone().udid).is_none());
    }

    #[tokio::test]
    async fn a_device_handed_to_a_run_still_building_goes_back_when_it_ends() {
        let mut ls = Leases::default();
        let held = ls
            .acquire(
                Ask {
                    holder: "w1:p1",
                    device: Some(phone()),
                    ..Default::default()
                },
                false,
                0,
            )
            .unwrap();
        let mut st = state(ls);
        let mut rxs = vec![];
        for id in ["a-1", "b-1"] {
            rxs.push(
                claim_device(
                    &mut st,
                    |_| false,
                    DeviceClaim {
                        holder: "claude:a",
                        agent: None,
                        take: false,
                        dev: &phone(),
                        name: "x",
                    },
                    Some(id),
                )
                .unwrap()
                .1,
            );
            let mut proc = my_app(id, vec![], &held, false);
            proc.state = St::Building;
            st.procs.push(proc);
        }
        // Released during a-1's build: handed to it, though it doesn't take it (`adopt`) until its
        // run phase.
        drop(st.leases.release(held.id, 0));
        assert_eq!(
            st.leases
                .device_lease(&phone().udid)
                .and_then(|lease| lease.process.clone())
                .as_deref(),
            Some("a-1")
        );
        let daemon: Shared = Arc::new(Daemon {
            st: Mutex::new(st),
            tx: broadcast::channel(16).0,
            dir: scratch(),
            logs: scratch(),
            built: 0,
            wake: Notify::default(),
            feed: Feed::default(),
        });
        finish(&daemon, "a-1", None); // its build failed
        assert_eq!(
            daemon
                .lock()
                .leases
                .device_lease(&phone().udid)
                .and_then(|lease| lease.process.clone())
                .as_deref(),
            Some("b-1"),
            "back, to the next in line"
        );
        drop(stop_where(&daemon, |proc| proc.id == "b-1").await); // stopped mid-build
        assert!(daemon.lock().leases.device_lease(&phone().udid).is_none());
        // A lease gone by the run phase (its TTL ran out) fails the run instead of using the device
        // anyway.
        let mut locked = daemon.lock();
        locked.procs.push(my_app("c-1", vec![], &held, false));
        assert!(!adopt(&mut locked, "c-1", &held));
        drop(locked);
        drop(rxs);
    }

    #[tokio::test]
    async fn a_queued_run_that_ends_or_is_stopped_leaves_the_queue() {
        let mut ls = Leases::default();
        let held = ls
            .acquire(
                Ask {
                    holder: "w1:p1",
                    device: Some(phone()),
                    ..Default::default()
                },
                false,
                0,
            )
            .unwrap();
        let mut st = state(ls);
        let mut rxs = vec![];
        for id in ["a-1", "b-1"] {
            rxs.push(
                claim_device(
                    &mut st,
                    |_| false,
                    DeviceClaim {
                        holder: "claude:a",
                        agent: None,
                        take: false,
                        dev: &phone(),
                        name: "x",
                    },
                    Some(id),
                )
                .unwrap()
                .1,
            );
            let mut proc = my_app(id, vec![], &held, false);
            proc.state = St::Queued;
            st.procs.push(proc);
        }
        let daemon: Shared = Arc::new(Daemon {
            st: Mutex::new(st),
            tx: broadcast::channel(16).0,
            dir: scratch(),
            logs: scratch(),
            built: 0,
            wake: Notify::default(),
            feed: Feed::default(),
        });
        finish(&daemon, "a-1", None); // its build failed
        drop(stop_where(&daemon, |proc| proc.id == "b-1").await);
        assert!(daemon.lock().leases.queue.is_empty());
        drop(daemon.lock().leases.release(held.id, 0));
        assert!(
            daemon.lock().leases.device_lease(&phone().udid).is_none(),
            "no ghost process got it"
        );
        drop(rxs);
    }

    #[test]
    fn restart_carries_the_device_and_another_holder_is_busy() {
        let mut ls = Leases::default();
        let id = ls.reserve();
        let lease = ls.grant(Lease {
            id,
            holder: "w1:p1".into(),
            device: Some(phone()),
            run: true,
            ..Default::default()
        });
        let mut st = State {
            procs: vec![my_app("APP-1", vec![lease.id], &lease, true)],
            leases: ls,
            stopping: false,
            writing: HashSet::new(),
            pruned_at: 0,
            slots: Slots::default(),
            swap: Swap::default(),
        };
        let same = |proc: &Proc| proc.target == "MyApp";
        let code =
            |result: Result<Lease>| result.unwrap_err().downcast_ref::<Coded>().unwrap().0.clone();
        assert_eq!(
            code(lease_device(
                &mut st,
                same,
                DeviceClaim {
                    holder: "w1:p2",
                    agent: None,
                    take: false,
                    dev: &phone(),
                    name: "MyApp"
                }
            )),
            "busy"
        );
        assert_eq!(st.procs[0].leases, [lease.id], "a refused run takes nothing");
        let carried = lease_device(
            &mut st,
            same,
            DeviceClaim {
                holder: "w1:p1",
                agent: None,
                take: false,
                dev: &phone(),
                name: "MyApp",
            },
        )
        .unwrap();
        assert_eq!(carried.id, lease.id);
        assert!(carried.expires_at > TTL_MS, "the restart gets a fresh TTL");
        assert!(st.procs[0].leases.is_empty(), "stopping the old process leaves it alone");
        // A take-over: the device moves to the new holder with the target, under the same lease.
        st.procs[0].leases = vec![lease.id];
        let taken = lease_device(
            &mut st,
            same,
            DeviceClaim {
                holder: "w1:p2",
                agent: Some("codex".into()),
                take: true,
                dev: &phone(),
                name: "MyApp",
            },
        )
        .unwrap();
        assert_eq!(
            (taken.id, taken.holder.as_str(), taken.agent.as_deref()),
            (lease.id, "w1:p2", Some("codex"))
        );
        assert_eq!(st.leases.held[0].holder, "w1:p2");
        assert_eq!(st.procs[0].leases, Vec::<u64>::new());
    }

    #[test]
    fn run_adopts_the_holders_free_standing_device_lease() {
        let mut ls = Leases::default();
        let held = ls
            .acquire(
                Ask {
                    holder: "w1:p1",
                    device: Some(phone()),
                    ..Default::default()
                },
                false,
                0,
            )
            .unwrap();
        assert!(!held.run);
        let mut st = State {
            procs: vec![],
            leases: ls,
            stopping: false,
            writing: HashSet::new(),
            pruned_at: 0,
            slots: Slots::default(),
            swap: Swap::default(),
        };
        let same = |proc: &Proc| proc.target == "MyApp";
        let code =
            |result: Result<Lease>| result.unwrap_err().downcast_ref::<Coded>().unwrap().0.clone();
        assert_eq!(
            code(lease_device(
                &mut st,
                same,
                DeviceClaim {
                    holder: "w1:p2",
                    agent: None,
                    take: true,
                    dev: &phone(),
                    name: "MyApp"
                }
            )),
            "busy",
            "take doesn't take a free-standing lease"
        );
        let adopted = lease_device(
            &mut st,
            same,
            DeviceClaim {
                holder: "w1:p1",
                agent: None,
                take: false,
                dev: &phone(),
                name: "MyApp",
            },
        )
        .unwrap();
        assert_eq!(adopted.id, held.id);
        assert!(adopted.run && adopted.expires_at > TTL_MS, "now the process's, renewed");
        assert_eq!(st.leases.held.len(), 1);
        drop(st.leases.release(held.id, 0));
        let fresh = lease_device(
            &mut st,
            same,
            DeviceClaim {
                holder: "w1:p2",
                agent: None,
                take: false,
                dev: &phone(),
                name: "MyApp",
            },
        )
        .unwrap();
        assert_eq!((fresh.holder.as_str(), fresh.run), ("w1:p2", true));
    }
}

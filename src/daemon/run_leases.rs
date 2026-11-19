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
    procs.iter_mut().filter(|p| from(p)).find_map(|p| {
        let id = leases.held.iter().find(|l| p.leases.contains(&l.id) && fits(l))?.id;
        p.leases.retain(|l| *l != id);
        leases.renew(id, now_ms())
    })
}

/// `carry`'s `from` for a simulator run of `t` by `holder`: the holder's own process of `t`, and
/// for a test also its ended test processes in `t`'s dir (any test target), so a worktree's test
/// runs share one booted device in turn. Never another test target's running process.
pub(super) fn sim_source<'run>(
    t: &'run Target,
    holder: &'run str,
) -> impl Fn(&Proc) -> bool + 'run {
    move |p| {
        p.holder == holder
            && p.t.dir == t.dir
            && (p.t.name == t.name || t.kind == "test" && p.t.kind == "test" && p.ended())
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
    move |l| {
        l.simulator.as_ref().is_some_and(|s| {
            let persists =
                || eco::platform(&s.platform).is_some_and(|pf| pf.slim_persists(&s.runtime));
            s.device == kind.device_name
                && s.runtime == kind.runtime_name
                && s.slim.as_deref() == slim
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
    let on = |l: &Lease| l.device.as_ref().is_some_and(|s| s.udid == dev.udid);
    if let Some(l) = carry(st, |p| same(p) && (take || p.holder == holder), on) {
        // A take-over hands the device over with the target, so no waiter gets it while the old
        // process stops.
        let Some(x) = st.leases.held.iter_mut().find(|x| x.id == l.id && x.holder != holder) else {
            return Ok(l);
        };
        (x.holder, x.agent) = (holder.into(), agent);
        let x = x.clone();
        st.leases.save();
        return Ok(x);
    }
    let State { procs, leases, .. } = st;
    let free_standing =
        |l: &Lease| l.holder == holder && !procs.iter().any(|p| p.leases.contains(&l.id));
    if let Some(l) = leases.held.iter_mut().find(|l| on(l) && free_standing(l)) {
        // Now the process's: released when it ends, and dropped by a daemon restart like any run
        // lease.
        (l.run, l.expires_at) = (true, now_ms().saturating_add(TTL_MS));
        let l = l.clone();
        leases.save();
        return Ok(l);
    }
    if let Some(l) = leases.device_lease(&dev.udid) {
        bail!(coded(
            "busy",
            format!(
                "{}: dibs held by {}; the CLI's `collie run`/`exec` queue for it (unless \
                --no-queue), or run on a simulator this once with `collie run \"{name}\" \
                --runtime <version>`",
                dev.name,
                who(&l.holder, l.agent.as_deref())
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
        Err(e) if queue.is_some() && e.downcast_ref::<Coded>().is_some_and(|c| c.0 == "busy") => {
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
        r => r.map(|l| (Some(l), None)),
    }
}

/// Makes the lease a queued process `id` was handed its run lease (released with it, dropped by a
/// daemon restart), renewed. False when the process is gone (the lease is released) or the lease is
/// (it expired while the build ran).
pub(super) fn adopt(st: &mut State, id: &str, l: &Lease) -> bool {
    let State { procs, leases, .. } = st;
    let Some(p) = procs.iter_mut().find(|p| p.id == id) else {
        drop(leases.release(l.id, now_ms()));
        return false;
    };
    let Some(x) = leases.held.iter_mut().find(|x| x.id == l.id) else {
        return false;
    };
    (x.run, x.expires_at, x.process) = (true, now_ms().saturating_add(TTL_MS), None);
    p.leases.push(l.id);
    p.device.clone_from(&l.device);
    leases.save();
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builds::Slots;
    use crate::daemon::exec::finish;
    use crate::daemon::leases::Leases;
    use crate::daemon::stop::stop_where;
    use crate::daemon::testkit::*;
    use crate::daemon::{D, Daemon, St};
    use serde_json::json;
    use std::collections::HashSet;
    use std::os::unix::process::ExitStatusExt as _;
    use std::process::ExitStatus;
    use std::sync::{Arc, Mutex};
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
        let s = ls.grant(Lease {
            id,
            holder: "w1:p1".into(),
            simulator: Some(sim),
            run: true,
            ..Default::default()
        });
        assert!(s.run, "marked at grant, with no window before it");
        let v = json!(s);
        assert_eq!(
            (&v["resource"], &v["simulator"]["name"], v.get("port")),
            (&json!("simulator"), &json!(format!("collie {id}")), None)
        );

        let p = my_app("APP-1", vec![port.id, s.id], &s, true);
        let mut st = State {
            procs: vec![p],
            leases: ls,
            stopping: false,
            writing: HashSet::new(),
            pruned_at: 0,
            slots: Slots::default(),
        };
        let mine = |h: &'static str| move |pr: &Proc| pr.target == "MyApp" && pr.holder == h;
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
        assert_eq!(carried.id, s.id);
        assert!(carried.expires_at > TTL_MS, "the restart gets a fresh TTL");
        assert_eq!(
            st.leases.held.iter().find(|l| l.id == s.id).unwrap().expires_at,
            carried.expires_at
        );
        // what stop_where releases for the restart
        let ids = st.procs[0].leases.clone();
        assert_eq!(
            st.leases
                .remove(|l| ids.contains(&l.id), 0)
                .iter()
                .map(|l| l.id)
                .collect::<Vec<_>>(),
            [port.id]
        );
        _ = rx.try_recv().unwrap_err();
        drop(st.leases.release(s.id, 0));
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
        let d: D = Arc::new(Daemon {
            st: Mutex::new(State {
                procs: vec![building, running],
                leases: ls,
                stopping: false,
                writing: HashSet::new(),
                pruned_at: 0,
                slots: Slots::default(),
            }),
            tx: broadcast::channel(1).0,
            dir: scratch(),
            logs: scratch(),
            built: 0,
            wake: tokio::sync::Notify::default(),
        });
        finish(&d, "APP-1", Some(ExitStatus::from_raw(1 << 8)));
        finish(&d, "APP-2", Some(ExitStatus::from_raw(0)));
        assert_eq!(rx.try_recv().unwrap(), "EXITED");
        assert!(rx.try_recv().is_err(), "the build failure's device stays");
        let mut st = d.lock();
        assert_eq!(st.procs[0].state, St::Crashed);
        let carried = carry(
            &mut st,
            |p| p.id == "APP-1" && p.holder == "w1:p1",
            sim_fits(&kind("iPhone 18 Pro"), None),
        );
        drop(st);
        assert_eq!(carried.map(|l| l.id), Some(failed.id));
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
        let test = |id: &str, name: &str, l: &Lease, state: St| {
            let mut p = my_app(id, vec![l.id], l, false);
            (p.target, p.t.name, p.t.kind, p.state) =
                (name.into(), name.into(), "test".into(), state);
            p
        };
        let procs = vec![
            test("F-1", "ListCoreTests", &running, St::Running),
            test("D-1", "SyncCoreTests", &ended, St::Exited),
        ];
        let t = procs[0].t.clone();
        let mut st = State {
            procs,
            leases: ls,
            stopping: false,
            writing: HashSet::new(),
            pruned_at: 0,
            slots: Slots::default(),
        };
        let k = kind("iPhone 18 Pro");
        let fits = || sim_fits(&k, None);
        let search = Target {
            name: "SearchCoreTests".into(),
            ..t.clone()
        };
        assert!(
            carry(&mut st, sim_source(&search, "w1:p2"), fits()).is_none(),
            "another holder's"
        );
        let app = Target {
            name: "MyApp".into(),
            kind: "app".into(),
            ..t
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
        let e = claim(&mut st, "w1:p9", None).unwrap_err();
        assert_eq!(
            e.downcast_ref::<Coded>().unwrap().0,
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
            st.leases.held.iter().any(|l| l.id == got.id && l.run)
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
            let mut p = my_app(id, vec![], &held, false);
            p.state = St::Building;
            st.procs.push(p);
        }
        // Released during a-1's build: handed to it, though it doesn't take it (`adopt`) until its
        // run phase.
        drop(st.leases.release(held.id, 0));
        assert_eq!(
            st.leases.device_lease(&phone().udid).and_then(|l| l.process.clone()).as_deref(),
            Some("a-1")
        );
        let d: D = Arc::new(Daemon {
            st: Mutex::new(st),
            tx: broadcast::channel(16).0,
            dir: scratch(),
            logs: scratch(),
            built: 0,
            wake: tokio::sync::Notify::default(),
        });
        finish(&d, "a-1", None); // its build failed
        assert_eq!(
            d.lock()
                .leases
                .device_lease(&phone().udid)
                .and_then(|l| l.process.clone())
                .as_deref(),
            Some("b-1"),
            "back, to the next in line"
        );
        drop(stop_where(&d, |p| p.id == "b-1").await); // stopped mid-build
        assert!(d.lock().leases.device_lease(&phone().udid).is_none());
        // A lease gone by the run phase (its TTL ran out) fails the run instead of using the device
        // anyway.
        let mut locked = d.lock();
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
            let mut p = my_app(id, vec![], &held, false);
            p.state = St::Queued;
            st.procs.push(p);
        }
        let d: D = Arc::new(Daemon {
            st: Mutex::new(st),
            tx: broadcast::channel(16).0,
            dir: scratch(),
            logs: scratch(),
            built: 0,
            wake: tokio::sync::Notify::default(),
        });
        finish(&d, "a-1", None); // its build failed
        drop(stop_where(&d, |p| p.id == "b-1").await);
        assert!(d.lock().leases.queue.is_empty());
        drop(d.lock().leases.release(held.id, 0));
        assert!(d.lock().leases.device_lease(&phone().udid).is_none(), "no ghost process got it");
        drop(rxs);
    }

    #[test]
    fn restart_carries_the_device_and_another_holder_is_busy() {
        let mut ls = Leases::default();
        let id = ls.reserve();
        let l = ls.grant(Lease {
            id,
            holder: "w1:p1".into(),
            device: Some(phone()),
            run: true,
            ..Default::default()
        });
        let mut st = State {
            procs: vec![my_app("APP-1", vec![l.id], &l, true)],
            leases: ls,
            stopping: false,
            writing: HashSet::new(),
            pruned_at: 0,
            slots: Slots::default(),
        };
        let same = |p: &Proc| p.target == "MyApp";
        let code = |r: Result<Lease>| r.unwrap_err().downcast_ref::<Coded>().unwrap().0.clone();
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
        assert_eq!(st.procs[0].leases, [l.id], "a refused run takes nothing");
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
        assert_eq!(carried.id, l.id);
        assert!(carried.expires_at > TTL_MS, "the restart gets a fresh TTL");
        assert!(st.procs[0].leases.is_empty(), "stopping the old process leaves it alone");
        // A take-over: the device moves to the new holder with the target, under the same lease.
        st.procs[0].leases = vec![l.id];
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
            (l.id, "w1:p2", Some("codex"))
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
        };
        let same = |p: &Proc| p.target == "MyApp";
        let code = |r: Result<Lease>| r.unwrap_err().downcast_ref::<Coded>().unwrap().0.clone();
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

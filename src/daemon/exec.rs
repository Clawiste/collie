use super::history::{prune_soon, record};
use super::output::{Sink, emit, pump};
use super::slots::Slot;
use super::stop::{await_group, kill_group, started};
use super::{D, St, Stage, State, now_ms};
use crate::eco::{Level, Source};
use crate::logs::Record;
use std::collections::HashMap;
use std::os::unix::process::ExitStatusExt as _;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

/// Reads `child`'s output (`out` and `err`) into the log until it exits: its exit, the Xcode steps
/// its output counted, and whether collie is killing its group (stopped, or timed out).
async fn read_output(
    sink: Sink<'_>,
    child: &mut tokio::process::Child,
    out: Source,
    err: Source,
    watch: bool,
) -> (std::io::Result<ExitStatus>, Option<u64>, bool) {
    let Sink { d, id, log, .. } = sink;
    let (Some(mut stdout), Some(mut stderr)) = (child.stdout.take(), child.stderr.take()) else {
        return (Err(std::io::Error::other("its output isn't piped")), None, false);
    };
    let cut = tokio::sync::Notify::new();
    let (status, both, held) = {
        let pumps = async {
            tokio::join!(
                pump(sink, &mut stdout, out, watch, cut.notified()),
                pump(sink, &mut stderr, err, watch, cut.notified())
            )
        };
        tokio::pin!(pumps);
        let mut drained = None;
        let status = tokio::select! {
            status = child.wait() => status,
            both = &mut pumps => {
                drained = Some(both);
                child.wait().await
            }
        };
        // A pump ends at EOF, which never comes while a process it left running (outside its group,
        // or not killed with it) still holds the pipe; that would hold the slot and `writing` for
        // as long.
        let drained = match drained {
            Some(both) => Some(both),
            None => tokio::time::timeout(Duration::from_secs(5), &mut pumps).await.ok(),
        };
        let held = drained.is_none();
        let both = if let Some(both) = drained {
            both
        } else {
            cut.notify_waiters();
            pumps.await
        };
        (status, both, held)
    };
    let steps = both.0.into_iter().chain(both.1).find(|pr| pr.unit == "steps").map(|pr| pr.done);
    let killed = !d.lock().procs.iter().any(|p| p.id == id && p.ending != Some(St::TimedOut));
    if held && !killed {
        let line = "collie: stopped reading its output 5 s after it exited: a process it left \
                    running still holds it"
            .to_owned();
        emit(
            d,
            id,
            log,
            Record {
                ts: now_ms(),
                source: err,
                level: Level::Warn,
                line,
            },
        );
    }
    if held {
        // Drained, not closed: a closed pipe would kill the leftover with SIGPIPE on its next
        // write.
        drop(tokio::spawn(async move {
            let (mut a, mut b) = (tokio::io::sink(), tokio::io::sink());
            drop(tokio::join!(
                tokio::io::copy(&mut stdout, &mut a),
                tokio::io::copy(&mut stderr, &mut b)
            ));
        }));
    }
    (status, steps, killed)
}

/// Runs one phase: its exit, and the Xcode steps it counted (`progress`); None if it could not
/// spawn or the process was stopped meanwhile. A build phase, and every phase of an exec or test
/// run, first waits for a build slot.
pub(super) async fn exec(
    sink: Sink<'_>,
    cmd: std::process::Command,
    env: &HashMap<String, String>,
    port: Option<u16>,
    phase: St,
) -> Option<(ExitStatus, Option<u64>)> {
    let Sink { d, id, log, .. } = sink;
    // The adapter's env (DEVELOPER_DIR from .xcode-version) must beat the caller's, so it is
    // applied again last.
    let own: Vec<_> = cmd
        .get_envs()
        .filter_map(|(k, v)| Some((k.to_owned(), v?.to_owned())))
        .collect();
    let mut cmd = tokio::process::Command::from(cmd);
    // Line by line through the pipe unless the caller says otherwise. ponytail: C programs on stdio
    // still buffer a pipe; only a pty covers them (dropped for launches in cac2a18).
    _ = cmd
        .envs([("PYTHONUNBUFFERED", "1"), ("NSUnbufferedIO", "YES")])
        .envs(env)
        .envs(own)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    if let Some(p) = port {
        _ = cmd.env("PORT", p.to_string());
    }
    let (out, err) = if phase == St::Building {
        (Source::Build, Source::Build)
    } else {
        (Source::Stdout, Source::Stderr)
    };
    let kind = d.lock().procs.iter().find(|p| p.id == id).map(|p| p.kind.clone());
    // An app's or server's run phase holds none: it may run for hours, and its CPU isn't a build's.
    let slot = if phase == St::Building || matches!(kind.as_deref(), Some("exec" | "test")) {
        Some(Slot::take(d, id).await?)
    } else {
        None
    };
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(x) => {
            emit(
                d,
                id,
                log,
                Record {
                    ts: now_ms(),
                    source: err,
                    level: Level::Error,
                    line: format!("spawn failed: {x}"),
                },
            );
            return None;
        }
    };
    let pid = child.id();
    let watch = {
        let mut st = d.lock();
        let watch = match st.procs.iter_mut().find(|p| p.id == id) {
            Some(p) => {
                p.pid = pid;
                (p.state, p.output_at) = (phase, Some(now_ms()));
                if phase == St::Running {
                    let bare = p.simulator.is_none() && p.device.is_none();
                    p.stage = p.stage.max(if bare { Stage::Launched } else { Stage::Built });
                }
                // A test run launches no app of its own; its output mustn't pass for the launch
                // line either.
                Some(phase == St::Running && p.stage != Stage::Launched && p.t.kind != "test")
            }
            None => None,
        };
        if watch.is_some() {
            _ = st.writing.insert(id.to_owned());
        }
        watch
    };
    let Some(watch) = watch else {
        if let Some(pid) = pid {
            kill_group(pid).await;
        }
        return None;
    };
    d.changed();
    // After `p.pid` is set, so a stop meanwhile still finds the group to kill.
    // ponytail: a SIGKILL between spawn and this record orphans the group; record before spawn
    // (pre_exec) if that bites
    if let Some(p) = pid
        && let Ok(Some(at)) = tokio::task::spawn_blocking(move || started(p)).await
    {
        let mut st = d.lock();
        st.leases.groups.push((p, at));
        st.leases.save();
    }
    let (status, steps, killed) = read_output(sink, &mut child, out, err, watch).await;
    // Its group may outlive its leader while `stop_where` or `time_out` kills it: the slot stays
    // taken until it's gone. Waited for, not signalled: its pgid may be reused once it's empty.
    if killed
        && slot.is_some()
        && let Some(pid) = pid
    {
        _ = await_group(pid).await;
    }
    {
        let mut st = d.lock();
        if let Some(p) = st.procs.iter_mut().find(|p| p.id == id) {
            p.progress = None;
        }
        _ = st.writing.remove(id);
        st.leases.groups.retain(|(g, _)| Some(*g) != pid);
        st.leases.save();
    }
    d.changed();
    status.ok().map(|s| (s, steps))
}

pub(super) fn finish(d: &D, id: &str, status: Option<ExitStatus>) {
    {
        let mut st = d.lock();
        let State { procs, leases, .. } = &mut *st;
        // A run that ends while queued (its build failed) mustn't be handed the device later, nor
        // keep one handed to it during the build.
        leases.queue.retain(|w| w.process.as_deref() != Some(id));
        drop(leases.remove(|l| l.process.as_deref() == Some(id), now_ms()));
        let Some(p) = procs.iter_mut().find(|p| p.id == id) else {
            return;
        };
        (p.code, p.signal) = (status.and_then(|s| s.code()), status.and_then(|s| s.signal()));
        p.state = match p.ending {
            Some(ending) => ending,
            None if status.is_some_and(|s| s.success()) => St::Exited,
            None => St::Crashed,
        };
        (p.pid, p.ended_at, p.blocked) = (None, Some(now_ms()), false);
        // A simulator whose app never launched (failed build or launch, and every test run, which
        // never gets `launched`) stays leased to the ended process, so the holder's next run (of
        // any test target in the same dir, for a test) carries it; stop, pane close, TTL, release
        // or another holder's run still retire it. Not after a timeout: a hung run may have left
        // the device wedged, so the next run gets a fresh one.
        let kept: Vec<u64> = if p.simulator.is_some()
            && p.stage != Stage::Launched
            && p.ending != Some(St::TimedOut)
        {
            leases
                .held
                .iter()
                .filter(|l| l.simulator.is_some() && p.leases.contains(&l.id))
                .map(|l| l.id)
                .collect()
        } else {
            vec![]
        };
        let ids: Vec<u64> = std::mem::take(&mut p.leases)
            .into_iter()
            .filter(|lease_id| !kept.contains(lease_id))
            .collect();
        p.leases = kept;
        drop(leases.remove(|l| ids.contains(&l.id), now_ms()));
        record(&d.dir, p);
        drop(st);
    }
    d.changed();
    prune_soon(d);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builds::Slots;
    use crate::daemon::Daemon;
    use crate::daemon::leases::{Ask, Lease, Leases};
    use crate::daemon::stop::stop_where;
    use crate::daemon::testkit::*;
    use crate::eco::{self, Sim};
    use crate::logs::LogFile;
    use serde_json::{Value, json};
    use std::collections::HashSet;
    use std::path::Path;
    use std::sync::{Arc, Mutex};
    use tokio::sync::{broadcast, mpsc};
    use tokio::time::sleep;

    #[test]
    fn a_timed_out_run_retires_its_simulator_while_a_failed_test_run_keeps_it() {
        assert_eq!(json!(St::TimedOut), "timed-out");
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
        let (failed, hung) = (sim_lease("FAILED"), sim_lease("HUNG"));
        let test = |id: &str, l: &Lease, timed_out: bool| {
            let mut p = my_app(id, vec![l.id], l, false);
            (p.t.kind, p.ending) = ("test".into(), timed_out.then_some(St::TimedOut));
            assert!(!p.ended(), "being killed is not ended yet");
            p
        };
        let procs = vec![test("T-1", &failed, false), test("T-2", &hung, true)];
        let d: D = Arc::new(Daemon {
            st: Mutex::new(State {
                procs,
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
        finish(&d, "T-1", Some(ExitStatus::from_raw(65 << 8)));
        finish(&d, "T-2", Some(ExitStatus::from_raw(15)));
        assert_eq!(rx.try_recv().unwrap(), "HUNG");
        assert!(rx.try_recv().is_err(), "the failed run's device stays for the next run");
        let st = d.lock();
        let v = json!(st.procs[1]);
        assert_eq!(
            (&v["state"], &v["signal"], v["ended_at"].is_u64()),
            (&json!("timed-out"), &json!(15_i32), true),
            "finish keeps the state"
        );
        assert!(st.procs[1].ended() && st.procs[1].leases.is_empty());
        assert_eq!((st.procs[0].state, &st.procs[0].leases), (St::Crashed, &vec![failed.id]));
    }

    #[test]
    fn a_mirror_whose_twin_was_stopped_ends_stopped() {
        let mut mirror = my_app("APP-2", vec![], &Lease::default(), true);
        mirror.ending = Some(St::Stopped);
        let mut st = state(Leases::default());
        st.procs.push(mirror);
        let d: D = Arc::new(Daemon {
            st: Mutex::new(st),
            tx: broadcast::channel(16).0,
            dir: scratch(),
            logs: scratch(),
            built: 0,
            wake: tokio::sync::Notify::default(),
        });
        finish(&d, "APP-2", Some(ExitStatus::from_raw(15)));
        let locked = d.lock();
        assert!(locked.procs[0].ended() && locked.procs[0].state == St::Stopped);
        drop(locked);
    }

    #[test]
    fn a_failed_device_build_releases_the_device_to_the_waiter() {
        let mut ls = Leases::default();
        let id = ls.reserve();
        let l = ls.grant(Lease {
            id,
            holder: "w1:p1".into(),
            device: Some(phone()),
            run: true,
            ..Default::default()
        });
        let (_, mut rx) = ls.enqueue(
            Ask {
                holder: "w1:p2",
                device: Some(phone()),
                ..Default::default()
            },
            None,
            0,
        );
        let mut building = my_app("APP-1", vec![l.id], &l, false);
        building.state = St::Building;
        let d: D = Arc::new(Daemon {
            st: Mutex::new(State {
                procs: vec![building],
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
        assert_eq!(
            rx.try_recv().unwrap().holder,
            "w1:p2",
            "unlike a simulator, it doesn't stay with the ended process"
        );
    }

    #[tokio::test]
    async fn a_device_run_is_not_launched_at_spawn() {
        let mut ls = Leases::default();
        let id = ls.reserve();
        let l = ls.grant(Lease {
            id,
            holder: "w1:p1".into(),
            device: Some(phone()),
            run: true,
            ..Default::default()
        });
        let mut port_only = my_app("NODE-1", vec![], &l, false);
        port_only.device = None;
        let procs = vec![my_app("APP-1", vec![l.id], &l, false), port_only];
        let d: D = Arc::new(Daemon {
            st: Mutex::new(State {
                procs,
                leases: ls,
                stopping: false,
                writing: HashSet::new(),
                pruned_at: 0,
                slots: Slots::default(),
            }),
            tx: broadcast::channel(16).0,
            dir: scratch(),
            logs: scratch(),
            built: 0,
            wake: tokio::sync::Notify::default(),
        });
        let tmp = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/tmp");
        std::fs::create_dir_all(&tmp).unwrap();
        let log = Mutex::new(LogFile::open(&tmp.join("device-launched.log")).unwrap());
        let t0 = now_ms();
        for proc_id in ["APP-1", "NODE-1"] {
            _ = exec(
                Sink {
                    d: &d,
                    id: proc_id,
                    log: &log,
                    e: &eco::Xcode,
                },
                std::process::Command::new("true"),
                &HashMap::new(),
                None,
                St::Running,
            )
            .await;
        }
        let stages: Vec<Stage> = d.lock().procs.iter().map(|p| p.stage).collect();
        assert_eq!(stages, [Stage::Built, Stage::Launched]);
        assert!(
            d.lock().procs.iter().all(|p| p.output_at.is_some_and(|t| t >= t0)),
            "a silent phase's start counts as output"
        );
    }

    #[tokio::test]
    async fn a_lock_wait_blocks_until_newer_output_and_the_end_is_stamped() {
        let mut ls = Leases::default();
        let id = ls.reserve();
        let l = ls.grant(Lease {
            id,
            holder: "w1:p1".into(),
            run: true,
            ..Default::default()
        });
        let mut p = my_app("TASK-1", vec![], &l, false);
        p.device = None;
        let d: D = Arc::new(Daemon {
            st: Mutex::new(State {
                procs: vec![p],
                leases: ls,
                stopping: false,
                writing: HashSet::new(),
                pruned_at: 0,
                slots: Slots::default(),
            }),
            tx: broadcast::channel(64).0,
            dir: scratch(),
            logs: scratch(),
            built: 0,
            wake: tokio::sync::Notify::default(),
        });
        let tmp = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/tmp");
        std::fs::create_dir_all(&tmp).unwrap();
        let log = Mutex::new(LogFile::open(&tmp.join("lock-wait.log")).unwrap());
        let sh = |script: &str| {
            let mut c = std::process::Command::new("sh");
            _ = c.args(["-c", script]);
            c
        };
        let blocked = |daemon: &D| daemon.lock().procs[0].blocked;
        let lock = "echo '    Blocking waiting for file lock on build directory' >&2";
        _ = exec(
            Sink {
                d: &d,
                id: "TASK-1",
                log: &log,
                e: &eco::Task,
            },
            sh(lock),
            &HashMap::new(),
            None,
            St::Running,
        )
        .await;
        assert!(blocked(&d));
        _ = exec(
            Sink {
                d: &d,
                id: "TASK-1",
                log: &log,
                e: &eco::Task,
            },
            sh(&format!("{lock}; echo '   Compiling beta v0.1.0' >&2")),
            &HashMap::new(),
            None,
            St::Running,
        )
        .await;
        assert!(!blocked(&d), "a newer line clears it");
        _ = exec(
            Sink {
                d: &d,
                id: "TASK-1",
                log: &log,
                e: &eco::Task,
            },
            sh(lock),
            &HashMap::new(),
            None,
            St::Running,
        )
        .await;
        assert_eq!(d.lock().procs[0].ended_at, None);
        finish(&d, "TASK-1", Some(ExitStatus::from_raw(0)));
        let v = json!(d.lock().procs[0]);
        assert!(v["ended_at"].as_u64().is_some_and(|t| t <= now_ms()), "{v}");
        assert_eq!(
            (&v["blocked"], &v["state"], &v["code"], &v["signal"]),
            (&json!(false), &json!("exited"), &json!(0_i32), &Value::Null)
        );
        // Killed by SIGKILL (a raw wait status of 9): no exit code, the signal instead.
        finish(&d, "TASK-1", Some(ExitStatus::from_raw(9)));
        let killed = json!(d.lock().procs[0]);
        assert_eq!(
            (&killed["state"], &killed["code"], &killed["signal"]),
            (&json!("crashed"), &Value::Null, &json!(9_i32))
        );
    }

    #[tokio::test]
    async fn a_stopped_runs_slot_stays_taken_until_its_group_is_gone() {
        let mut pr = my_app("EXEC-1", vec![], &Lease::default(), false);
        (pr.kind, pr.device) = ("exec".into(), None);
        let mut st = state(Leases::default());
        st.procs.push(pr);
        let d: D = Arc::new(Daemon {
            st: Mutex::new(st),
            tx: broadcast::channel(64).0,
            dir: scratch(),
            logs: scratch(),
            built: 0,
            wake: tokio::sync::Notify::default(),
        });
        let log = Mutex::new(LogFile::open(&scratch().join("stopped.log")).unwrap());
        // Its leader dies on TERM; the rest of its group ignores it for 1 s, away from the pipes.
        let ready = scratch().join("ready");
        let mut cmd = std::process::Command::new("sh");
        _ = cmd.env("READY", &ready).args([
            "-c",
            "(trap '' TERM; touch \"$READY\"; sleep 1) >/dev/null 2>&1 & exec sleep 30",
        ]);
        let env = HashMap::new();
        let run = exec(
            Sink {
                d: &d,
                id: "EXEC-1",
                log: &log,
                e: &eco::Task,
            },
            cmd,
            &env,
            None,
            St::Running,
        );
        let stop = async {
            let pid = loop {
                let pid = d.lock().procs.first().and_then(|p| p.pid);
                if let Some(pid) = pid {
                    break pid;
                }
                sleep(Duration::from_millis(10)).await;
            };
            for _ in 0_i32..500_i32 {
                if ready.exists() {
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
            assert!(ready.exists(), "its subshell ignores TERM within 5 s");
            let check = async {
                let mut outlived = false;
                loop {
                    let held = d.lock().slots.running.iter().any(|r| r == "EXEC-1");
                    let alive = tokio::process::Command::new("kill")
                        .args(["-0", "--", &format!("-{pid}")])
                        .stderr(Stdio::null())
                        .status()
                        .await
                        .is_ok_and(|s| s.success());
                    assert!(held || !alive, "its slot was freed while its group still ran");
                    outlived |= alive && d.lock().procs.is_empty();
                    if !held {
                        return outlived;
                    }
                    sleep(Duration::from_millis(20)).await;
                }
            };
            tokio::join!(stop_where(&d, |p| p.id == "EXEC-1"), check).1
        };
        let (_, outlived) = tokio::join!(run, stop);
        assert!(outlived, "its group outlived the stop for a while");
    }
}

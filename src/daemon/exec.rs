use super::history::{prune_soon, record};
use super::output::{Sink, emit, pump};
use super::slots::Slot;
use super::stop::{await_group, kill_group, started};
use super::{Shared, St, Stage, State, now_ms};
use crate::eco::{Level, Source};
use crate::logs::Record;
use std::collections::HashMap;
use std::io;
use std::mem;
use std::os::unix::process::ExitStatusExt as _;
use std::process::{Command, ExitStatus, Stdio};
use std::time::Duration;
use tokio::io::copy;
use tokio::io::sink as discard;
use tokio::process::{Child, Command as AsyncCommand};
use tokio::sync::Notify;
use tokio::task;
use tokio::time;

/// Reads `child`'s output (`out` and `err`) into the log until it exits: its exit, the Xcode steps
/// its output counted, and whether collie is killing its group (stopped, or timed out).
async fn read_output(
    sink: Sink<'_>,
    child: &mut Child,
    out: Source,
    err: Source,
    watch: bool,
) -> (io::Result<ExitStatus>, Option<u64>, bool) {
    let Sink { daemon, id, log, .. } = sink;
    let (Some(mut stdout), Some(mut stderr)) = (child.stdout.take(), child.stderr.take()) else {
        return (Err(io::Error::other("its output isn't piped")), None, false);
    };
    let cut = Notify::new();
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
        let settled = match drained {
            Some(both) => Some(both),
            None => time::timeout(Duration::from_secs(5), &mut pumps).await.ok(),
        };
        let held = settled.is_none();
        let both = if let Some(both) = settled {
            both
        } else {
            cut.notify_waiters();
            pumps.await
        };
        (status, both, held)
    };
    let steps = both.0.into_iter().chain(both.1).find(|pr| pr.unit == "steps").map(|pr| pr.done);
    let killed = !daemon
        .lock()
        .procs
        .iter()
        .any(|proc| proc.id == id && proc.ending != Some(St::TimedOut));
    if held && !killed {
        let line = "collie: stopped reading its output 5 s after it exited: a process it left \
                    running still holds it"
            .to_owned();
        emit(
            daemon,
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
            let (mut out_sink, mut err_sink) = (discard(), discard());
            drop(tokio::join!(copy(&mut stdout, &mut out_sink), copy(&mut stderr, &mut err_sink)));
        }));
    }
    (status, steps, killed)
}

/// Records that process `id` spawned as `pid` in `phase` and that its log is being written: whether
/// its output is watched for the launch line. None when the process is gone.
fn mark_spawned(daemon: &Shared, id: &str, pid: Option<u32>, phase: St) -> Option<bool> {
    let mut st = daemon.lock();
    let watch = match st.procs.iter_mut().find(|proc| proc.id == id) {
        Some(proc) => {
            proc.pid = pid;
            (proc.state, proc.output_at) = (phase, Some(now_ms()));
            if phase == St::Running {
                let bare = proc.simulator.is_none() && proc.device.is_none();
                proc.stage = proc.stage.max(if bare { Stage::Launched } else { Stage::Built });
            }
            // A test run launches no app of its own; its output mustn't pass for the launch
            // line either.
            Some(phase == St::Running && proc.stage != Stage::Launched && proc.spec.kind != "test")
        }
        None => None,
    };
    if watch.is_some() {
        _ = st.writing.insert(id.to_owned());
    }
    watch
}

/// Runs one phase: its exit, and the Xcode steps it counted (`progress`); None if it could not
/// spawn or the process was stopped meanwhile. A build phase, and every phase of an exec or test
/// run, first waits for a build slot.
pub(super) async fn exec(
    sink: Sink<'_>,
    cmd: Command,
    env: &HashMap<String, String>,
    port: Option<u16>,
    phase: St,
) -> Option<(ExitStatus, Option<u64>)> {
    let Sink { daemon, id, log, .. } = sink;
    // The adapter's env (DEVELOPER_DIR from .xcode-version) must beat the caller's, so it is
    // applied again last.
    let own: Vec<_> = cmd
        .get_envs()
        .filter_map(|(key, value)| Some((key.to_owned(), value?.to_owned())))
        .collect();
    let mut command = AsyncCommand::from(cmd);
    // Line by line through the pipe unless the caller says otherwise. ponytail: C programs on stdio
    // still buffer a pipe; only a pty covers them (dropped for launches in cac2a18).
    _ = command
        .envs([("PYTHONUNBUFFERED", "1"), ("NSUnbufferedIO", "YES")])
        .envs(env)
        .envs(own)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    if let Some(port_num) = port {
        _ = command.env("PORT", port_num.to_string());
    }
    let (out, err) = if phase == St::Building {
        (Source::Build, Source::Build)
    } else {
        (Source::Stdout, Source::Stderr)
    };
    let kind = daemon
        .lock()
        .procs
        .iter()
        .find(|proc| proc.id == id)
        .map(|proc| proc.kind.clone());
    // An app's or server's run phase holds none: it may run for hours, and its CPU isn't a build's.
    let slot = if phase == St::Building || matches!(kind.as_deref(), Some("exec" | "test")) {
        Some(Slot::take(daemon, id).await?)
    } else {
        None
    };
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(x) => {
            emit(
                daemon,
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
    let Some(watcher) = mark_spawned(daemon, id, pid, phase) else {
        if let Some(group_pid) = pid {
            kill_group(group_pid).await;
        }
        return None;
    };
    daemon.changed();
    // After `proc.pid` is set, so a stop meanwhile still finds the group to kill.
    // ponytail: a SIGKILL between spawn and this record orphans the group; record before spawn
    // (pre_exec) if that bites
    if let Some(group_pid) = pid
        && let Ok(Some(at)) = task::spawn_blocking(move || started(group_pid)).await
    {
        let mut st = daemon.lock();
        st.leases.groups.push((group_pid, at));
        st.leases.save();
    }
    let (status, steps, killed) = read_output(sink, &mut child, out, err, watcher).await;
    // Its group may outlive its leader while `stop_where` or `time_out` kills it: the slot stays
    // taken until it's gone. Waited for, not signalled: its pgid may be reused once it's empty.
    if killed
        && slot.is_some()
        && let Some(group_pid) = pid
    {
        _ = await_group(group_pid).await;
    }
    {
        let mut st = daemon.lock();
        if let Some(proc) = st.procs.iter_mut().find(|proc| proc.id == id) {
            proc.progress = None;
        }
        _ = st.writing.remove(id);
        st.leases.groups.retain(|(group, _)| Some(*group) != pid);
        st.leases.save();
    }
    daemon.changed();
    status.ok().map(|exit| (exit, steps))
}

pub(super) fn finish(daemon: &Shared, id: &str, status: Option<ExitStatus>) {
    {
        let mut st = daemon.lock();
        let State { procs, leases, .. } = &mut *st;
        // A run that ends while queued (its build failed) mustn't be handed the device later, nor
        // keep one handed to it during the build.
        leases.queue.retain(|w| w.process.as_deref() != Some(id));
        drop(leases.remove(|lease| lease.process.as_deref() == Some(id), now_ms()));
        let Some(proc) = procs.iter_mut().find(|proc| proc.id == id) else {
            return;
        };
        (proc.code, proc.signal) =
            (status.and_then(|exit| exit.code()), status.and_then(|exit| exit.signal()));
        proc.state = match proc.ending {
            Some(ending) => ending,
            None if status.is_some_and(|exit| exit.success()) => St::Exited,
            None => St::Crashed,
        };
        (proc.pid, proc.ended_at, proc.blocked) = (None, Some(now_ms()), false);
        // A simulator whose app never launched (failed build or launch, and every test run, which
        // never gets `launched`) stays leased to the ended process, so the holder's next run (of
        // any test target in the same dir, for a test) carries it; stop, pane close, TTL, release
        // or another holder's run still retire it. Not after a timeout: a hung run may have left
        // the device wedged, so the next run gets a fresh one.
        let kept: Vec<u64> = if proc.simulator.is_some()
            && proc.stage != Stage::Launched
            && proc.ending != Some(St::TimedOut)
        {
            leases
                .held
                .iter()
                .filter(|lease| lease.simulator.is_some() && proc.leases.contains(&lease.id))
                .map(|lease| lease.id)
                .collect()
        } else {
            vec![]
        };
        let ids: Vec<u64> = mem::take(&mut proc.leases)
            .into_iter()
            .filter(|lease_id| !kept.contains(lease_id))
            .collect();
        proc.leases = kept;
        drop(leases.remove(|lease| ids.contains(&lease.id), now_ms()));
        record(&daemon.dir, proc);
        drop(st);
    }
    daemon.changed();
    prune_soon(daemon);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builds::Slots;
    use crate::daemon::Daemon;
    use crate::daemon::feed::Feed;
    use crate::daemon::leases::{Ask, Lease, Leases};
    use crate::daemon::stop::stop_where;
    use crate::daemon::testkit::*;
    use crate::eco::{self, Sim};
    use crate::logs::LogFile;
    use serde_json::{Value, json};
    use std::collections::HashSet;
    use std::fs;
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
        let test = |id: &str, lease: &Lease, timed_out: bool| {
            let mut proc = my_app(id, vec![lease.id], lease, false);
            (proc.spec.kind, proc.ending) = ("test".into(), timed_out.then_some(St::TimedOut));
            assert!(!proc.ended(), "being killed is not ended yet");
            proc
        };
        let procs = vec![test("T-1", &failed, false), test("T-2", &hung, true)];
        let daemon: Shared = Arc::new(Daemon {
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
            wake: Notify::default(),
            feed: Feed::default(),
        });
        finish(&daemon, "T-1", Some(ExitStatus::from_raw(65 << 8)));
        finish(&daemon, "T-2", Some(ExitStatus::from_raw(15)));
        assert_eq!(rx.try_recv().unwrap(), "HUNG");
        assert!(rx.try_recv().is_err(), "the failed run's device stays for the next run");
        let st = daemon.lock();
        let proc_json = json!(st.procs[1]);
        assert_eq!(
            (&proc_json["state"], &proc_json["signal"], proc_json["ended_at"].is_u64()),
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
        let daemon: Shared = Arc::new(Daemon {
            st: Mutex::new(st),
            tx: broadcast::channel(16).0,
            dir: scratch(),
            logs: scratch(),
            built: 0,
            wake: Notify::default(),
            feed: Feed::default(),
        });
        finish(&daemon, "APP-2", Some(ExitStatus::from_raw(15)));
        let locked = daemon.lock();
        assert!(locked.procs[0].ended() && locked.procs[0].state == St::Stopped);
        drop(locked);
    }

    #[test]
    fn a_failed_device_build_releases_the_device_to_the_waiter() {
        let mut ls = Leases::default();
        let id = ls.reserve();
        let lease = ls.grant(Lease {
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
        let mut building = my_app("APP-1", vec![lease.id], &lease, false);
        building.state = St::Building;
        let daemon: Shared = Arc::new(Daemon {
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
            wake: Notify::default(),
            feed: Feed::default(),
        });
        finish(&daemon, "APP-1", Some(ExitStatus::from_raw(1 << 8)));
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
        let lease = ls.grant(Lease {
            id,
            holder: "w1:p1".into(),
            device: Some(phone()),
            run: true,
            ..Default::default()
        });
        let mut port_only = my_app("NODE-1", vec![], &lease, false);
        port_only.device = None;
        let procs = vec![my_app("APP-1", vec![lease.id], &lease, false), port_only];
        let daemon: Shared = Arc::new(Daemon {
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
            wake: Notify::default(),
            feed: Feed::default(),
        });
        let tmp = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/tmp");
        fs::create_dir_all(&tmp).unwrap();
        let log = Mutex::new(LogFile::open(&tmp.join("device-launched.log")).unwrap());
        let t0 = now_ms();
        for proc_id in ["APP-1", "NODE-1"] {
            _ = exec(
                Sink {
                    daemon: &daemon,
                    id: proc_id,
                    log: &log,
                    ecosystem: &eco::Xcode,
                },
                Command::new("true"),
                &HashMap::new(),
                None,
                St::Running,
            )
            .await;
        }
        let stages: Vec<Stage> = daemon.lock().procs.iter().map(|proc| proc.stage).collect();
        assert_eq!(stages, [Stage::Built, Stage::Launched]);
        assert!(
            daemon.lock().procs.iter().all(|proc| proc.output_at.is_some_and(|at| at >= t0)),
            "a silent phase's start counts as output"
        );
    }

    #[tokio::test]
    async fn a_lock_wait_blocks_until_newer_output_and_the_end_is_stamped() {
        let mut ls = Leases::default();
        let id = ls.reserve();
        let lease = ls.grant(Lease {
            id,
            holder: "w1:p1".into(),
            run: true,
            ..Default::default()
        });
        let mut proc = my_app("TASK-1", vec![], &lease, false);
        proc.device = None;
        let daemon: Shared = Arc::new(Daemon {
            st: Mutex::new(State {
                procs: vec![proc],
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
            wake: Notify::default(),
            feed: Feed::default(),
        });
        let tmp = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/tmp");
        fs::create_dir_all(&tmp).unwrap();
        let log = Mutex::new(LogFile::open(&tmp.join("lock-wait.log")).unwrap());
        let sh = |script: &str| {
            let mut cmd = Command::new("sh");
            _ = cmd.args(["-c", script]);
            cmd
        };
        let blocked = |shared: &Shared| shared.lock().procs[0].blocked;
        let lock = "echo '    Blocking waiting for file lock on build directory' >&2";
        _ = exec(
            Sink {
                daemon: &daemon,
                id: "TASK-1",
                log: &log,
                ecosystem: &eco::Task,
            },
            sh(lock),
            &HashMap::new(),
            None,
            St::Running,
        )
        .await;
        assert!(blocked(&daemon));
        _ = exec(
            Sink {
                daemon: &daemon,
                id: "TASK-1",
                log: &log,
                ecosystem: &eco::Task,
            },
            sh(&format!("{lock}; echo '   Compiling beta v0.1.0' >&2")),
            &HashMap::new(),
            None,
            St::Running,
        )
        .await;
        assert!(!blocked(&daemon), "a newer line clears it");
        _ = exec(
            Sink {
                daemon: &daemon,
                id: "TASK-1",
                log: &log,
                ecosystem: &eco::Task,
            },
            sh(lock),
            &HashMap::new(),
            None,
            St::Running,
        )
        .await;
        assert_eq!(daemon.lock().procs[0].ended_at, None);
        finish(&daemon, "TASK-1", Some(ExitStatus::from_raw(0)));
        let proc_json = json!(daemon.lock().procs[0]);
        assert!(proc_json["ended_at"].as_u64().is_some_and(|at| at <= now_ms()), "{proc_json}");
        assert_eq!(
            (
                &proc_json["blocked"],
                &proc_json["state"],
                &proc_json["code"],
                &proc_json["signal"]
            ),
            (&json!(false), &json!("exited"), &json!(0_i32), &Value::Null)
        );
        // Killed by SIGKILL (a raw wait status of 9): no exit code, the signal instead.
        finish(&daemon, "TASK-1", Some(ExitStatus::from_raw(9)));
        let killed = json!(daemon.lock().procs[0]);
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
        let daemon: Shared = Arc::new(Daemon {
            st: Mutex::new(st),
            tx: broadcast::channel(64).0,
            dir: scratch(),
            logs: scratch(),
            built: 0,
            wake: Notify::default(),
            feed: Feed::default(),
        });
        let log = Mutex::new(LogFile::open(&scratch().join("stopped.log")).unwrap());
        // Its leader dies on TERM; the rest of its group ignores it for 1 s, away from the pipes.
        let ready = scratch().join("ready");
        let mut cmd = Command::new("sh");
        _ = cmd.env("READY", &ready).args([
            "-c",
            "(trap '' TERM; touch \"$READY\"; sleep 1) >/dev/null 2>&1 & exec sleep 30",
        ]);
        let env = HashMap::new();
        let run = exec(
            Sink {
                daemon: &daemon,
                id: "EXEC-1",
                log: &log,
                ecosystem: &eco::Task,
            },
            cmd,
            &env,
            None,
            St::Running,
        );
        let stop = async {
            let pid = loop {
                let pid = daemon.lock().procs.first().and_then(|proc| proc.pid);
                if let Some(found) = pid {
                    break found;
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
                    let held = daemon.lock().slots.running.iter().any(|id| id == "EXEC-1");
                    let alive = AsyncCommand::new("kill")
                        .args(["-0", "--", &format!("-{pid}")])
                        .stderr(Stdio::null())
                        .status()
                        .await
                        .is_ok_and(|exit| exit.success());
                    assert!(held || !alive, "its slot was freed while its group still ran");
                    outlived |= alive && daemon.lock().procs.is_empty();
                    if !held {
                        return outlived;
                    }
                    sleep(Duration::from_millis(20)).await;
                }
            };
            tokio::join!(stop_where(&daemon, |proc| proc.id == "EXEC-1"), check).1
        };
        let (_, outlived) = tokio::join!(run, stop);
        assert!(outlived, "its group outlived the stop for a while");
    }
}

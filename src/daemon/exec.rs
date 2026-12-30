#[cfg(target_os = "macos")]
use super::handover::{F_SETFD, FD_CLOEXEC, fcntl};
use super::handover::{Frozen, Pipe};
use super::history::{prune_soon, record};
use super::output::{Cut, Sink, Stream, emit, emit_line, pump};
use super::slots::Slot;
use super::stop::{await_group, kill_group, started};
use super::update::{closed, drain};
use super::{Proc, Shared, St, Stage, State, now_ms};
use crate::eco::{Level, Source};
use crate::logs::Record;
use std::collections::HashMap;
#[cfg(target_os = "macos")]
use std::ffi::c_void;
use std::future;
use std::io;
use std::mem;
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::process::{Command, ExitStatus, Stdio};
#[cfg(target_os = "macos")]
use std::ptr;
use std::time::Duration;
use tokio::net::unix::pipe::Receiver;
use tokio::signal::unix;
use tokio::signal::unix::{Signal, SignalKind};
use tokio::sync::watch;
use tokio::task;
use tokio::time;

// From libc, which std has no stable wrapper for.
unsafe extern "C" {
    fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
    #[cfg(target_os = "macos")]
    fn proc_pidinfo(pid: i32, flavor: i32, arg: u64, buffer: *mut c_void, size: i32) -> i32;
}

/// Keeps `cmd`'s child from inheriting more than its stdin, stdout and stderr. macOS can't open a
/// socket or pipe and mark it close-on-exec in one call, so a child started in between would keep
/// it: a client waiting for the daemon to close its connection would wait for that child.
#[cfg(target_os = "macos")]
pub(crate) fn inherit_stdio_only(cmd: &mut Command) -> &mut Command {
    use std::process;

    let mark = || {
        const PROC_PIDLISTFDS: i32 = 1;
        const ENTRY: i32 = 8;
        // SAFETY: without a buffer it writes nothing, and returns the size of one that has room
        // for the whole descriptor table, so no open descriptor is past it.
        let size = unsafe {
            proc_pidinfo(process::id().cast_signed(), PROC_PIDLISTFDS, 0, ptr::null_mut(), 0)
        };
        for fd in 3_i32..size.div_euclid(ENTRY) {
            // SAFETY: it sets a flag in the child's own table. Closing would take the pipe that
            // std reports a failed exec over.
            _ = unsafe { fcntl(fd, F_SETFD, FD_CLOEXEC) };
        }
        Ok(())
    };
    // SAFETY: the hook allocates and locks nothing: getpid and fcntl are async-signal-safe, and
    // proc_pidinfo, which POSIX doesn't know, only wraps a system call.
    unsafe { cmd.pre_exec(mark) }
}

#[cfg(not(target_os = "macos"))]
pub(crate) const fn inherit_stdio_only(cmd: &mut Command) -> &mut Command {
    cmd
}

struct Spawned {
    pid: u32,
    stdout: Stream,
    stderr: Stream,
    exits: Signal,
}

fn spawn(mut cmd: Command) -> io::Result<Spawned> {
    // What else can fail comes before the spawn: a child that nobody waits for stays a zombie.
    let exits = unix::signal(SignalKind::child())?;
    let (out_read, out_write) = io::pipe()?;
    let (err_read, err_write) = io::pipe()?;
    let stdout = Stream::new(Receiver::from_owned_fd(out_read.into())?, vec![]);
    let stderr = Stream::new(Receiver::from_owned_fd(err_read.into())?, vec![]);
    let pid = inherit_stdio_only(&mut cmd).stdout(out_write).stderr(err_write).spawn()?.id();
    Ok(Spawned { pid, stdout, stderr, exits })
}

fn waited(pid: u32, options: i32) -> io::Result<Option<ExitStatus>> {
    let mut status = 0_i32;
    // SAFETY: `status` is valid for the write, the only memory the call touches.
    match unsafe { waitpid(pid.cast_signed(), &raw mut status, options) } {
        0_i32 => Ok(None),
        -1_i32 => Err(io::Error::last_os_error()),
        _ => Ok(Some(ExitStatus::from_raw(status))),
    }
}

async fn exited(pid: u32, mut exits: Signal) -> io::Result<ExitStatus> {
    const WNOHANG: i32 = 1;
    loop {
        if let Some(status) = waited(pid, WNOHANG)? {
            return Ok(status);
        }
        _ = exits.recv().await;
    }
}

/// Reads `child`'s output (`out` and `err`) into the log until it exits: its exit, the Xcode steps
/// its output counted, and whether collie is killing its group (stopped, or timed out). Never
/// returns once an update takes the child over; an error when the update can't, with the child
/// still running.
async fn read_output(
    sink: Sink<'_>,
    child: Spawned,
    out: Source,
    err: Source,
    watch: bool,
) -> io::Result<(Option<ExitStatus>, Option<u64>, bool)> {
    let Sink { daemon, id, log, .. } = sink;
    let Spawned { pid, mut stdout, mut stderr, exits } = child;
    let (cut, cuts) = watch::channel(None);
    let told = async |mut how: watch::Receiver<Option<Cut>>| {
        how.wait_for(Option::is_some)
            .await
            .ok()
            .and_then(|cut_how| *cut_how)
            .unwrap_or(Cut::Log)
    };
    let (exit, both, held) = {
        let pumps = async {
            tokio::join!(
                pump(sink, stdout.input(), out, watch, told(cuts.clone())),
                pump(sink, stderr.input(), err, watch, told(cuts.clone()))
            )
        };
        let (exit, handover) = (exited(pid, exits), closed(daemon));
        tokio::pin!(pumps, exit, handover);
        let mut drained = None;
        let status = loop {
            tokio::select! {
                biased;
                status = &mut exit => break Some(status),
                () = &mut handover => break None,
                both = &mut pumps, if drained.is_none() => drained = Some(both),
            }
        };
        // A pump ends at EOF, which never comes while a process it left running (outside its group,
        // or not killed with it) still holds the pipe; that would hold the slot and `writing` for
        // as long.
        let settled = match drained {
            Some(both) => Some(both),
            None if status.is_none() => None,
            None => time::timeout(Duration::from_secs(5), &mut pumps).await.ok(),
        };
        let held = settled.is_none();
        let both = if let Some(both) = settled {
            both
        } else {
            _ = cut.send_replace(Some(if status.is_some() { Cut::Log } else { Cut::Keep }));
            pumps.await
        };
        (status, both, held)
    };
    let ((out_steps, out_unread), (err_steps, err_unread)) = both;
    let Some(status) = exit else {
        let fds = (stdout.pipe.into_nonblocking_fd(), stderr.pipe.into_nonblocking_fd());
        return match fds {
            (Ok(out_fd), Ok(err_fd)) => {
                let frozen = Frozen {
                    pid,
                    stdout: Pipe::of(out_fd, out_unread, stdout.unread),
                    stderr: Pipe::of(err_fd, err_unread, stderr.unread),
                };
                daemon.lock().swap.freeze(id, frozen);
                future::pending().await
            }
            (Err(why), _) | (_, Err(why)) => Err(why),
        };
    };
    let steps = out_steps
        .into_iter()
        .chain(err_steps)
        .find(|pr| pr.unit == "steps")
        .map(|pr| pr.done);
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
        drain(daemon, stdout.pipe);
        drain(daemon, stderr.pipe);
    }
    Ok((status.ok(), steps, killed))
}

/// Whether `proc`'s output is watched for the launch line. A test run launches no app of its own;
/// its output mustn't pass for one.
fn awaits_launch(proc: &Proc) -> bool {
    proc.state == St::Running && proc.stage != Stage::Launched && proc.spec.kind != "test"
}

/// Records that process `id` spawned as `pid` in `phase` and that its log is being written: whether
/// its output is watched for the launch line. None when the process is gone.
fn mark_spawned(daemon: &Shared, id: &str, pid: u32, phase: St) -> Option<bool> {
    let mut st = daemon.lock();
    let watch = match st.procs.iter_mut().find(|proc| proc.id == id) {
        Some(proc) => {
            proc.pid = Some(pid);
            (proc.state, proc.output_at) = (phase, Some(now_ms()));
            if phase == St::Running {
                let bare = proc.simulator.is_none() && proc.device.is_none();
                proc.stage = proc.stage.max(if bare { Stage::Launched } else { Stage::Built });
            }
            Some(awaits_launch(proc))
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
    mut cmd: Command,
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
    // Line by line through the pipe unless the caller says otherwise. ponytail: C programs on stdio
    // still buffer a pipe; only a pty covers them (dropped for launches in cac2a18).
    _ = cmd
        .envs([("PYTHONUNBUFFERED", "1"), ("NSUnbufferedIO", "YES")])
        .envs(env)
        .envs(own)
        .stdin(Stdio::null())
        .process_group(0);
    if let Some(port_num) = port {
        _ = cmd.env("PORT", port_num.to_string());
    }
    _ = cmd.env("COLLIE_RUN", id);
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
    let child = match spawn(cmd) {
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
    let pid = child.pid;
    let Some(watcher) = mark_spawned(daemon, id, pid, phase) else {
        kill_group(pid).await;
        // Not awaited: a process stuck in the kernel outlives the KILL, and would hold the slot.
        drop(tokio::spawn(exited(pid, child.exits)));
        return None;
    };
    daemon.changed();
    // After `proc.pid` is set, so a stop meanwhile still finds the group to kill.
    // ponytail: a SIGKILL between spawn and this record orphans the group; record before spawn
    // (pre_exec) if that bites
    if let Ok(Some(at)) = task::spawn_blocking(move || started(pid)).await {
        let mut st = daemon.lock();
        st.leases.groups.push((pid, at));
        st.leases.save();
    }
    read_out(sink, pid, Ok(child), (out, err), watcher, slot).await
}

pub(super) async fn resume(sink: Sink<'_>, frozen: Frozen) -> Option<(ExitStatus, Option<u64>)> {
    let (Sink { daemon, id, .. }, pid) = (sink, frozen.pid);
    let opened = (frozen.stdout.open(), frozen.stderr.open(), unix::signal(SignalKind::child()));
    let child = match opened {
        (Ok(stdout), Ok(stderr), Ok(exits)) => Ok(Spawned { pid, stdout, stderr, exits }),
        (Err(why), _, _) | (_, Err(why), _) | (_, _, Err(why)) => Err(why),
    };
    let watcher = daemon.lock().procs.iter().any(|proc| proc.id == id && awaits_launch(proc));
    read_out(sink, pid, child, (Source::Stdout, Source::Stderr), watcher, None).await
}

/// Reads the output of `child`, process `pid`, until it exits. One that can't be read is killed: it
/// would hang once its pipe is full.
async fn read_out(
    sink: Sink<'_>,
    pid: u32,
    child: io::Result<Spawned>,
    (out, err): (Source, Source),
    watcher: bool,
    slot: Option<Slot>,
) -> Option<(ExitStatus, Option<u64>)> {
    let Sink { daemon, id, log, .. } = sink;
    let read = match child {
        Ok(spawned) => read_output(sink, spawned, out, err, watcher).await,
        Err(why) => Err(why),
    };
    let (status, steps, killed) = match read {
        Ok(ended) => ended,
        Err(why) => {
            let line = format!("collie: stopped it: its output can't be read any more: {why}");
            emit_line(daemon, id, log, Level::Error, line);
            drop(task::spawn_blocking(move || waited(pid, 0_i32)));
            kill_group(pid).await;
            (None, None, false)
        }
    };
    // Its group may outlive its leader while `stop_where` or `time_out` kills it: the slot stays
    // taken until it's gone. Waited for, not signalled: its pgid may be reused once it's empty.
    if killed && slot.is_some() {
        _ = await_group(pid).await;
    }
    {
        let mut st = daemon.lock();
        if let Some(proc) = st.procs.iter_mut().find(|proc| proc.id == id) {
            proc.progress = None;
        }
        _ = st.writing.remove(id);
        st.leases.groups.retain(|(group, _)| *group != pid);
        st.leases.save();
    }
    daemon.changed();
    status.map(|exit| (exit, steps))
}

pub(super) fn finish(daemon: &Shared, id: &str, status: Option<ExitStatus>) {
    {
        let mut st = daemon.lock();
        st.swap.end(id);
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
    use crate::daemon::update::Swap;
    use crate::eco::{self, Sim};
    use crate::logs::{self, LogFile};
    use serde_json::{Value, json};
    use std::collections::HashSet;
    use std::fs;
    use std::path::Path;
    use std::process;
    use std::sync::{Arc, Mutex};
    use tokio::process::Command as AsyncCommand;
    use tokio::sync::{Notify, broadcast, mpsc};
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
                swap: Swap::default(),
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
                swap: Swap::default(),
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
                swap: Swap::default(),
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

    async fn run_phase(known: bool, cmd: Command) -> (Option<ExitStatus>, Vec<String>) {
        let mut st = state(Leases::default());
        if known {
            st.procs.push(my_app("APP-1", vec![], &Lease::default(), false));
        }
        let daemon: Shared = Arc::new(Daemon {
            st: Mutex::new(st),
            tx: broadcast::channel(64).0,
            dir: scratch(),
            logs: scratch(),
            built: 0,
            wake: Notify::default(),
            feed: Feed::default(),
        });
        let path = scratch().join("phase.log");
        let log = Mutex::new(LogFile::open(&path).unwrap());
        let sink = Sink {
            daemon: &daemon,
            id: "APP-1",
            log: &log,
            ecosystem: &eco::Task,
        };
        let ran = exec(sink, cmd, &HashMap::new(), None, St::Running).await;
        assert!(daemon.lock().writing.is_empty(), "nothing writes its log any more");
        let (recs, _) = logs::tail(&path, 10, &logs::Filter::default()).unwrap();
        (ran.map(|(exit, _)| exit), recs.into_iter().map(|record| record.line).collect())
    }

    #[tokio::test]
    async fn processes_that_end_at_once_each_get_their_own_exit() {
        let script = |text: &str| {
            let mut cmd = Command::new("sh");
            _ = cmd.args(["-c", text]).stdin(Stdio::null());
            cmd
        };
        let runs: Vec<_> = (0_i32..40_i32)
            .map(|code| {
                let ours = spawn(script(&format!("exit {code}"))).unwrap();
                let killed = spawn(script("kill -KILL $$")).unwrap();
                let theirs = AsyncCommand::from(script(&format!("exit {code}"))).spawn();
                tokio::spawn(async move {
                    let ends = tokio::join!(
                        exited(ours.pid, ours.exits),
                        exited(killed.pid, killed.exits),
                        async { theirs.unwrap().wait().await }
                    );
                    (code, ends)
                })
            })
            .collect();
        for run in runs {
            let (code, (ours, killed, theirs)) =
                time::timeout(Duration::from_secs(20), run).await.unwrap().unwrap();
            assert_eq!(ours.unwrap().code(), Some(code));
            let signalled = killed.unwrap();
            assert_eq!((signalled.code(), signalled.signal()), (None, Some(9_i32)));
            assert_eq!(theirs.unwrap().code(), Some(code), "a child tokio reaps, beside them");
        }
    }

    #[tokio::test]
    async fn a_process_that_ended_before_anyone_listened_gets_its_exit() {
        let mut cmd = Command::new("sh");
        _ = cmd.args(["-c", "exit 7"]);
        let pid = spawn(cmd).unwrap().pid;
        let deadline = time::Instant::now() + Duration::from_secs(20);
        let status = loop {
            let exits = unix::signal(SignalKind::child()).unwrap();
            // Asked once only: the exit of another test's child would end a longer wait.
            if let Ok(status) = time::timeout(Duration::ZERO, exited(pid, exits)).await {
                break status.unwrap();
            }
            assert!(time::Instant::now() < deadline, "its exit is never seen");
            sleep(Duration::from_millis(10)).await;
        };
        assert_eq!(status.code(), Some(7_i32));
    }

    #[tokio::test]
    async fn a_phase_that_cannot_spawn_says_why_in_its_log() {
        let (exit, lines) = run_phase(true, Command::new("/no/such/program")).await;
        assert_eq!(exit, None);
        assert_eq!(lines, ["spawn failed: No such file or directory (os error 2)"]);
    }

    #[tokio::test]
    async fn a_leftover_that_holds_the_output_is_cut_off_after_5_s_and_lives_on() {
        let survived = scratch().join("survived");
        let mut cmd = Command::new("sh");
        _ = cmd.env("SURVIVED", &survived).args([
            "-c",
            "(sleep 15; echo late; echo later; touch \"$SURVIVED\") & echo first; exit 3",
        ]);
        let t0 = time::Instant::now();
        let (exit, lines) = run_phase(true, cmd).await;
        assert!(t0.elapsed() >= Duration::from_secs(5), "it waits 5 s for the rest");
        assert_eq!(exit.and_then(|status| status.code()), Some(3_i32));
        assert_eq!(lines.first().map(String::as_str), Some("first"));
        assert!(
            lines
                .last()
                .is_some_and(|line| line.starts_with("collie: stopped reading its output")),
            "{lines:?}"
        );
        while !survived.exists() {
            assert!(t0.elapsed() < Duration::from_secs(60), "its writes killed the leftover");
            sleep(Duration::from_millis(100)).await;
        }
    }

    #[tokio::test]
    async fn a_process_gone_before_its_spawn_is_recorded_is_killed_and_reaped() {
        let zombies = || {
            let out = Command::new("ps").args(["-axo", "pid=,ppid=,stat="]).output().unwrap();
            let table = String::from_utf8(out.stdout).unwrap();
            let mut found = HashSet::new();
            for line in table.lines() {
                let fields: Vec<&str> = line.split_whitespace().collect();
                if fields[1] == process::id().to_string() && fields[2].starts_with('Z') {
                    _ = found.insert(fields[0].to_owned());
                }
            }
            found
        };
        let duration = format!("60.{}", process::id());
        let alive = || {
            let out = Command::new("ps").args(["-axo", "args="]).output().unwrap();
            let table = String::from_utf8_lossy(&out.stdout).into_owned();
            table.lines().any(|line| line.trim() == format!("sleep {duration}"))
        };
        let mut cmd = Command::new("sleep");
        _ = cmd.arg(&duration);
        let t0 = time::Instant::now();
        let (exit, _) = run_phase(false, cmd).await;
        assert_eq!(exit, None);
        assert!(t0.elapsed() < Duration::from_secs(25), "killed, not waited for");
        while alive() {
            assert!(t0.elapsed() < Duration::from_secs(45), "never killed");
            sleep(Duration::from_millis(100)).await;
        }
        let mut left = zombies();
        while !left.is_empty() {
            assert!(t0.elapsed() < Duration::from_secs(45), "never reaped: {left:?}");
            sleep(Duration::from_millis(100)).await;
            left = &left & &zombies();
        }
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

use super::desktop::{address_path, watch_desktop};
use super::dibs::expire_leases;
use super::feed::Feed;
use super::handover::{Handover, own, raw};
use super::herdr::watch_herdr;
use super::history::prune_soon;
use super::leases::Leases;
use super::methods::conn;
use super::remote_watch::{end_forward, watch_remote};
use super::services::{orphans, remove_containers};
use super::sim_devices::{drain_retirements, retire_sims};
use super::sim_templates::template_udids;
use super::slots::{seat_build_dibs, watch_builds};
use super::stop::{kill_group, started, stop_where, survivors};
use super::update::{Doing, Swap, Working};
use super::update_swap::{Swapping, hand_over};
use super::{Daemon, Shared, State, build_time, logs_dir, now_ms, socket_path, stamp, state_dir};
use crate::builds::{self, Slots};
use crate::eco;
use anyhow::{Result, bail};
use std::env;
use std::fs;
use std::fs::File;
use std::io;
use std::io::Write as _;
use std::mem;
use std::os::fd::AsRawFd as _;
use std::os::unix::net::{UnixListener as StdListener, UnixStream};
use std::os::unix::process::CommandExt as _;
use std::panic;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use tokio::net::UnixListener;
use tokio::process::Command as AsyncCommand;
use tokio::runtime::{Builder, Runtime};
use tokio::signal::unix;
use tokio::signal::unix::SignalKind;
use tokio::sync::Notify;
use tokio::sync::{broadcast, mpsc, watch};
use tokio::{task, time};

// From libc, which std has no stable wrapper for (`CommandExt::setsid` is unstable).
unsafe extern "C" {
    fn setsid() -> i32;
    #[cfg(target_os = "macos")]
    fn setpriority(which: i32, who: u32, prio: i32) -> i32;
}

/// Moves `pid` to macOS background priority (slower CPU and I/O, yielding to everything else), or
/// back out of it.
#[cfg(target_os = "macos")]
pub(super) fn background(pid: u32, on: bool) {
    // <sys/resource.h>: PRIO_DARWIN_PROCESS, PRIO_DARWIN_BG. Unlike a raised nice, an unprivileged
    // user can undo it.
    // SAFETY: a plain syscall on a pid; a gone or foreign pid only fails it.
    unsafe {
        _ = setpriority(4, pid, if on { 0x1000 } else { 0 });
    }
}

// ponytail: no slowdown on Linux, where an unprivileged user can raise a nice value but never lower
// it back.
#[cfg(not(target_os = "macos"))]
pub(super) const fn background(_: u32, _: bool) {}

/// What ties a git command to one repo (`git rev-parse --local-env-vars`); git sets some of them
/// for its hooks.
pub(super) const GIT_REPO_VARS: [&str; 15] = [
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_CONFIG",
    "GIT_CONFIG_COUNT",
    "GIT_CONFIG_PARAMETERS",
    "GIT_DIR",
    "GIT_GRAFT_FILE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_OBJECT_DIRECTORY",
    "GIT_PREFIX",
    "GIT_REPLACE_REF_BASE",
    "GIT_SHALLOW_FILE",
    "GIT_WORK_TREE",
];

/// Blocks until no daemon holds `daemon.lock`, up to 20 s: a stopped daemon answers first, then
/// drains (simulators, containers) before it exits, and a command starting one meanwhile would lose
/// the lock to it and fail.
pub(crate) fn wait_gone() {
    let Ok(lock) = File::open(state_dir().join("daemon.lock")) else {
        return;
    };
    for _ in 0_i32..200_i32 {
        if lock.try_lock().is_ok() {
            return;
        }
        thread::sleep(Duration::from_millis(100));
    }
}

/// Starts the daemon unless one is running; without `foreground`, detaches and returns once it
/// accepts connections.
pub(crate) fn start(foreground: bool) -> Result<()> {
    let sock = socket_path();
    if UnixStream::connect(&sock).is_ok() {
        return Ok(());
    }
    let dir = state_dir();
    fs::create_dir_all(&dir)?;
    fs::create_dir_all(logs_dir())?;
    if !foreground {
        let log = File::options().create(true).append(true).open(dir.join("daemon.log"))?;
        let mut cmd = Command::new(env::current_exe()?);
        _ = cmd
            .args(["daemon", "--foreground"])
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log);
        // Started from a git hook, it would ask git about the hook's repo, not the one a run is in.
        for var in GIT_REPO_VARS {
            _ = cmd.env_remove(var);
        }
        // Its own session: closing a herdr pane sends SIGHUP, SIGTERM, then SIGKILL to the pane's
        // whole session, which would end the daemon (and every process it runs) that a command in
        // that pane happened to start.
        let new_session = || {
            // SAFETY: setsid takes no arguments; it reports failure as -1 with errno.
            if unsafe { setsid() } == -1_i32 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        };
        // SAFETY: the hook only calls setsid, which is async-signal-safe, as pre_exec requires.
        unsafe {
            _ = cmd.pre_exec(new_session);
        }
        drop(cmd.spawn()?);
        for _ in 0_i32..50_i32 {
            if UnixStream::connect(&sock).is_ok() {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(100));
        }
        bail!("daemon did not start; see {}", dir.join("daemon.log").display());
    }
    // Two clients can race to start a daemon; the lock makes the loser exit instead of unlinking
    // the winner's socket.
    let lock = File::create(dir.join("daemon.lock"))?;
    if lock.try_lock().is_err() {
        return Ok(());
    }
    drop(fs::remove_file(&sock));
    // A daemon killed during an update leaves it.
    drop(fs::remove_file(dir.join("handover.json")));
    serve_on(&dir, &sock, lock, None)
}

pub(crate) fn resume(file: &Path) -> Result<()> {
    let handover = Handover::take(file)?;
    // SAFETY: the daemon that wrote it made it with `raw`, and only this takes it.
    let lock = File::from(unsafe { own(handover.lock) });
    serve_on(&state_dir(), &socket_path(), lock, Some(handover))
}

fn serve_on(dir: &Path, sock: &Path, lock: File, mut resumed: Option<Handover>) -> Result<()> {
    // A panicking thread's locks are recovered (`PoisonError::into_inner`): this stamped line is
    // what the log keeps of it. Not `elog!`: its `eprintln!` panics when the write fails (ENOSPC),
    // and a panic inside the hook aborts the daemon.
    let previous = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        drop(writeln!(io::stderr(), "{} collie: {info}", stamp(now_ms())));
        previous(info);
    }));
    // Read once: after a failed update another build may lie at this one's path.
    let built = build_time();
    let (on, stop) = watch::channel(false);
    // A runtime of its own: a signal counts also while an update has shut the daemon's down.
    let signals = Builder::new_current_thread().enable_all().build()?;
    let (mut term, mut int) = {
        let _entered = signals.enter();
        (unix::signal(SignalKind::terminate())?, unix::signal(SignalKind::interrupt())?)
    };
    drop(thread::spawn(move || {
        signals.block_on(async {
            tokio::select! {
                _ = term.recv() => {}
                _ = int.recv() => {}
            }
        });
        _ = on.send_replace(true);
    }));
    let res = loop {
        let rt = Runtime::new()?;
        let serving = serve(dir.to_owned(), sock.to_owned(), built, resumed.take(), stop.clone());
        match rt.block_on(serving) {
            Ok(Some(swapping)) => {
                // Waits for running `spawn_blocking` closures, which the exec would cut off.
                rt.shutdown_timeout(Duration::from_secs(5));
                resumed = Some(swapping.swap(lock.as_raw_fd(), &stop));
            }
            ended => {
                // `shutdown_background` leaves a running `spawn_blocking` closure running until the
                // process exits; the lock, released only by that exit, keeps a new daemon from
                // starting while such a closure could still write the state dir.
                rt.shutdown_background();
                break ended.map(drop);
            }
        }
    };
    _ = Box::leak(Box::new(lock));
    res
}

/// Removes the containers of this daemon's label that no surviving lease holds; free-standing dibs
/// survive a restart, and so do theirs. Without Docker running there is nothing to sweep (until a
/// start with it).
fn sweep_containers(daemon: &Shared) {
    let label = format!("label=collie={}", daemon.dir.display());
    let dd = Arc::clone(daemon);
    drop(tokio::spawn(async move {
        let Some(_working) = Working::begin(&dd, "container sweep", None, Doing::Works) else {
            return;
        };
        let list = AsyncCommand::new("docker")
            .args(["ps", "-a", "--filter", &label, "--format", "{{.Names}}"])
            .kill_on_drop(true)
            .output();
        // An update waits for it, and a hung Docker never answers.
        let Ok(Ok(out)) = time::timeout(Duration::from_secs(10), list).await else {
            return;
        };
        if !out.status.success() {
            return;
        }
        let names = String::from_utf8_lossy(&out.stdout);
        let mut st = dd.lock();
        for container in orphans(&names, &st.leases.held) {
            elog!("collie: removing container {container}, which no dibs hold");
            if let Some(tx) = &st.leases.remove_containers {
                st.leases.removing =
                    st.leases.removing.saturating_add(usize::from(tx.send(container).is_ok()));
            }
        }
    }));
}

/// Retires the devices an earlier daemon was creating when it died: found by their recorded
/// temporary names.
fn retire_pending(daemon: &Shared) {
    let pending = daemon.lock().leases.pending.clone();
    if !pending.is_empty() {
        let owned = Arc::clone(daemon);
        drop(task::spawn_blocking(move || {
            let Some(_working) = Working::begin(&owned, "simulator sweep", None, Doing::Works)
            else {
                return;
            };
            let mut found = vec![];
            for pf in eco::PLATFORMS {
                let Ok(ids) = pf.named(&pending) else {
                    continue;
                };
                found.extend(ids.iter().map(|id| eco::device_key(pf.id(), id)));
            }
            // A template's clone is stored in sims.json before its pending name goes: a kill in
            // between spares it.
            let sims = fs::read(owned.dir.join("sims.json"))
                .ok()
                .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                .unwrap_or_default();
            let templates = template_udids(&sims);
            found.retain(|udid| !templates.contains(udid));
            let mut st = owned.lock();
            st.leases.devices.extend(found.iter().cloned());
            st.leases.pending.retain(|n| !pending.contains(n));
            st.leases.save();
            for udid in found {
                if let Some(tx) = &st.leases.retire {
                    drop(tx.send(udid));
                }
            }
        }));
    }
}

/// The dibs in `dir`, for a daemon that starts afresh; stops what a daemon killed with SIGKILL left
/// running, before any new run can start.
async fn load_dibs(dir: &Path, retire: mpsc::UnboundedSender<String>) -> Result<Leases> {
    let mut loaded_leases = Leases::load(dir, retire);
    let groups = mem::take(&mut loaded_leases.groups);
    // All at once: each group gets the same 3 s between TERM and KILL, so the wait doesn't grow
    // with their number.
    let stopping: Vec<_> = task::spawn_blocking(move || survivors(&groups, started))
        .await?
        .into_iter()
        .map(|group| {
            elog!("collie: stopping process group {group}, left running by a killed daemon");
            tokio::spawn(kill_group(group))
        })
        .collect();
    for handle in stopping {
        drop(handle.await);
    }
    loaded_leases.save();
    Ok(loaded_leases)
}

/// Serves on `sock`, going on from `resumed` when this daemon took over from another; what replaces
/// it once it was told to update, None once `stop` or a client stopped it.
async fn serve(
    dir: PathBuf,
    sock: PathBuf,
    built: u64,
    mut resumed: Option<Handover>,
    mut stop: watch::Receiver<bool>,
) -> Result<Option<Swapping>> {
    let (retire, rx) = mpsc::unbounded_channel();
    let (socket, mut loaded_leases) = match &mut resumed {
        Some(handover) => {
            // SAFETY: `hand_over`'s caller made it with `raw`, and only this takes it.
            let fd = unsafe { own(handover.listener) };
            (StdListener::from(fd), handover.dibs(&dir, retire))
        }
        None => (StdListener::bind(&sock)?, load_dibs(&dir, retire).await?),
    };
    socket.set_nonblocking(true)?;
    let listener = UnixListener::from_std(socket.try_clone()?)?;
    let (remove, containers) = mpsc::unbounded_channel();
    loaded_leases.remove_containers = Some(remove);
    // Logs lived in the state dir before they moved to the cache dir; those runs have no history to
    // show them by.
    let old_logs = dir.join("logs");
    if old_logs != logs_dir() && old_logs.is_dir() {
        drop(fs::remove_dir_all(&old_logs));
    }
    let (cores, ram) = builds::machine();
    let (knobs, config_error) = builds::knobs(&builds::config_path(), cores);
    let mut new_slots = Slots::new(knobs, cores, ram);
    new_slots.config_error = config_error;
    // Waiters for a slot don't survive: their connection died with the old daemon. After an update
    // their client asks again; after a restart a hook carries on without one.
    let (leases, slots) = task::spawn_blocking(move || {
        seat_build_dibs(&mut loaded_leases, &mut new_slots, started);
        (loaded_leases, new_slots)
    })
    .await?;
    let daemon = Arc::new(Daemon {
        st: Mutex::new(State {
            procs: resumed.as_mut().map(Handover::procs).unwrap_or_default(),
            leases,
            stopping: false,
            writing: resumed.as_ref().map(Handover::writing).unwrap_or_default(),
            pruned_at: resumed.as_ref().map_or(0, |handover| handover.pruned_at),
            slots,
            swap: Swap::default(),
        }),
        tx: broadcast::channel(1024).0,
        dir,
        logs: logs_dir(),
        built,
        wake: Notify::default(),
        feed: Feed::new(),
    });
    if let Some(handover) = resumed {
        handover.resume(&daemon);
    }
    prune_soon(&daemon);
    drop(tokio::spawn(watch_builds(Arc::clone(&daemon))));
    drop(tokio::spawn(retire_sims(Arc::clone(&daemon), rx)));
    drop(tokio::spawn(remove_containers(Arc::clone(&daemon), containers)));
    sweep_containers(&daemon);
    retire_pending(&daemon);
    drop(tokio::spawn(watch_herdr(Arc::clone(&daemon))));
    drop(tokio::spawn(expire_leases(Arc::clone(&daemon))));
    let offloading = tokio::spawn(watch_remote(Arc::clone(&daemon)));
    let desktop = tokio::spawn(watch_desktop(Arc::clone(&daemon)));
    let (end, mut ended) = mpsc::channel(1);
    let mut update = loop {
        tokio::select! {
            Ok((stream, _)) = listener.accept() => {
                {
                    let mut st = daemon.lock();
                    st.swap.unread = st.swap.unread.saturating_add(1);
                }
                drop(tokio::spawn(conn(Arc::clone(&daemon), stream, end.clone())));
            }
            Some(update) = ended.recv() => break update,
            _ = stop.wait_for(|on| *on) => break None,
        }
    };
    let stopped = *stop.borrow();
    if stopped && update.is_none() && daemon.lock().swap.closed() {
        update = ended.recv().await.flatten();
    }
    if let Some(replacing) = update {
        offloading.abort();
        drop(offloading.await);
        end_forward();
        desktop.abort();
        drop(desktop.await);
        drop(fs::remove_file(address_path(&daemon)));
        let swapping = hand_over(&daemon, replacing, socket.as_raw_fd()).await;
        // Kept open: the handover names it, and clients connecting meanwhile wait in it.
        _ = raw(socket);
        return Ok(Some(swapping));
    }
    desktop.abort();
    drop(desktop.await);
    drop(fs::remove_file(address_path(&daemon)));
    // Unlinked and closed first: a client connecting during the stop and drain would otherwise wait
    // in the backlog.
    drop(fs::remove_file(&sock));
    drop((listener, socket));
    daemon.lock().stopping = true;
    drop(stop_where(&daemon, |_| true).await);
    end_forward();
    drain_retirements(&daemon).await;
    Ok(None)
}

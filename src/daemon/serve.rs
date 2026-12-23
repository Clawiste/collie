use super::desktop::{address_path, watch_desktop};
use super::dibs::expire_leases;
use super::feed::Feed;
use super::herdr::watch_herdr;
use super::history::prune_soon;
use super::leases::Leases;
use super::methods::conn;
use super::remote_watch::{end_forward, watch_remote};
use super::services::{docker, orphans, remove_containers};
use super::sim_devices::{drain_retirements, retire_sims};
use super::sim_templates::template_udids;
use super::slots::{seat_build_dibs, watch_builds};
use super::stop::{kill_group, started, stop_where, survivors};
use super::{Daemon, Shared, State, build_time, logs_dir, now_ms, socket_path, stamp, state_dir};
use crate::builds::{self, Slots};
use crate::eco;
use anyhow::{Result, bail};
use std::collections::HashSet;
use std::env;
use std::fs;
use std::fs::File;
use std::io;
use std::io::Write as _;
use std::mem;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt as _;
use std::panic;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use tokio::net::UnixListener;
use tokio::runtime::Runtime;
use tokio::signal;
use tokio::signal::unix;
use tokio::signal::unix::SignalKind;
use tokio::sync::Notify;
use tokio::sync::{broadcast, mpsc};
use tokio::task;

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
    // A panicking thread's locks are recovered (`PoisonError::into_inner`): this stamped line is
    // what the log keeps of it. Not `elog!`: its `eprintln!` panics when the write fails (ENOSPC),
    // and a panic inside the hook aborts the daemon.
    let previous = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        drop(writeln!(io::stderr(), "{} collie: {info}", stamp(now_ms())));
        previous(info);
    }));
    let rt = Runtime::new()?;
    let res = rt.block_on(serve(dir, sock));
    // `shutdown_background` leaves a running `spawn_blocking` closure running until the process
    // exits; the lock, released only by that exit, keeps a new daemon from starting while such a
    // closure could still write the state dir.
    rt.shutdown_background();
    _ = Box::leak(Box::new(lock));
    res
}

/// Removes the containers of this daemon's label that no surviving lease holds; free-standing dibs
/// survive a restart, and so do theirs. Without Docker running there is nothing to sweep (until a
/// start with it).
fn sweep_containers(daemon: &Shared) {
    let label = format!("label=collie={}", daemon.dir.display());
    let dd = Arc::clone(daemon);
    drop(task::spawn_blocking(move || {
        let Ok(names) = docker(&["ps", "-a", "--filter", &label, "--format", "{{.Names}}"]) else {
            return;
        };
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

async fn serve(dir: PathBuf, sock: PathBuf) -> Result<()> {
    let listener = UnixListener::bind(&sock)?;
    let (retire, rx) = mpsc::unbounded_channel();
    let mut loaded_leases = Leases::load(&dir, retire);
    // What a daemon killed with SIGKILL left running, stopped before any new run can start.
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
    // Waiters for a slot don't survive: their connection died with the old daemon, and a hook
    // carries on without one.
    let (leases, slots) = task::spawn_blocking(move || {
        seat_build_dibs(&mut loaded_leases, &mut new_slots, started);
        (loaded_leases, new_slots)
    })
    .await?;
    let daemon = Arc::new(Daemon {
        st: Mutex::new(State {
            procs: vec![],
            leases,
            stopping: false,
            writing: HashSet::new(),
            pruned_at: 0,
            slots,
        }),
        tx: broadcast::channel(1024).0,
        dir,
        logs: logs_dir(),
        built: build_time(),
        wake: Notify::default(),
        feed: Feed::new(),
    });
    prune_soon(&daemon);
    drop(tokio::spawn(watch_builds(Arc::clone(&daemon))));
    drop(tokio::spawn(retire_sims(Arc::clone(&daemon), rx)));
    drop(tokio::spawn(remove_containers(Arc::clone(&daemon), containers)));
    sweep_containers(&daemon);
    retire_pending(&daemon);
    drop(tokio::spawn(watch_herdr(Arc::clone(&daemon))));
    drop(tokio::spawn(expire_leases(Arc::clone(&daemon))));
    drop(tokio::spawn(watch_remote(Arc::clone(&daemon))));
    let desktop = tokio::spawn(watch_desktop(Arc::clone(&daemon)));
    let mut term = unix::signal(SignalKind::terminate())?;
    let (stop, mut stopped) = mpsc::channel(1);
    loop {
        tokio::select! {
            Ok((stream, _)) = listener.accept() => {
                drop(tokio::spawn(conn(Arc::clone(&daemon), stream, stop.clone())));
            }
            _ = stopped.recv() => break,
            _ = term.recv() => break,
            _ = signal::ctrl_c() => break,
        }
    }
    // Unlinked and closed first: a client connecting during the stop and drain would otherwise wait
    // in the backlog.
    drop(fs::remove_file(&sock));
    desktop.abort();
    drop(desktop.await);
    drop(fs::remove_file(address_path(&daemon)));
    drop(listener);
    daemon.lock().stopping = true;
    drop(stop_where(&daemon, |_| true).await);
    end_forward();
    drain_retirements(&daemon).await;
    Ok(())
}

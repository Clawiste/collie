use super::remote::{on_the_way, remote_call, remote_sock};
use super::remote_copy::{copy_lock, ledger, stale_copies};
use super::remote_mirror::mirror;
use super::{At as _, Coded, D, Proc, State, VERSION, now_ms};
use crate::builds;
use crate::logs::LogFile;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::sleep;

/// The ssh forward's pid (0: none), killed on the way out.
static FORWARD: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// The process `watch_remote` moves to the idle remote: the first in `queued` (queue order, so
/// priority first) that may go (`forward`), isn't a build dib, holds no leases (an Xcode test with
/// its simulator here waits here) and still waits for its first slot.
fn pick_move(queued: &[String], procs: &[Proc]) -> Option<String> {
    let movable = |q: &String| {
        procs
            .iter()
            .any(|p| p.id == *q && p.forward.is_some() && p.remote.is_none() && p.leases.is_empty())
    };
    queued.iter().filter(|q| !q.starts_with("dibs:")).find(|q| movable(q)).cloned()
}

/// Kills the ssh forward, if one runs.
pub(super) fn end_forward() {
    let pid = FORWARD.swap(0, std::sync::atomic::Ordering::Relaxed);
    if pid != 0 {
        drop(std::process::Command::new("kill").arg(pid.to_string()).status());
    }
}

/// Keeps `ssh`, the forward to remote `r`'s socket, up: restarted when it died or the config
/// changed; none without a host.
fn keep_forward(
    d: &D,
    ssh: &mut Option<(tokio::process::Child, builds::Remote)>,
    r: Option<&builds::Remote>,
) {
    if let Some((child, was)) = &mut *ssh
        && (r != Some(was) || !matches!(child.try_wait(), Ok(None)))
    {
        if let Ok(Some(s)) = child.try_wait() {
            elog!("collie: the ssh forward to {} ended ({s}); restarting it", was.name());
        }
        drop(child.start_kill());
        *ssh = None;
        FORWARD.store(0, std::sync::atomic::Ordering::Relaxed);
    }
    if let (None, Some(r), Some(host)) = (&*ssh, r, r.and_then(|r| r.host.clone())) {
        let mut cmd = tokio::process::Command::new("ssh");
        _ = cmd
            .args([
                "-N",
                "-o",
                "BatchMode=yes",
                "-o",
                "ExitOnForwardFailure=yes",
                "-o",
                "StreamLocalBindUnlink=yes",
                "-o",
                "ServerAliveInterval=15",
                "-L",
            ])
            .arg(format!("{}:{}", d.dir.join("remote.sock").display(), r.socket))
            .arg(host)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .kill_on_drop(true);
        match cmd.spawn() {
            Ok(c) => {
                FORWARD.store(c.id().unwrap_or(0), std::sync::atomic::Ordering::Relaxed);
                *ssh = Some((c, r.clone()));
            }
            Err(e) => elog!("collie: couldn't start ssh to {}: {e}", r.name()),
        }
    }
}

/// Deletes the remote's copies of worktrees gone here (`stale_copies`), each in a task of its own.
async fn prune_stale(d: &D, sock: &Path, r: &builds::Remote) {
    let prefixes: Vec<PathBuf> = r.paths.values().map(PathBuf::from).collect();
    let mut l = Value::Null;
    ledger(&d.dir, |x| l = x.clone());
    let gone = |root: &Path| {
        std::fs::metadata(root).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    };
    let stale = tokio::task::spawn_blocking(move || stale_copies(&l, &prefixes, gone))
        .await
        .unwrap_or_default();
    for (root, copy) in stale {
        // Busy: a sync of a worktree made again at that path, or this copy's deletion from an
        // earlier sample.
        let Ok(guard) = copy_lock(Path::new(&root)).try_lock_owned() else {
            continue;
        };
        let (d, sock, name) = (Arc::clone(d), sock.to_path_buf(), r.name().to_owned());
        // Spawned: a deletion (a DerivedData scan included) may take minutes; the readings go on
        // meanwhile.
        drop(tokio::spawn(async move {
            let _guard = guard;
            if !gone(Path::new(&root)) {
                return;
            }
            let pruned =
                remote_call(&sock, "prune.dir", &json!({"path": copy}), Duration::from_secs(120))
                    .await;
            match pruned {
                // Made again here meanwhile: its next sync records it again.
                Ok(_) if !gone(Path::new(&root)) => {}
                Ok(_) => {
                    ledger(&d.dir, |copies| drop(copies.as_object_mut().map(|m| m.remove(&root))));
                }
                // Something still runs there: next sample.
                Err(e) if e.downcast_ref::<Coded>().is_some_and(|c| c.0 == "held") => {}
                // No copy of collie's (an older collie's, unmarked, or one it refused to sync
                // over): never deleted.
                Err(e) if e.downcast_ref::<Coded>().is_some_and(|c| c.0 == "bad_request") => {
                    elog!("collie: left {copy} on {name}: {e}");
                    ledger(&d.dir, |copies| drop(copies.as_object_mut().map(|m| m.remove(&root))));
                }
                Err(e) => elog!("collie: couldn't delete {copy} on {name}: {e:#}"),
            }
        }));
    }
}

/// With a `[remote]` in the config (read again each sample, like the `[builds]` knobs): keeps its
/// socket forwarded over ssh, reads its slots into `builds.remote` every `builds::EVERY_MS`, moves
/// the first eligible queued process there while it is idle (one a sample), and deletes its copies
/// of worktrees gone here. The one place that talks to the remote in the background, so the slot
/// sampler never waits on the network.
pub(super) async fn watch_remote(d: D) -> ! {
    let path = builds::config_path();
    let mut ssh: Option<(tokio::process::Child, builds::Remote)> = None;
    loop {
        let r = builds::remote(&path);
        keep_forward(&d, &mut ssh, r.as_ref());
        let Some(r) = r else {
            if d.lock().slots.remote.take().is_some() {
                d.changed();
            }
            sleep(Duration::from_millis(builds::EVERY_MS)).await;
            continue;
        };
        let sock = remote_sock(&d, &r);
        let read = remote_call(&sock, "status", &json!({}), Duration::from_secs(3)).await;
        let now = now_ms();
        let reading = match &read {
            Ok(frame) => {
                let b = frame.at("result").at("builds");
                let n = |k: &str| b[k].as_array().map_or(0, Vec::len);
                let version = frame.at("version").as_str().unwrap_or("unknown");
                let error = (version != VERSION || VERSION == "unknown").then(|| {
                    format!(
                        "version mismatch: {} runs collie {version}, this daemon {VERSION}; build \
                        both from the same commit",
                        r.name()
                    )
                });
                json!({
                    "host": r.name(), "cap": b["cap"], "running": n("running"),
                    "queued": n("queued"), "version": version, "at": now, "error": error
                })
            }
            Err(e) => {
                json!({
                    "host": r.name(), "cap": 0_i32, "running": 0_i32, "queued": 0_i32,
                    "version": null, "at": now, "error": format!("unreachable: {e:#}")
                })
            }
        };
        let moving = {
            let mut st = d.lock();
            let State { procs, slots, .. } = &mut *st;
            slots.remote = Some(reading);
            let pending = on_the_way(procs);
            let id = pick_move(&slots.queued, procs)
                .filter(|_| slots.remote_idle(now, VERSION, pending));
            if let Some(id) = &id {
                // Out of the queue first, under this lock: a moving process can't also start here
                // (`Slot::take`).
                slots.queued.retain(|q| q != id);
                if let Some(p) = procs.iter_mut().find(|p| p.id == *id) {
                    p.remote = Some(json!({"name": r.name(), "id": null}));
                }
            }
            drop(st);
            id
        };
        d.changed();
        if let Some(id) = moving {
            match LogFile::open(&d.log_path(&id)) {
                Ok(log) => drop(tokio::spawn(mirror(Arc::clone(&d), id, None, Mutex::new(log)))),
                Err(e) => {
                    elog!("collie: couldn't open {id}'s log: {e}");
                    let mut st = d.lock();
                    let State { procs, slots, .. } = &mut *st;
                    if let Some(p) = procs.iter_mut().find(|p| p.id == id) {
                        (p.remote, p.forward) = (None, None);
                        slots.put_back(id);
                    }
                    drop(st);
                    d.changed();
                }
            }
        }
        if read.is_ok() {
            prune_stale(&d, &sock, &r).await;
        }
        sleep(Duration::from_millis(builds::EVERY_MS)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::leases::Lease;
    use crate::daemon::testkit::*;

    #[test]
    fn the_first_eligible_queued_process_moves() {
        let mk = |id: &str, fwd: bool, leases: Vec<u64>| {
            let mut p = my_app(id, leases, &Lease::default(), false);
            p.forward = fwd.then(|| json!({}));
            p
        };
        let mut procs = vec![
            mk("local", false, vec![]),
            mk("leased", true, vec![7]),
            mk("d", true, vec![]),
            mk("e", true, vec![]),
        ];
        let queued: Vec<String> =
            ["dibs:1", "local", "leased", "d", "e"].map(String::from).to_vec();
        assert_eq!(
            pick_move(&queued, &procs).as_deref(),
            Some("d"),
            "past a CI dib, a --local or one that held a slot, and a leased one"
        );
        procs[2].remote = Some(json!({"name": "mini", "id": null}));
        assert_eq!(pick_move(&queued, &procs).as_deref(), Some("e"), "not one already moving");
        assert_eq!(pick_move(&queued[..4], &procs), None);
    }
}

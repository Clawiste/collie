use super::exec::inherit_stdio_only;
use super::remote::{on_the_way, remote_call, remote_sock};
use super::remote_copy::{copy_lock, ledger, stale_copies};
use super::remote_mirror::mirror;
use super::{At as _, Coded, Proc, Shared, State, VERSION, now_ms};
use crate::builds;
use crate::logs::LogFile;
use serde_json::{Value, json};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicU32;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::process::{Child, Command as AsyncCommand};
use tokio::task;
use tokio::time::sleep;

/// The ssh forward's pid (0: none), killed on the way out.
static FORWARD: AtomicU32 = AtomicU32::new(0);

/// Why remote `name` takes no work from this daemon at commit `ours`, from its `status` answer.
pub(super) fn refusal(name: &str, ours: &str, frame: &Value) -> Option<String> {
    let version = frame.at("version").as_str().unwrap_or("unknown");
    if version != ours || ours == "unknown" {
        return Some(format!(
            "version mismatch: {name} runs collie {version}, this daemon {ours}; build both from \
            the same commit"
        ));
    }
    let holds = frame.at("result").at("update").at("holds_runs") == true;
    holds.then(|| "its daemon holds new runs until a `collie daemon update` is over".into())
}

/// The process `watch_remote` moves to the idle remote: the first in `queued` (queue order, so
/// priority first) that may go (`forward`), isn't a build dib, holds no leases (an Xcode test with
/// its simulator here waits here) and still waits for its first slot.
fn pick_move(queued: &[String], procs: &[Proc]) -> Option<String> {
    let movable = |id: &String| {
        procs.iter().any(|proc| {
            proc.id == *id
                && proc.forward.is_some()
                && proc.remote.is_none()
                && proc.leases.is_empty()
        })
    };
    queued
        .iter()
        .filter(|id| !id.starts_with("dibs:"))
        .find(|id| movable(id))
        .cloned()
}

/// Kills the ssh forward, if one runs.
pub(super) fn end_forward() {
    let pid = FORWARD.swap(0, Ordering::Relaxed);
    if pid != 0 {
        drop(Command::new("kill").arg(pid.to_string()).status());
    }
}

/// Keeps `ssh`, the forward to remote `remote`'s socket, up: restarted when it died or the config
/// changed; none without a host.
fn keep_forward(
    daemon: &Shared,
    ssh: &mut Option<(Child, builds::Remote)>,
    remote: Option<&builds::Remote>,
) {
    if let Some((child, was)) = &mut *ssh
        && (remote != Some(was) || !matches!(child.try_wait(), Ok(None)))
    {
        if let Ok(Some(status)) = child.try_wait() {
            elog!("collie: the ssh forward to {} ended ({status}); restarting it", was.name());
        }
        drop(child.start_kill());
        *ssh = None;
        FORWARD.store(0, Ordering::Relaxed);
    }
    if let (None, Some(configured), Some(host)) =
        (&*ssh, remote, remote.and_then(|config| config.host.clone()))
    {
        let mut cmd = AsyncCommand::new("ssh");
        _ = inherit_stdio_only(cmd.as_std_mut());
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
            .arg(format!("{}:{}", daemon.dir.join("remote.sock").display(), configured.socket))
            .arg(host)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .kill_on_drop(true);
        match cmd.spawn() {
            Ok(child) => {
                FORWARD.store(child.id().unwrap_or(0), Ordering::Relaxed);
                *ssh = Some((child, configured.clone()));
            }
            Err(err) => elog!("collie: couldn't start ssh to {}: {err}", configured.name()),
        }
    }
}

/// Deletes the remote's copies of worktrees gone here (`stale_copies`), each in a task of its own.
async fn prune_stale(daemon: &Shared, sock: &Path, remote: &builds::Remote) {
    let prefixes: Vec<PathBuf> = remote.paths.values().map(PathBuf::from).collect();
    let mut copies = Value::Null;
    ledger(&daemon.dir, |x| copies = x.clone());
    let gone =
        |root: &Path| fs::metadata(root).is_err_and(|err| err.kind() == io::ErrorKind::NotFound);
    let stale = task::spawn_blocking(move || stale_copies(&copies, &prefixes, gone))
        .await
        .unwrap_or_default();
    for (root, copy) in stale {
        // Busy: a sync of a worktree made again at that path, or this copy's deletion from an
        // earlier sample.
        let Ok(guard) = copy_lock(Path::new(&root)).try_lock_owned() else {
            continue;
        };
        let (owned, sock_path, name) =
            (Arc::clone(daemon), sock.to_path_buf(), remote.name().to_owned());
        // Spawned: a deletion (a DerivedData scan included) may take minutes; the readings go on
        // meanwhile.
        drop(tokio::spawn(async move {
            let _guard = guard;
            if !gone(Path::new(&root)) {
                return;
            }
            let pruned = remote_call(
                &sock_path,
                "prune.dir",
                &json!({"path": copy}),
                Duration::from_secs(120),
            )
            .await;
            match pruned {
                // Made again here meanwhile: its next sync records it again.
                Ok(_) if !gone(Path::new(&root)) => {}
                Ok(_) => {
                    ledger(&owned.dir, |recorded| {
                        drop(recorded.as_object_mut().map(|map| map.remove(&root)));
                    });
                }
                // Something still runs there: next sample.
                Err(err) if err.downcast_ref::<Coded>().is_some_and(|coded| coded.0 == "held") => {}
                // No copy of collie's (an older collie's, unmarked, or one it refused to sync
                // over): never deleted.
                Err(err)
                    if err
                        .downcast_ref::<Coded>()
                        .is_some_and(|coded| coded.0 == "bad_request") =>
                {
                    elog!("collie: left {copy} on {name}: {err}");
                    ledger(&owned.dir, |recorded| {
                        drop(recorded.as_object_mut().map(|map| map.remove(&root)));
                    });
                }
                Err(err) => elog!("collie: couldn't delete {copy} on {name}: {err:#}"),
            }
        }));
    }
}

/// With a `[remote]` in the config (read again each sample, like the `[builds]` knobs): keeps its
/// socket forwarded over ssh, reads its slots into `builds.remote` every `builds::EVERY_MS`, moves
/// the first eligible queued process there while it is idle (one a sample), and deletes its copies
/// of worktrees gone here. The one place that talks to the remote in the background, so the slot
/// sampler never waits on the network.
pub(super) async fn watch_remote(daemon: Shared) -> ! {
    let path = builds::config_path();
    let mut ssh: Option<(Child, builds::Remote)> = None;
    loop {
        let configured = builds::remote(&path);
        keep_forward(&daemon, &mut ssh, configured.as_ref());
        let Some(remote) = configured else {
            if daemon.lock().slots.remote.take().is_some() {
                daemon.changed();
            }
            sleep(Duration::from_millis(builds::EVERY_MS)).await;
            continue;
        };
        let sock = remote_sock(&daemon, &remote);
        let read = remote_call(&sock, "status", &json!({}), Duration::from_secs(3)).await;
        let now = now_ms();
        let reading = match &read {
            Ok(frame) => {
                let builds = frame.at("result").at("builds");
                let n = |key: &str| builds[key].as_array().map_or(0, Vec::len);
                let version = frame.at("version").as_str().unwrap_or("unknown");
                let error = refusal(remote.name(), VERSION, frame);
                // Short of CPU or memory, it starts one build at most.
                let cap = if builds["short_of"].is_null() {
                    builds["cap"].clone()
                } else {
                    json!(1_i32)
                };
                json!({
                    "host": remote.name(), "cap": cap, "running": n("running"),
                    "queued": n("queued"), "version": version, "at": now, "error": error
                })
            }
            Err(err) => {
                json!({
                    "host": remote.name(), "cap": 0_i32, "running": 0_i32, "queued": 0_i32,
                    "version": null, "at": now, "error": format!("unreachable: {err:#}")
                })
            }
        };
        let moving = {
            let mut st = daemon.lock();
            let State { procs, slots, .. } = &mut *st;
            slots.remote = Some(reading);
            let pending = on_the_way(procs);
            let id = pick_move(&slots.queued, procs)
                .filter(|_| slots.remote_idle(now, VERSION, pending));
            if let Some(next_id) = &id {
                // Out of the queue first, under this lock: a moving process can't also start here
                // (`Slot::take`).
                slots.queued.retain(|entry| entry != next_id);
                if let Some(proc) = procs.iter_mut().find(|proc| proc.id == *next_id) {
                    proc.remote = Some(json!({"name": remote.name(), "id": null}));
                }
            }
            drop(st);
            id
        };
        daemon.changed();
        if let Some(id) = moving {
            match LogFile::open(&daemon.log_path(&id)) {
                Ok(log) => {
                    drop(tokio::spawn(mirror(Arc::clone(&daemon), id, None, Mutex::new(log))));
                }
                Err(err) => {
                    elog!("collie: couldn't open {id}'s log: {err}");
                    let mut st = daemon.lock();
                    let State { procs, slots, .. } = &mut *st;
                    if let Some(proc) = procs.iter_mut().find(|proc| proc.id == id) {
                        (proc.remote, proc.forward) = (None, None);
                        slots.put_back(id);
                    }
                    drop(st);
                    daemon.changed();
                }
            }
        }
        if read.is_ok() {
            prune_stale(&daemon, &sock, &remote).await;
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
    fn a_remote_takes_no_work_at_another_commit_or_while_an_update_holds_its_runs() {
        let refused = |version: &str, update: Value| {
            let frame = json!({"version": version, "result": {"update": update}});
            refusal("mini", "abc", &frame)
        };
        assert_eq!(refused("abc", Value::Null), None);
        assert!(refused("def", Value::Null).unwrap().starts_with("version mismatch: mini runs"));
        let holds = refused("abc", json!({"holds_runs": true})).unwrap();
        assert!(holds.contains("collie daemon update"), "{holds}");
        assert_eq!(refused("abc", json!({"holds_runs": false})), None, "a run is queued there");
    }

    #[test]
    fn the_first_eligible_queued_process_moves() {
        let mk = |id: &str, fwd: bool, leases: Vec<u64>| {
            let mut proc = my_app(id, leases, &Lease::default(), false);
            proc.forward = fwd.then(|| json!({}));
            proc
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

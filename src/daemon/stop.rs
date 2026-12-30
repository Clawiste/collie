use super::history::record;
use super::remote::remote_stop;
use super::remote_copy::STOPPING;
use super::update::{Doing, Working};
use super::{Proc, Shared, St, now_ms};
use crate::builds;
use std::mem;
use std::process::{Command, Stdio};
use std::sync::{Arc, PoisonError};
use std::time::Duration;
use tokio::process::Command as AsyncCommand;
use tokio::time::sleep;

pub(super) async fn kill_group(pgid: u32) {
    let sig = |signal: &str| {
        AsyncCommand::new("kill")
            .args(["-s", signal, "--", &format!("-{pgid}")])
            .stderr(Stdio::null())
            .status()
    };
    drop(sig("TERM").await);
    if !await_group(pgid).await {
        drop(sig("KILL").await);
    }
}

/// Waits up to 3 s for process group `pgid` to be gone, without signalling it: true once it is.
pub(super) async fn await_group(pgid: u32) -> bool {
    for _ in 0_i32..30_i32 {
        let alive = AsyncCommand::new("kill")
            .args(["-s", "0", "--", &format!("-{pgid}")])
            .stderr(Stdio::null())
            .status()
            .await;
        if !alive.is_ok_and(|status| status.success()) {
            return true;
        }
        sleep(Duration::from_millis(100)).await;
    }
    false
}

/// When process `pid` started (`ps`'s `lstart`, to the second); None once it is gone. With the pid
/// it names one process: a reused pid would also need the same start second.
pub(super) fn started(pid: u32) -> Option<String> {
    let out = Command::new("ps")
        .env("LC_ALL", "C")
        .args(["-o", "lstart=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    (out.status.success() && !stdout.is_empty()).then_some(stdout)
}

/// The recorded groups whose leader is still the process recorded, so a pid reused since is left
/// alone.
// ponytail: a group whose leader exited while its members live on is missed; walk `ps -g` members
// if that bites
pub(super) fn survivors(
    groups: &[(u32, String)],
    started: impl Fn(u32) -> Option<String>,
) -> Vec<u32> {
    groups
        .iter()
        .filter(|(group, at)| started(*group).as_ref() == Some(at))
        .map(|(group, _)| *group)
        .collect()
}

/// Removes matching processes, records the live ones in the history, releases their leases and
/// kills their process groups; those on the `[remote]`, ended ones too, are stopped there.
pub(super) async fn stop_where(daemon: &Shared, pred: impl Fn(&Proc) -> bool) -> Vec<String> {
    let remote_now = builds::remote(&builds::config_path());
    let gone: Vec<Proc> = {
        let mut st = daemon.lock();
        let (gone, keep): (Vec<_>, _) =
            mem::take(&mut st.procs).into_iter().partition(|proc| pred(proc));
        st.procs = keep;
        // Here, not in `finish`: it finds the process gone. Before `changed`, so a client that sees
        // it vanish finds it in the history. ponytail: says SIGTERM even when `kill_group`
        // escalates to KILL; return its signal if that matters.
        for proc in gone.iter().filter(|proc| !proc.ended()) {
            let mut copy = proc.clone();
            (copy.state, copy.code, copy.signal, copy.pid, copy.ended_at, copy.blocked) =
                (St::Stopped, None, Some(15_i32), None, Some(now_ms()), false);
            record(&daemon.dir, &copy);
        }
        let there = gone.iter().filter(|proc| {
            remote_now.is_some()
                && !proc.ended()
                && proc.remote.as_ref().is_some_and(|run| run["id"].is_string())
        });
        STOPPING
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend(there.map(|proc| proc.id.clone()));
        let ids: Vec<u64> = gone.iter().flat_map(|proc| proc.leases.clone()).collect();
        let of_gone =
            |owner: &Option<String>| gone.iter().any(|proc| owner.as_ref() == Some(&proc.id));
        st.leases.queue.retain(|w| !of_gone(&w.process));
        drop(
            st.leases
                .remove(|lease| ids.contains(&lease.id) || of_gone(&lease.process), now_ms()),
        );
        gone
    };
    if !gone.is_empty() {
        daemon.changed();
    }
    for proc in &gone {
        if let Some(pid) = proc.pid {
            kill_group(pid).await;
        }
    }
    // Not yet there (no id): `start_remote` stops it once it is. Spawned: a sleeping remote mustn't
    // hold up a restart. Awaited while the daemon stops: it ends the ssh forward and drops its
    // tasks right after, stranding them there.
    let there: Vec<(&Proc, String)> = gone
        .iter()
        .filter_map(|proc| Some((proc, proc.remote.as_ref()?["id"].as_str()?.to_owned())))
        .collect();
    if !there.is_empty()
        && let Some(configured) = remote_now
    {
        let stops: Vec<_> = there
            .into_iter()
            .map(|(proc, rid)| {
                let (owned, remote, target, holder, id) = (
                    Arc::clone(daemon),
                    configured.clone(),
                    proc.spec.clone(),
                    proc.holder.clone(),
                    proc.id.clone(),
                );
                let working = Working::begin(daemon, "remote stop", Some(&holder), Doing::Works);
                tokio::spawn(async move {
                    if remote_stop(&owned, &remote, &target, &holder, &rid).await {
                        let mut stopping = STOPPING.lock().unwrap_or_else(PoisonError::into_inner);
                        _ = stopping.remove(&id);
                    }
                    drop(working);
                })
            })
            .collect();
        if daemon.lock().stopping {
            for handle in stops {
                drop(handle.await);
            }
        }
    }
    gone.into_iter().map(|proc| proc.id).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::Daemon;
    use crate::daemon::feed::Feed;
    use crate::daemon::history::read_history;
    use crate::daemon::leases::{Lease, Leases};
    use crate::daemon::testkit::*;
    use serde_json::{Value, json};
    use std::fs;
    use std::path::Path;
    use std::process;
    use std::sync::Mutex;
    use tokio::sync::Notify;
    use tokio::sync::{broadcast, mpsc};

    #[tokio::test]
    async fn a_run_collie_ends_is_stopped_not_crashed() {
        let daemon: Shared = Arc::new(Daemon {
            st: Mutex::new(state(Leases::default())),
            tx: broadcast::channel(16).0,
            dir: scratch(),
            logs: scratch(),
            built: 0,
            wake: Notify::default(),
            feed: Feed::default(),
        });
        daemon.lock().procs.push(my_app("APP-1", vec![], &Lease::default(), true));
        drop(stop_where(&daemon, |proc| proc.id == "APP-1").await);
        let runs = read_history(&daemon.dir);
        assert_eq!(
            (&runs[0]["state"], &runs[0]["code"], &runs[0]["signal"]),
            (&json!("stopped"), &Value::Null, &json!(15_i32)),
            "{runs:?}"
        );
    }

    #[test]
    fn restart_stops_only_groups_whose_leader_is_unchanged() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/tmp/groups");
        drop(fs::remove_dir_all(&dir));
        fs::create_dir_all(&dir).unwrap();
        let ls = Leases {
            snapshot: Some(dir.join("leases.json")),
            groups: vec![(10, "A".into()), (20, "B".into()), (30, "C".into())],
            ..Default::default()
        };
        ls.save();
        let loaded = Leases::load(&dir, mpsc::unbounded_channel().0);
        // 10 still runs, 20's pid now belongs to a later process, 30 is gone.
        let now = |pid: u32| {
            [(10, "A"), (20, "B2")]
                .iter()
                .find(|(live, _)| *live == pid)
                .map(|(_, started)| started.to_string())
        };
        assert_eq!(survivors(&loaded.groups, now), [10]);
        let me = process::id();
        assert_eq!(
            survivors(&[(me, started(me).unwrap())], started),
            [me],
            "ps reads a live process's start time"
        );
        assert_eq!(
            survivors(&[(me, "Thu Jan  1 00:00:00 1970".into())], started),
            Vec::<u32>::new()
        );
    }
}

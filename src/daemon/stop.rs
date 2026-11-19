use super::history::record;
use super::remote::remote_stop;
use super::{D, Proc, St, now_ms};
use crate::builds;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::sleep;

pub(super) async fn kill_group(pgid: u32) {
    let sig = |s: &str| {
        tokio::process::Command::new("kill")
            .args(["-s", s, "--", &format!("-{pgid}")])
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
        let alive = tokio::process::Command::new("kill")
            .args(["-s", "0", "--", &format!("-{pgid}")])
            .stderr(Stdio::null())
            .status()
            .await;
        if !alive.is_ok_and(|s| s.success()) {
            return true;
        }
        sleep(Duration::from_millis(100)).await;
    }
    false
}

/// When process `pid` started (`ps`'s `lstart`, to the second); None once it is gone. With the pid
/// it names one process: a reused pid would also need the same start second.
pub(super) fn started(pid: u32) -> Option<String> {
    let out = std::process::Command::new("ps")
        .env("LC_ALL", "C")
        .args(["-o", "lstart=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    let s = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    (out.status.success() && !s.is_empty()).then_some(s)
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
        .filter(|(g, at)| started(*g).as_ref() == Some(at))
        .map(|(g, _)| *g)
        .collect()
}

/// Removes matching processes, records the live ones in the history, releases their leases and
/// kills their process groups; those on the `[remote]`, ended ones too, are stopped there.
pub(super) async fn stop_where(d: &D, pred: impl Fn(&Proc) -> bool) -> Vec<String> {
    let gone: Vec<Proc> = {
        let mut st = d.lock();
        let (gone, keep): (Vec<_>, _) =
            std::mem::take(&mut st.procs).into_iter().partition(|p| pred(p));
        st.procs = keep;
        // Here, not in `finish`: it finds the process gone. Before `changed`, so a client that sees
        // it vanish finds it in the history. ponytail: says SIGTERM even when `kill_group`
        // escalates to KILL; return its signal if that matters.
        for p in gone.iter().filter(|p| !p.ended()) {
            let mut p = p.clone();
            (p.state, p.code, p.signal, p.pid, p.ended_at, p.blocked) =
                (St::Stopped, None, Some(15_i32), None, Some(now_ms()), false);
            record(&d.dir, &p);
        }
        let ids: Vec<u64> = gone.iter().flat_map(|p| p.leases.clone()).collect();
        let of_gone = |p: &Option<String>| gone.iter().any(|g| p.as_ref() == Some(&g.id));
        st.leases.queue.retain(|w| !of_gone(&w.process));
        drop(st.leases.remove(|l| ids.contains(&l.id) || of_gone(&l.process), now_ms()));
        gone
    };
    if !gone.is_empty() {
        d.changed();
    }
    for p in &gone {
        if let Some(pid) = p.pid {
            kill_group(pid).await;
        }
    }
    // Not yet there (no id): `start_remote` stops it once it is. Spawned: a sleeping remote mustn't
    // hold up a restart. Awaited while the daemon stops: it ends the ssh forward and drops its
    // tasks right after, stranding them there.
    let there: Vec<(&Proc, String)> = gone
        .iter()
        .filter_map(|p| Some((p, p.remote.as_ref()?["id"].as_str()?.to_owned())))
        .collect();
    if !there.is_empty()
        && let Some(r) = builds::remote(&builds::config_path())
    {
        let stops: Vec<_> = there
            .into_iter()
            .map(|(p, rid)| {
                let (d, r, t, holder) = (Arc::clone(d), r.clone(), p.t.clone(), p.holder.clone());
                tokio::spawn(async move { remote_stop(&d, &r, &t, &holder, &rid).await })
            })
            .collect();
        if d.lock().stopping {
            for s in stops {
                drop(s.await);
            }
        }
    }
    gone.into_iter().map(|p| p.id).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::Daemon;
    use crate::daemon::leases::{Lease, Leases};
    use crate::daemon::testkit::*;
    use serde_json::{Value, json};
    use std::path::Path;
    use std::sync::Mutex;
    use tokio::sync::{broadcast, mpsc};

    #[tokio::test]
    async fn a_run_collie_ends_is_stopped_not_crashed() {
        let d: D = Arc::new(Daemon {
            st: Mutex::new(state(Leases::default())),
            tx: broadcast::channel(16).0,
            dir: scratch(),
            logs: scratch(),
            built: 0,
            wake: tokio::sync::Notify::default(),
        });
        d.lock().procs.push(my_app("APP-1", vec![], &Lease::default(), true));
        drop(stop_where(&d, |p| p.id == "APP-1").await);
        let runs = crate::daemon::history::read_history(&d.dir);
        assert_eq!(
            (&runs[0]["state"], &runs[0]["code"], &runs[0]["signal"]),
            (&json!("stopped"), &Value::Null, &json!(15_i32)),
            "{runs:?}"
        );
    }

    #[test]
    fn restart_stops_only_groups_whose_leader_is_unchanged() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/tmp/groups");
        drop(std::fs::remove_dir_all(&dir));
        std::fs::create_dir_all(&dir).unwrap();
        let ls = Leases {
            snapshot: Some(dir.join("leases.json")),
            groups: vec![(10, "A".into()), (20, "B".into()), (30, "C".into())],
            ..Default::default()
        };
        ls.save();
        let loaded = Leases::load(&dir, mpsc::unbounded_channel().0);
        // 10 still runs, 20's pid now belongs to a later process, 30 is gone.
        let now = |g: u32| {
            [(10, "A"), (20, "B2")]
                .iter()
                .find(|(p, _)| *p == g)
                .map(|(_, s)| s.to_string())
        };
        assert_eq!(survivors(&loaded.groups, now), [10]);
        let me = std::process::id();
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

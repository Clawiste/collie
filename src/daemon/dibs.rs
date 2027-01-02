use super::herdr::agent_name;
use super::leases::{Ask, Lease, Leases, PORTS};
use super::serve::background;
use super::services::new_service;
use super::sim_devices::{SimSpec, new_sim};
use super::slots::build_dib;
use super::stop::stop_where;
use super::update::{Doing, Working};
use super::{Shared, coded, now_ms, who};
use crate::builds;
use crate::eco::{self, Platform as _};
use anyhow::{Context as _, Result, bail, ensure};
use serde_json::{Value, json};
use std::result;
use std::time::Duration;
use tokio::task;
use tokio::time;
use tokio::time::sleep;

/// Drops leases (released, expired, holder gone, a build dib's pid gone), frees the build slots of
/// build dibs among them, and stops the processes that held them. Once an update closed the daemon,
/// that is left to the next one.
pub(super) async fn drop_leases(
    daemon: &Shared,
    pick: impl FnOnce(&mut Leases) -> Vec<Lease>,
) -> Vec<Lease> {
    let Some(_working) = Working::begin(daemon, "lease.release", None, Doing::Works) else {
        return vec![];
    };
    let gone = {
        let mut st = daemon.lock();
        let gone = pick(&mut st.leases);
        st.slots
            .running
            .retain(|entry| !gone.iter().any(|lease| *entry == format!("dibs:{}", lease.id)));
        gone
    };
    // Out of background priority: with its slot gone, no later sample would reset a job that runs
    // on.
    let pids: Vec<u32> = gone.iter().filter_map(|lease| lease.pid).collect();
    if !pids.is_empty() {
        drop(
            task::spawn_blocking(move || {
                let rows = builds::sample();
                pids.iter()
                    .flat_map(|&pid| builds::tree(&rows, pid))
                    .for_each(|pid| background(pid, false));
            })
            .await,
        );
    }
    if !gone.is_empty() {
        let ids: Vec<u64> = gone.iter().map(|lease| lease.id).collect();
        drop(stop_where(daemon, |proc| proc.leases.iter().any(|id| ids.contains(id))).await);
        daemon.changed();
    }
    gone
}

/// Dibs on a new simulator of `params["device"]` and `params["runtime"]`.
async fn sim_dib(daemon: &Shared, params: &Value, holder: &str) -> Result<Value> {
    let (dev, rt) = (
        params["device"].as_str().map(String::from),
        params["runtime"].as_str().map(String::from),
    );
    let resolving = task::spawn_blocking(move || {
        eco::Ios.resolve(&eco::Ios.runtimes(None)?, &Value::Null, dev.as_deref(), rt.as_deref())
    });
    let kind = resolving.await??;
    Ok(json!(
        new_sim(
            daemon,
            &eco::Ios,
            holder,
            agent_name(holder).await,
            SimSpec {
                kind,
                dev: None,
                template: None,
                slim: None
            },
            false
        )
        .await?
        .0
    ))
}

pub(super) async fn acquire(daemon: &Shared, params: &Value, holder: &str) -> Result<Value> {
    let resource = params["resource"].as_str().unwrap_or("port");
    if resource != "build" && ["pid", "priority", "name"].iter().any(|key| !params[key].is_null()) {
        bail!(coded(
            "bad_request",
            "--pid, --priority and --name apply to dibs on a build slot only"
        ));
    }
    let device = match resource {
        "port" => None,
        "build" => return Ok(json!(build_dib(daemon, params, holder).await?)),
        // A container is started for every service lease, so like a simulator it never queues.
        db @ ("postgres" | "redis") if params["preferred"].is_null() && params["wait"] != true => {
            let limit = Duration::from_millis(params["timeout_ms"].as_u64().unwrap_or(120_000));
            return Ok(json!(
                new_service(
                    daemon,
                    holder,
                    agent_name(holder).await,
                    db,
                    params["image"].as_str(),
                    limit
                )
                .await?
            ));
        }
        "postgres" | "redis" => bail!(coded(
            "bad_request",
            "--preferred and --wait apply to ports and devices, not databases"
        )),
        // ponytail: dibs name no target, so they are iOS's; a second platform would add a
        // `platform` param here.
        "device" if params["preferred"].is_null() => {
            let wanted = params["device"]
                .as_str()
                .ok_or_else(|| coded("bad_request", "dibs on a device needs --device <udid|name>"))?
                .to_owned();
            let list = task::spawn_blocking(|| eco::Ios.physical_devices()).await??;
            Some(eco::Ios.find_physical(&list, &wanted, false)?.sim())
        }
        // A device is created for every simulator lease, so it is always granted and never queues.
        "simulator" if params["preferred"].is_null() => {
            return sim_dib(daemon, params, holder).await;
        }
        "simulator" | "device" => bail!(coded("bad_request", "preferred applies to ports only")),
        other => bail!(coded("bad_request", format!("unknown resource {other}"))),
    };
    let preferred = params["preferred"].as_u64().and_then(|n| u16::try_from(n).ok());
    ensure!(
        preferred.is_some_and(|port| port != 0) || params["preferred"].is_null(),
        coded("bad_request", format!("--preferred {} is not a port", params["preferred"]))
    );
    let wait = params["wait"] == true;
    let agent = agent_name(holder).await;
    let (granted, queued, by) = {
        let mut st = daemon.lock();
        let now = now_ms();
        let ask = Ask {
            holder,
            agent,
            preferred,
            device: device.clone(),
        };
        match st.leases.acquire(ask.clone(), wait, now) {
            Some(lease) => (Some(lease), None, None),
            None if wait => (None, Some(st.leases.enqueue(ask, None, now)), None),
            None => (
                None,
                None,
                device
                    .as_ref()
                    .and_then(|dev| st.leases.device_lease(&dev.udid))
                    .map(|lease| who(&lease.holder, lease.agent.as_deref())),
            ),
        }
    };
    daemon.changed();
    let (wid, mut rx) = match (granted, queued, device) {
        (Some(lease), ..) => return Ok(json!(lease)),
        (None, Some(waiting), _) => waiting,
        (_, _, Some(dev)) => bail!(coded(
            "busy",
            format!(
                "{}: dibs held by {}; pass --wait to queue for it",
                dev.name,
                by.unwrap_or_default()
            )
        )),
        _ => bail!(coded(
            "unavailable",
            format!("no free port in {}-{}", PORTS.start(), PORTS.end())
        )),
    };
    let got = match params["timeout_ms"].as_u64() {
        Some(ms) => time::timeout(Duration::from_millis(ms), &mut rx).await.ok(),
        None => Some((&mut rx).await),
    };
    let lease = got.and_then(result::Result::ok).or_else(|| {
        daemon.lock().leases.queue.retain(|w| w.id != wid);
        daemon.changed();
        // After dequeuing: a lease handed over meanwhile is still in rx.
        rx.try_recv().ok()
    });
    Ok(json!(lease.ok_or_else(|| coded("timeout", "dibs not granted before timeout"))?))
}

pub(super) async fn expire_leases(daemon: Shared) -> ! {
    loop {
        sleep(Duration::from_secs(1)).await;
        drop(drop_leases(&daemon, |ls| ls.expire(now_ms())).await);
    }
}

/// `lease.release`: drops dibs `params["id"]`, or with `pid` the build dibs that process holds.
pub(super) async fn release(daemon: &Shared, params: &Value) -> Result<Value> {
    let gone = if let Some(pid) = params["pid"].as_u64() {
        let gone = drop_leases(daemon, |ls| {
            ls.remove(|lease| lease.pid.is_some_and(|x| u64::from(x) == pid), now_ms())
        })
        .await;
        ensure!(
            !gone.is_empty(),
            coded("not_found", format!("no build dibs held by process {pid}"))
        );
        gone
    } else {
        let id = params["id"].as_u64().context("missing dibs id")?;
        let gone = drop_leases(daemon, |ls| ls.release(id, now_ms())).await;
        ensure!(!gone.is_empty(), coded("not_found", format!("no dibs {id}")));
        gone
    };
    Ok(json!({"released": gone}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::feed::Feed;
    use crate::daemon::testkit::*;
    use crate::daemon::{Coded, Daemon};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::thread;
    use tokio::sync::{Notify, broadcast};

    fn daemon() -> Shared {
        Arc::new(Daemon {
            st: Mutex::new(state(Leases::default())),
            tx: broadcast::channel(1).0,
            dir: scratch(),
            logs: scratch(),
            built: 0,
            wake: Notify::default(),
            feed: Feed::default(),
        })
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_port_handed_over_as_the_wait_times_out_is_granted_not_leaked() {
        let daemon = daemon();
        // Not one of `PORTS`: another program may take one of those before the waiter gets it.
        let port = TcpListener::bind(("127.0.0.1", 0)).unwrap().local_addr().unwrap().port();
        let first = daemon
            .lock()
            .leases
            .acquire(
                Ask {
                    holder: "host:a",
                    preferred: Some(port),
                    ..Default::default()
                },
                false,
                0,
            )
            .unwrap();
        let mut events = daemon.tx.subscribe();
        let waiting = tokio::spawn({
            let shared = Arc::clone(&daemon);
            let params = json!({"preferred": first.port, "wait": true, "timeout_ms": 2_000_u64});
            async move { acquire(&shared, &params, "host:b").await }
        });
        drop(events.recv().await);
        let releasing = Arc::clone(&daemon);
        task::spawn_blocking(move || {
            let mut st = releasing.lock();
            thread::sleep(Duration::from_secs(3));
            drop(st.leases.release(first.id, now_ms()));
        })
        .await
        .unwrap();
        let lease = waiting.await.unwrap().unwrap();
        assert_eq!(lease["holder"], "host:b");
        assert_eq!(
            daemon
                .lock()
                .leases
                .held
                .iter()
                .map(|held| held.holder.as_str())
                .collect::<Vec<_>>(),
            ["host:b"]
        );
    }

    #[tokio::test]
    async fn a_preferred_port_of_0_or_past_65535_is_refused() {
        for port in [0_u32, 70_000] {
            let err = acquire(&daemon(), &json!({"preferred": port}), "host:a").await.unwrap_err();
            assert!(
                err.downcast_ref::<Coded>().is_some_and(|coded| coded.0 == "bad_request"),
                "{port}: {err:#}"
            );
        }
    }
}

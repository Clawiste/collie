use super::herdr::agent_name;
use super::serve::background;
use super::services::new_service;
use super::sim_devices::{SimSpec, new_sim};
use super::sim_templates::template_udids;
use super::slots::build_dib;
use super::stop::stop_where;
use super::{Shared, coded, now_ms, port_open, who};
use crate::builds;
use crate::eco::{self, Platform as _, Sim};
use anyhow::{Context as _, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs;
use std::mem;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::result;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::task;
use tokio::time;
use tokio::time::sleep;

pub(super) const TTL_MS: u64 = 2 * 60 * 60 * 1000;
pub(super) const PORTS: RangeInclusive<u16> = 3000..=3999;
pub(super) const POSTGRES_PORTS: RangeInclusive<u16> = 54320..=54399;
pub(super) const REDIS_PORTS: RangeInclusive<u16> = 63790..=63869;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(super) struct Lease {
    pub id: u64,
    pub holder: String,
    pub agent: Option<String>,
    pub resource: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub simulator: Option<Sim>,
    /// A physical device: never created or retired by collie, so kept apart from `simulator`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<Sim>,
    /// A throwaway database container (`postgres`, `redis`); `port` is its host port.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<Service>,
    /// A build dib's process, which collie doesn't run: its tree is measured, and its exit releases
    /// the dib.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// When `pid` started (`started`), so a restart doesn't seat a reused pid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid_started: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// `ci`: queued for a build slot ahead of every build without one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<String>,
    pub acquired_at: u64,
    /// Not enforced for a build dib, which lasts as long as its `pid`.
    pub expires_at: u64,
    /// Held by a process `run` started; dropped when the daemon starts, since processes don't
    /// outlive it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub run: bool,
    /// The queued process this was handed to, until it takes it (`adopt`): released with that
    /// process if it ends first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Service {
    pub image: String,
    /// Docker container name, `collie-<lease id>-<start ms>`.
    pub container: String,
    /// What to connect to, e.g. `postgres://collie:collie@127.0.0.1:3001/collie`.
    pub url: String,
}

/// Who asks for a lease, and on what: `device`, else a port (`preferred` when free).
#[derive(Clone, Default)]
pub(super) struct Ask<'holder> {
    pub(super) holder: &'holder str,
    pub(super) agent: Option<String>,
    pub(super) preferred: Option<u16>,
    pub(super) device: Option<Sim>,
}

#[derive(Serialize)]
pub(super) struct Waiter {
    #[serde(skip)]
    pub(super) id: u64,
    pub(super) holder: String,
    pub(super) agent: Option<String>,
    pub(super) resource: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) device: Option<Sim>,
    /// A build dib's, as on `Lease`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) priority: Option<String>,
    pub(super) preferred: Option<u16>,
    pub(super) since: u64,
    /// The process queued for the device (`run`'s `queue`); none for `dibs acquire --wait`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) process: Option<String>,
    #[serde(skip)]
    pub(super) tx: Option<oneshot::Sender<Lease>>,
}

#[derive(Default)]
pub(super) struct Leases {
    pub(super) held: Vec<Lease>,
    pub(super) queue: Vec<Waiter>,
    pub(super) next: u64,
    pub(super) snapshot: Option<PathBuf>,
    /// Receives the UDID of every simulator lease removed, to shut its device down and delete it.
    pub(super) retire: Option<mpsc::UnboundedSender<String>>,
    /// UDIDs of the devices this daemon created and has not deleted yet (`devices.json`); the only
    /// ones it ever retires on its own, so it never touches another daemon's devices.
    pub(super) devices: Vec<String>,
    /// Devices whose retirement failed this session; a graceful stop doesn't wait for them (the
    /// next start retries).
    pub(super) retire_failed: Vec<String>,
    /// Devices being created right now, not yet granted.
    pub(super) creating: usize,
    /// Receives the container of every service lease removed, to `docker rm -f` it.
    pub(super) remove_containers: Option<mpsc::UnboundedSender<String>>,
    /// Containers sent there and not removed yet; a graceful stop waits for them.
    pub(super) removing: usize,
    /// Ports picked for containers still starting, so no other lease picks them meanwhile.
    pub(super) binding: Vec<u16>,
    /// Unique temporary names of devices being created (`pending.json`): a daemon killed during
    /// `simctl create` can't have recorded the UDID yet, so the next start finds the device by this
    /// name.
    pub(super) pending: Vec<String>,
    /// Process groups this daemon spawned and their leaders' start times (`groups.json`): a daemon
    /// killed with SIGKILL can't stop them, so the next start does.
    pub(super) groups: Vec<(u32, String)>,
}

impl Leases {
    /// Loads `leases.json` and `devices.json` from `dir`, and retires what died with the previous
    /// daemon: leases of processes, and created devices no surviving lease holds.
    pub(super) fn load(dir: &Path, retire: mpsc::UnboundedSender<String>) -> Self {
        let read = |name: &str| fs::read(dir.join(name)).ok();
        let all: Vec<Lease> = read("leases.json")
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        let mut devices: Vec<String> = read("devices.json")
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        // A template queued for deletion just before a kill that sims.json still stores stays a
        // template.
        let templates = template_udids(
            &read("sims.json")
                .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                .unwrap_or_default(),
        );
        devices.retain(|udid| !templates.contains(udid));
        let pending: Vec<String> = read("pending.json")
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        let groups: Vec<(u32, String)> = read("groups.json")
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        let next = all.iter().map(|lease| lease.id).max().unwrap_or(0).saturating_add(1);
        let leases: Vec<Lease> =
            all.into_iter().filter(|lease| !lease.run && lease.process.is_none()).collect();
        for udid in devices.iter().filter(|udid| {
            !leases
                .iter()
                .any(|lease| lease.simulator.as_ref().is_some_and(|sim| sim.key() == **udid))
        }) {
            drop(retire.send(udid.clone()));
        }
        let snapshot = Some(dir.join("leases.json"));
        let ls = Self {
            held: leases,
            next,
            snapshot,
            retire: Some(retire),
            devices,
            pending,
            groups,
            ..Default::default()
        };
        ls.save();
        ls
    }

    pub(super) fn save(&self) {
        let Some(path) = &self.snapshot else { return };
        // write-then-rename: a crash mid-write must not leave a truncated snapshot
        let write = |to: &Path, bytes: serde_json::Result<Vec<u8>>| match bytes {
            Ok(data) => {
                let tmp = to.with_extension("tmp");
                if fs::write(&tmp, data).is_ok() {
                    drop(fs::rename(&tmp, to));
                }
            }
            Err(err) => elog!("collie: not saving {}: {err}", to.display()),
        };
        write(path, serde_json::to_vec_pretty(&self.held));
        write(&path.with_file_name("devices.json"), serde_json::to_vec_pretty(&self.devices));
        write(&path.with_file_name("pending.json"), serde_json::to_vec_pretty(&self.pending));
        write(&path.with_file_name("groups.json"), serde_json::to_vec_pretty(&self.groups));
    }

    /// Whether a device this daemon created is waiting to be retired (its lease is gone, and no
    /// retirement of it has failed yet), or one is still being created.
    pub(super) fn retiring(&self) -> bool {
        let waits = |udid: &String| {
            !self.retire_failed.contains(udid)
                && !self
                    .held
                    .iter()
                    .any(|lease| lease.simulator.as_ref().is_some_and(|sim| sim.key() == *udid))
        };
        self.creating > 0 || self.removing > 0 || self.devices.iter().any(waits)
    }

    pub(super) fn forget_deleted(&mut self, udid: &str) {
        self.devices.retain(|kept| kept != udid);
        self.save();
    }

    /// `preferred` if free, else any free port in `range`, unless `exact`.
    pub(super) fn pick(
        &self,
        range: RangeInclusive<u16>,
        preferred: Option<u16>,
        exact: bool,
    ) -> Option<u16> {
        let free = |port: u16| {
            !self.held.iter().any(|lease| lease.port == Some(port))
                && !self.binding.contains(&port)
                && !port_open(port)
        };
        match preferred {
            Some(port) if free(port) => Some(port),
            Some(_) if exact => None,
            _ => range.into_iter().find(|&port| free(port)),
        }
    }

    /// The lease on physical device `udid`, if any; the device is free without one.
    pub(super) fn device_lease(&self, udid: &str) -> Option<&Lease> {
        self.held
            .iter()
            .find(|lease| lease.device.as_ref().is_some_and(|device| device.udid == udid))
    }

    /// Takes the next lease id; a simulator lease is granted under it once its device exists.
    pub(super) const fn reserve(&mut self) -> u64 {
        let id = self.next;
        self.next = self.next.saturating_add(1);
        id
    }

    /// Records `lease`, from its `acquired_at`: on its `simulator` or `device` when given, else a
    /// port lease on `port`; `run` when a `run` takes it for its process.
    pub(super) fn grant(&mut self, mut lease: Lease) -> Lease {
        lease.resource = if lease.simulator.is_some() {
            "simulator"
        } else if lease.device.is_some() {
            "device"
        } else {
            "port"
        }
        .into();
        lease.expires_at = lease.acquired_at.saturating_add(TTL_MS);
        if let Some(sim) = &lease.simulator {
            self.devices.push(sim.key());
        }
        self.held.push(lease.clone());
        self.save();
        lease
    }

    /// A port lease, or with `device` a lease on that physical device while no one else holds it
    /// (the holder's own, renewed, if it has one).
    pub(super) fn acquire(&mut self, ask: Ask<'_>, exact: bool, now: u64) -> Option<Lease> {
        let Ask { holder, agent, preferred, device } = ask;
        let port = match device
            .as_ref()
            .map(|dev| self.device_lease(&dev.udid).map(|lease| (lease.id, lease.holder == holder)))
        {
            Some(Some((id, true))) => return self.renew(id, now),
            Some(Some(_)) => return None,
            Some(None) => None,
            None => Some(self.pick(PORTS, preferred, exact)?),
        };
        let id = self.reserve();
        Some(self.grant(Lease {
            id,
            holder: holder.into(),
            agent,
            port,
            device,
            acquired_at: now,
            ..Default::default()
        }))
    }

    /// Queues a waiter, for `process` when a run queues; it is handed a lease as soon as one is
    /// released. FIFO among waiters that fit.
    pub(super) fn enqueue(
        &mut self,
        ask: Ask<'_>,
        process: Option<String>,
        now: u64,
    ) -> (u64, oneshot::Receiver<Lease>) {
        let Ask { holder, agent, preferred, device } = ask;
        let (tx, rx) = oneshot::channel();
        let id = self.next;
        self.next = self.next.saturating_add(1);
        let resource = if device.is_some() { "device" } else { "port" }.into();
        self.queue.push(Waiter {
            id,
            holder: holder.into(),
            agent,
            resource,
            device,
            pid: None,
            name: None,
            priority: None,
            preferred,
            since: now,
            process,
            tx: Some(tx),
        });
        (id, rx)
    }

    fn hand_to_waiters(&mut self, now: u64) {
        let mut i = 0;
        while let Some(waiting) = self.queue.get(i) {
            // A build slot is `Slots`' to give (`build_dib`), never a port.
            if waiting.resource == "build" {
                i = i.saturating_add(1);
                continue;
            }
            let fits = waiting.device.as_ref().map_or_else(
                || self.pick(PORTS, waiting.preferred, true).map(Some),
                |dev| self.device_lease(&dev.udid).is_none().then_some(None),
            );
            let Some(port) = fits else {
                i = i.saturating_add(1);
                continue;
            };
            let mut w = self.queue.remove(i);
            let id = self.reserve();
            let lease = self.grant(Lease {
                id,
                holder: w.holder.clone(),
                agent: w.agent.clone(),
                port,
                device: w.device.take(),
                acquired_at: now,
                process: w.process.take(),
                ..Default::default()
            });
            if w.tx.take().is_some_and(|tx| tx.send(lease.clone()).is_err()) {
                // the waiter gave up meanwhile
                self.held.retain(|held| held.id != lease.id);
                self.save();
            }
        }
    }

    pub(super) fn remove(&mut self, pred: impl Fn(&Lease) -> bool, now: u64) -> Vec<Lease> {
        let (gone, keep) = mem::take(&mut self.held).into_iter().partition(|lease| pred(lease));
        self.held = keep;
        if !gone.is_empty() {
            self.save();
            self.hand_to_waiters(now);
        }
        for sim in gone.iter().filter_map(|lease| lease.simulator.as_ref()) {
            if let Some(tx) = &self.retire {
                drop(tx.send(sim.key()));
            }
        }
        for service in gone.iter().filter_map(|lease| lease.service.as_ref()) {
            if let Some(tx) = &self.remove_containers {
                self.removing = self
                    .removing
                    .saturating_add(usize::from(tx.send(service.container.clone()).is_ok()));
            }
        }
        gone
    }

    pub(super) fn release(&mut self, id: u64, now: u64) -> Vec<Lease> {
        self.remove(|lease| lease.id == id, now)
    }

    /// Drops leases past their TTL; a build dib ends with its pid instead (`watch_builds`).
    pub(super) fn expire(&mut self, now: u64) -> Vec<Lease> {
        self.remove(|lease| lease.pid.is_none() && lease.expires_at <= now, now)
    }

    pub(super) fn release_holder(&mut self, holder: &str, now: u64) -> Vec<Lease> {
        self.queue.retain(|w| w.holder != holder);
        self.remove(|lease| lease.holder == holder, now)
    }

    pub(super) fn renew(&mut self, id: u64, now: u64) -> Option<Lease> {
        let held = self.held.iter_mut().find(|lease| lease.id == id)?;
        held.expires_at = now.saturating_add(TTL_MS);
        let lease = held.clone();
        self.save();
        Some(lease)
    }
}

/// Drops leases (released, expired, holder gone, a build dib's pid gone), frees the build slots of
/// build dibs among them, and stops the processes that held them.
pub(super) async fn drop_leases(
    daemon: &Shared,
    pick: impl FnOnce(&mut Leases) -> Vec<Lease>,
) -> Vec<Lease> {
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
        _ => bail!(coded("unavailable", "no free port in 3000-3999")),
    };
    let got = match params["timeout_ms"].as_u64() {
        Some(ms) => time::timeout(Duration::from_millis(ms), &mut rx).await.map_or_else(
            // granted in the same instant the timeout fired
            |_| rx.try_recv().ok(),
            result::Result::ok,
        ),
        None => rx.await.ok(),
    };
    if let Some(lease) = got {
        return Ok(json!(lease));
    }
    daemon.lock().leases.queue.retain(|w| w.id != wid);
    daemon.changed();
    bail!(coded("timeout", "dibs not granted before timeout"))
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
    use crate::daemon::herdr::closed_pane;
    use crate::daemon::testkit::*;

    #[test]
    fn released_port_goes_to_the_waiter() {
        let mut ls = Leases::default();
        let first = ls.acquire(Ask { holder: "w1:p1", ..Default::default() }, false, 0).unwrap();
        let second = ls.acquire(Ask { holder: "w1:p2", ..Default::default() }, false, 0).unwrap();
        assert_ne!(first.port, second.port);
        assert!(
            ls.acquire(
                Ask {
                    holder: "w1:p3",
                    preferred: first.port,
                    ..Default::default()
                },
                true,
                0
            )
            .is_none()
        );
        let (_, mut rx) = ls.enqueue(
            Ask {
                holder: "w1:p3",
                preferred: first.port,
                ..Default::default()
            },
            None,
            0,
        );
        assert_eq!(ls.queue.len(), 1);
        drop(ls.release(first.id, 0));
        let got = rx.try_recv().unwrap();
        assert_eq!((got.holder.as_str(), got.port), ("w1:p3", first.port));
        assert!(ls.queue.is_empty());
    }

    #[test]
    fn a_port_is_picked_from_the_range_asked_for() {
        let mut ls = Leases::default();
        let pg = ls.pick(POSTGRES_PORTS, None, false).unwrap();
        assert!(POSTGRES_PORTS.contains(&pg), "{pg}");
        ls.binding.push(pg);
        assert_eq!(ls.pick(pg..=pg, None, false), None, "a port still binding isn't free");
        assert!(
            ls.pick(POSTGRES_PORTS, None, false)
                .is_some_and(|port| port != pg && POSTGRES_PORTS.contains(&port))
        );
        assert!(
            ls.pick(REDIS_PORTS, None, false)
                .is_some_and(|port| REDIS_PORTS.contains(&port))
        );
        let dib = ls.acquire(Ask { holder: "w1:p1", ..Default::default() }, false, 0).unwrap();
        assert!(
            dib.port.is_some_and(|port| PORTS.contains(&port)),
            "port dibs stay in 3000-3999: {dib:?}"
        );
    }

    #[test]
    fn ttl_expiry_releases() {
        let mut ls = Leases::default();
        drop(ls.acquire(Ask { holder: "w1:p1", ..Default::default() }, false, 0).unwrap());
        assert!(ls.expire(TTL_MS - 1).is_empty());
        assert_eq!(ls.expire(TTL_MS).len(), 1);
        assert!(ls.held.is_empty());
    }

    #[test]
    fn a_build_dib_outlives_the_ttl() {
        let mut ls = Leases {
            held: vec![ci_dib(1, 10, "A", 0)],
            ..Default::default()
        };
        assert!(ls.expire(TTL_MS * 10).is_empty(), "its pid ends it, not the clock");
    }

    #[test]
    fn a_released_port_never_goes_to_a_build_waiter() {
        let mut ls = Leases::default();
        let first = ls.acquire(Ask { holder: "w1:p1", ..Default::default() }, false, 0).unwrap();
        let w = Waiter {
            id: 99,
            holder: "ci".into(),
            agent: None,
            resource: "build".into(),
            device: None,
            pid: Some(10),
            name: None,
            priority: Some("ci".into()),
            preferred: None,
            since: 0,
            process: None,
            tx: None,
        };
        ls.queue.push(w);
        drop(ls.release(first.id, 0));
        assert!(ls.held.is_empty(), "{:?}", ls.held);
        assert_eq!(ls.queue.len(), 1, "it waits for a build slot still");
    }

    #[test]
    fn pane_closed_releases_that_holders_leases() {
        let mut ls = Leases::default();
        drop(ls.acquire(Ask { holder: "w1:p1", ..Default::default() }, false, 0).unwrap());
        drop(ls.acquire(Ask { holder: "w1:p2", ..Default::default() }, false, 0).unwrap());
        let frame = json!({
            "data": {"pane_id": "w1:p2", "type": "pane_closed", "workspace_id": "w1"},
            "event": "pane_closed"
        });
        drop(ls.release_holder(closed_pane(&frame).unwrap(), 0));
        assert_eq!(
            ls.held.iter().map(|lease| lease.holder.as_str()).collect::<Vec<_>>(),
            ["w1:p1"]
        );
    }

    #[test]
    fn phase1_port_lease_json_round_trips_unchanged() {
        let phase1 = concat!(
            r#"[{"id":3,"holder":"w1:p2","agent":"claude","resource":"port","port":3000,"#,
            r#""acquired_at":1,"expires_at":2}]"#
        );
        let ls: Vec<Lease> = serde_json::from_str(phase1).unwrap();
        assert_eq!(serde_json::to_string(&ls).unwrap(), phase1);
    }

    #[test]
    fn restart_drops_run_leases_and_sweeps_only_its_own_devices() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/tmp/leases-load");
        drop(fs::remove_dir_all(&dir));
        fs::create_dir_all(&dir).unwrap();
        let sim = |udid: &str| {
            format!(
                concat!(
                    r#""simulator":{{"udid":"{udid}","name":"collie","#,
                    r#""device":"iPhone 18 Pro","runtime":"iOS 27.0"}}"#
                ),
                udid = udid
            )
        };
        let leases = format!(
            include_str!("../../tests/fixtures/leases-restart.json"),
            sim("RUN"),
            sim("KEPT"),
            sim("FOREIGN")
        );
        fs::write(dir.join("leases.json"), leases).unwrap();
        // LOST: created here, its lease gone. FOREIGN: its lease dies too, but this daemon never
        // created it.
        fs::write(dir.join("devices.json"), r#"["RUN","KEPT","LOST"]"#).unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut ls = Leases::load(&dir, tx);
        assert_eq!(ls.held.iter().map(|lease| lease.id).collect::<Vec<_>>(), [2, 4]);
        let mut retired = vec![];
        while let Ok(udid) = rx.try_recv() {
            retired.push(udid);
        }
        assert_eq!(retired, ["RUN", "LOST"]);
        assert!(ls.retiring(), "a graceful stop waits for RUN and LOST");
        ls.forget_deleted("RUN");
        ls.retire_failed.push("LOST".into());
        assert!(
            !ls.retiring(),
            "LOST's delete failed and KEPT is leased, so nothing is left to wait for"
        );
        assert!(ls.devices.contains(&"LOST".to_owned()), "the next start retries LOST");
        ls.creating = 1;
        assert!(ls.retiring(), "a device being created is waited for too");
        let saved: Vec<Lease> =
            serde_json::from_slice(&fs::read(dir.join("leases.json")).unwrap()).unwrap();
        assert_eq!(saved.len(), 2);
    }

    #[test]
    fn released_device_goes_to_the_waiter_and_is_never_retired() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut ls = Leases { retire: Some(tx), ..Default::default() };
        let lease = ls
            .acquire(
                Ask {
                    holder: "w1:p1",
                    device: Some(phone()),
                    ..Default::default()
                },
                false,
                0,
            )
            .unwrap();
        let lease_json = json!(lease);
        assert_eq!(
            (
                &lease_json["resource"],
                &lease_json["device"]["name"],
                lease_json.get("port"),
                lease_json.get("simulator")
            ),
            (&json!("device"), &json!("Test iPhone"), None, None)
        );
        assert!(
            ls.acquire(
                Ask {
                    holder: "w1:p2",
                    device: Some(phone()),
                    ..Default::default()
                },
                false,
                0
            )
            .is_none(),
            "one holder at a time"
        );
        let again = ls
            .acquire(
                Ask {
                    holder: "w1:p1",
                    device: Some(phone()),
                    ..Default::default()
                },
                false,
                5,
            )
            .unwrap();
        assert_eq!(
            (again.id, again.expires_at, ls.held.len()),
            (lease.id, 5 + TTL_MS, 1),
            "the holder gets its own lease back, renewed"
        );
        assert!(
            ls.acquire(Ask { holder: "w1:p2", ..Default::default() }, false, 0).is_some(),
            "ports are unaffected"
        );
        let (_, mut rx2) = ls.enqueue(
            Ask {
                holder: "w1:p2",
                device: Some(phone()),
                ..Default::default()
            },
            None,
            0,
        );
        let (_, mut rx3) = ls.enqueue(
            Ask {
                holder: "w1:p3",
                device: Some(phone()),
                ..Default::default()
            },
            None,
            0,
        );
        assert_eq!(json!(ls.queue[0])["device"]["udid"], "00000000-0000000000000001");
        assert_eq!(
            (
                json!(ls.queue[0])["resource"].as_str(),
                json!(ls.queue[0])["preferred"].is_null()
            ),
            (Some("device"), true)
        );
        drop(ls.release(lease.id, 0));
        let got = rx2.try_recv().unwrap();
        assert_eq!(
            (got.holder.as_str(), got.device.as_ref().map(|device| device.name.as_str())),
            ("w1:p2", Some("Test iPhone"))
        );
        assert!(rx3.try_recv().is_err(), "FIFO: the second waiter still waits");
        drop(ls.release_holder("w1:p2", 0));
        assert_eq!(rx3.try_recv().unwrap().holder, "w1:p3");
        assert!(rx.try_recv().is_err(), "a physical device is never retired");
        assert!(ls.devices.is_empty(), "nor recorded as a created simulator");
    }

    #[test]
    fn restart_drops_run_device_leases_without_retiring_them() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/tmp/leases-load-device");
        drop(fs::remove_dir_all(&dir));
        fs::create_dir_all(&dir).unwrap();
        let dev = concat!(
            r#""device":{"udid":"00000000-0000000000000001","name":"Test iPhone","#,
            r#""device":"iPhone 13 Pro","runtime":"iOS 27.0"}"#
        );
        let held = format!(
            concat!(
                r#"{{"id":2,"holder":"w1:p2","agent":null,"resource":"device",{dev},"#,
                r#""acquired_at":0,"expires_at":9}}"#
            ),
            dev = dev
        );
        let leases = format!(
            concat!(
                r#"[{{"id":1,"holder":"w1:p1","agent":null,"resource":"device",{dev},"#,
                r#""acquired_at":0,"expires_at":9,"run":true}},{held}]"#
            ),
            dev = dev,
            held = held
        );
        fs::write(dir.join("leases.json"), leases).unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let ls = Leases::load(&dir, tx);
        // Unchanged but for `slim`, which a device always shows now (null: stock).
        let kept = held.replace(r#""runtime":"iOS 27.0""#, r#""runtime":"iOS 27.0","slim":null"#);
        assert_eq!(
            serde_json::to_string(&ls.held).unwrap(),
            format!("[{kept}]"),
            "a free-standing device lease round-trips"
        );
        _ = rx.try_recv().unwrap_err();
        assert!(!ls.retiring());
    }
}

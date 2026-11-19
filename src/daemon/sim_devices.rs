use super::leases::Lease;
use super::{D, now_ms};
use crate::eco::{self, Level, Platform, Sim, SimKind};
use anyhow::Result;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio::time::sleep;

/// The device `new_sim` creates.
pub(super) struct SimSpec {
    pub(super) kind: SimKind,
    pub(super) dev: Option<String>,
    pub(super) template: Option<Sim>,
    pub(super) slim: Option<Vec<String>>,
}

/// Creates a fresh `collie <lease id>` device of `kind` on `pf` (with `dev`'s toolchain, if given)
/// and leases it to `holder`. With a `template` (the target's) of the same kind, the device is a
/// clone of it; the note says which happened. With `slim`, it is then slimmed (about a minute; a
/// clone too, since a clone of a slim device is stock) and left booted. The last value is how
/// slimming went: when it failed, the lease still holds the device, in whatever state the platform
/// left it.
pub(super) async fn new_sim(
    d: &D,
    pf: &'static dyn Platform,
    holder: &str,
    agent: Option<String>,
    spec: SimSpec,
    run: bool,
) -> Result<(Lease, Option<(Level, String)>, Result<()>)> {
    let SimSpec { kind, dev, template, slim } = spec;
    // Created under a unique name recorded first, then renamed once its UDID is recorded: a daemon
    // killed in between leaves a device the next start can find by one or the other. Lease ids
    // repeat across daemons, so `collie <id>` alone could name another daemon's device.
    let (id, temp) = {
        let mut st = d.lock();
        st.leases.creating = st.leases.creating.saturating_add(1);
        let id = st.leases.reserve();
        let temp = format!("collie {id} creating {}-{}", std::process::id(), now_ms());
        st.leases.pending.push(temp.clone());
        st.leases.save();
        drop(st);
        (id, temp)
    };
    let (t, k, dv) = (temp.clone(), kind.clone(), dev.clone());
    let sim = tokio::task::spawn_blocking(move || {
        let (mut sim, note) = if let Some(src) = template_for(template.as_ref(), &k) {
            match pf.clone_device(src, &t, dv.as_deref()) {
                Ok(sim) => (
                    sim,
                    Some((
                        Level::Info,
                        format!(
                            "collie: simulator cloned from template {} ({})",
                            src.name, src.udid
                        ),
                    )),
                ),
                Err(e) => {
                    let warn = format!(
                        "collie: cloning template {} failed, so this simulator starts empty: {e:#}",
                        src.name
                    );
                    (pf.create(&t, &k, dv.as_deref())?, Some((Level::Warn, warn)))
                }
            }
        } else {
            let warn = template.map(|s| {
                let want = format!("{} · {}", k.device_name, k.runtime_name);
                (
                    Level::Warn,
                    format!(
                        "collie: the template is {} · {}, this run wants {want}, so this \
                        simulator starts empty",
                        s.device, s.runtime
                    ),
                )
            });
            (pf.create(&t, &k, dv.as_deref())?, warn)
        };
        let slimmed =
            slim.as_ref().map_or(Ok(()), |except| pf.slim(&mut sim, except, dv.as_deref()));
        Ok::<_, anyhow::Error>((sim, note, slimmed))
    })
    .await;
    let (note, slimmed);
    let mut l = {
        let mut st = d.lock();
        st.leases.creating = st.leases.creating.saturating_sub(1);
        st.leases.pending.retain(|n| *n != temp);
        let mut sim = match sim.map_err(anyhow::Error::from).and_then(|r| r) {
            Ok((sim, got_note, got_slimmed)) => {
                (note, slimmed) = (got_note, got_slimmed);
                sim
            }
            Err(e) => {
                st.leases.save();
                return Err(e);
            }
        };
        sim.name = format!("collie {id}");
        // One save (in grant) drops the pending name and records the UDID together, so no kill
        // finds it in neither.
        st.leases.grant(Lease {
            id,
            holder: holder.into(),
            agent,
            simulator: Some(sim),
            run,
            acquired_at: now_ms(),
            ..Default::default()
        })
    };
    let (udid, name) = l
        .simulator
        .as_ref()
        .map(|s| (s.udid.clone(), s.name.clone()))
        .unwrap_or_default();
    if let Err(e) =
        tokio::task::spawn_blocking(move || pf.rename(&udid, &name, dev.as_deref())).await?
    {
        // The device works under its temporary name and is retired by UDID either way; show the
        // name it really has.
        elog!("warn: {e:#}");
        if let Some(s) = l.simulator.as_mut() {
            s.name = temp;
        }
        let mut st = d.lock();
        if let Some(x) = st.leases.held.iter_mut().find(|x| x.id == l.id) {
            x.simulator.clone_from(&l.simulator);
        }
        st.leases.save();
    }
    d.changed();
    Ok((l, note, slimmed))
}

/// The template a new simulator of `kind` clones: only one of the very same device and runtime,
/// since snapshot tests pin both.
pub(super) fn template_for<'template>(
    template: Option<&'template Sim>,
    kind: &SimKind,
) -> Option<&'template Sim> {
    template.filter(|s| s.device == kind.device_name && s.runtime == kind.runtime_name)
}

pub(super) async fn retire_sims(d: D, mut rx: mpsc::UnboundedReceiver<String>) {
    while let Some(udid) = rx.recv().await {
        let u = udid.clone();
        // Kept on failure, so the next daemon start retries it.
        match tokio::task::spawn_blocking(move || eco::retire_device(&eco::PLATFORMS, &u)).await {
            Ok(Ok(())) => d.lock().leases.forget_deleted(&udid),
            _ => d.lock().leases.retire_failed.push(udid),
        }
    }
}

/// Lets queued retirements (and creations still in flight, which a stopped run then retires) finish
/// before a graceful exit, so stopping doesn't leave devices until the next start.
/// Capped at 15 s: a retirement takes 1–5 s, and launchd kills a job 20 s after SIGTERM by default.
pub(super) async fn drain_retirements(d: &D) {
    let deadline = Instant::now().checked_add(Duration::from_secs(15));
    while d.lock().leases.retiring() && deadline.is_some_and(|at| Instant::now() < at) {
        sleep(Duration::from_millis(100)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builds::Slots;
    use crate::daemon::leases::Leases;
    use crate::daemon::testkit::*;
    use crate::daemon::{Coded, Daemon, State};
    use serde_json::Value;
    use std::collections::HashSet;
    use std::sync::{Arc, Mutex};
    use tokio::sync::broadcast;

    /// A platform made of the required methods alone, recording what the daemon asks of it.
    struct ToyPlatform;

    static TOY_CALLS: Mutex<Vec<String>> = Mutex::new(vec![]);

    impl Platform for ToyPlatform {
        fn id(&self) -> &'static str {
            "toy"
        }
        fn runtimes(&self, _: Option<&str>) -> Result<Vec<Value>> {
            Ok(vec![])
        }
        fn resolve(
            &self,
            _: &[Value],
            _: &Value,
            _: Option<&str>,
            _: Option<&str>,
        ) -> Result<SimKind> {
            Ok(SimKind {
                device: "toy-phone".into(),
                device_name: "Toy Phone".into(),
                runtime: "toy-1".into(),
                runtime_name: "Toy 1".into(),
            })
        }
        fn create(&self, name: &str, kind: &SimKind, _: Option<&str>) -> Result<Sim> {
            TOY_CALLS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(format!("create {name}"));
            Ok(Sim {
                udid: "FAKE1".into(),
                name: name.into(),
                device: kind.device_name.clone(),
                runtime: kind.runtime_name.clone(),
                slim: None,
                platform: "toy".into(),
            })
        }
        fn retire(&self, id: &str) -> Result<()> {
            TOY_CALLS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(format!("retire {id}"));
            Ok(())
        }
        fn named(&self, _: &[String]) -> Result<Vec<String>> {
            Ok(vec![])
        }
    }

    #[tokio::test]
    async fn a_platform_needs_only_the_trait_to_create_and_retire_devices() {
        let code = |e: anyhow::Error| e.downcast_ref::<Coded>().unwrap().0.clone();
        let kind = ToyPlatform.resolve(&[], &Value::Null, None, None).unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let ls = Leases { retire: Some(tx), ..Default::default() };
        let d: D = Arc::new(Daemon {
            st: Mutex::new(State {
                procs: vec![],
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
            wake: tokio::sync::Notify::default(),
        });
        // A template of the same kind: the default clone refuses, so the device is created instead.
        let tm = Sim {
            udid: "TMPL".into(),
            name: "t".into(),
            device: kind.device_name.clone(),
            runtime: kind.runtime_name.clone(),
            slim: None,
            platform: "toy".into(),
        };
        let (l, note, slimmed) = new_sim(
            &d,
            &ToyPlatform,
            "w1:p1",
            None,
            SimSpec {
                kind: kind.clone(),
                dev: None,
                template: Some(tm.clone()),
                slim: Some(vec![]),
            },
            false,
        )
        .await
        .unwrap();
        let (level, line) = note.unwrap();
        assert!(
            level == Level::Warn && line.contains("toy devices don't support cloning"),
            "{line}"
        );
        assert_eq!(code(slimmed.unwrap_err()), "bad_request", "nor slimming");
        let s = l.simulator.clone().unwrap();
        assert_eq!((s.udid.as_str(), s.platform.as_str(), s.slim.as_ref()), ("FAKE1", "toy", None));
        assert!(
            TOY_CALLS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .any(|c| c.starts_with("create collie ")),
            "created through the trait"
        );
        assert_eq!(d.lock().leases.devices, ["toy:FAKE1"], "recorded under its platform");
        // Released, it is retired on its own platform.
        drop(d.lock().leases.release(l.id, 0));
        let key = rx.try_recv().unwrap();
        eco::retire_device(&[&eco::Ios, &ToyPlatform], &key).unwrap();
        assert_eq!(
            TOY_CALLS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .last()
                .unwrap(),
            "retire FAKE1"
        );
        // What it doesn't implement is refused by name.
        assert_eq!(code(ToyPlatform.clone_device(&tm, "x", None).unwrap_err()), "bad_request");
        assert_eq!(code(ToyPlatform.slim_categories().unwrap_err()), "bad_request");
        assert_eq!(code(ToyPlatform.physical_devices().unwrap_err()), "bad_request");
        assert_eq!(code(ToyPlatform.find_physical(&[], "x", false).unwrap_err()), "bad_request");
        assert!(!ToyPlatform.slim_persists("Toy 1"));
    }
}

use super::leases::drop_leases;
use super::run_leases::carry;
use super::sims::{SIMS, store, stored};
use super::stop::stop_where;
use super::{At as _, D, coded, detect, now_ms};
use crate::eco::{self, Resource, Sim, Target};
use anyhow::{Context as _, Result, bail};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::Path;

/// Held across a whole `sim.template` save or removal, which awaits simctl, hence a tokio one.
pub(super) static TEMPLATES: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Records `template` (None: none) as `t`'s in `sims.json`, keeping the rest of its stored choice;
/// returns the one it replaces, whose device the caller deletes.
pub(super) fn store_template(
    path: &Path,
    t: &Target,
    template: Option<&Sim>,
) -> Result<Option<Sim>> {
    let _sims = SIMS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let (repo, mut choice) = stored(path, t);
    let old = serde_json::from_value(choice.at("template").clone()).ok();
    match template {
        Some(s) => *choice.at_mut("template") = json!(s),
        None => drop(choice.as_object_mut().map(|m| m.remove("template"))),
    }
    let empty = choice.as_object().is_none_or(serde_json::Map::is_empty);
    store(path, &repo, &t.name, (!empty).then_some(choice))?;
    Ok(old)
}

/// Saves the simulator of `holder`'s latest process of `t` as `t`'s template: stops that process,
/// clones the device (shut down) into `collie template <t>`, and releases the original. Code
/// `not_found` when `holder` has none.
pub(super) async fn save_template(
    d: &D,
    t: &Target,
    holder: &str,
    env: &HashMap<String, String>,
) -> Result<Value> {
    let (pid, lease) = {
        let mut st = d.lock();
        let p = st.procs.iter().rev().find(|p| {
            p.holder == holder && p.t.dir == t.dir && p.t.name == t.name && p.simulator.is_some()
        });
        let pid = p.map(|p| p.id.clone()).ok_or_else(|| {
            coded("not_found", format!("you hold no simulator of {}: run it first", t.name))
        })?;
        // Taken out of the process first, so stopping it doesn't retire the device.
        let lease = carry(&mut st, |pr| pr.id == pid, |l| l.simulator.is_some())
            .ok_or_else(|| coded("not_found", format!("{} holds no simulator", t.name)))?;
        // Free-standing dibs from here on: a daemon killed mid-save keeps the user's simulator
        // instead of retiring it with the run's leases; a successful save releases it.
        if let Some(l) = st.leases.held.iter_mut().find(|l| l.id == lease.id) {
            l.run = false;
        }
        st.leases.save();
        drop(st);
        (pid, lease)
    };
    drop(stop_where(d, |p| p.id == pid).await);
    let src = lease.simulator.clone().context("a simulator lease")?;
    let pf =
        eco::platform(&src.platform).with_context(|| format!("no platform {}", src.platform))?;
    let dev = eco::caller_developer_dir(&t.dir, env);
    // Named uniquely first and recorded, as `new_sim` does: a daemon killed mid-clone leaves a
    // device the next start finds by that name and deletes.
    let temp = format!("collie template creating {}-{}", std::process::id(), now_ms());
    {
        let mut st = d.lock();
        st.leases.pending.push(temp.clone());
        st.leases.save();
    }
    let (from, to, dv) = (src.clone(), temp.clone(), dev.clone());
    let cloned =
        tokio::task::spawn_blocking(move || pf.clone_device(&from, &to, dv.as_deref())).await;
    // Recorded in sims.json while still pending: a kill then leaves it found by either, and the
    // next start's sweep spares a pending device that sims.json stores as a template. The replaced
    // one is queued in `devices` first, so a kill can't orphan it either (the next start retires it
    // unless sims.json still stores it).
    let mut queued = None;
    let stored = match cloned.map_err(anyhow::Error::from).and_then(|r| r) {
        Ok(sim) => {
            let (path, tt, tm) = (d.dir.join("sims.json"), t.clone(), sim.clone());
            queued = tokio::task::spawn_blocking(move || {
                stored(&path, &tt).1.at("template").at("udid").as_str().map(String::from)
            })
            .await?;
            if let Some(u) = &queued {
                queue_retirement(d, u, false);
            }
            let save_path = d.dir.join("sims.json");
            let save_t = t.clone();
            tokio::task::spawn_blocking(move || store_template(&save_path, &save_t, Some(&tm)))
                .await?
                .map(|old| (sim, old))
        }
        Err(e) => Err(e),
    };
    {
        let mut st = d.lock();
        st.leases.pending.retain(|n| *n != temp);
        st.leases.save();
    }
    let (mut template, old) = match stored {
        Ok(stored) => stored,
        Err(e) => {
            // The user's prepared simulator stays theirs (free-standing since the carry), and the
            // template still stored is no longer queued, or every graceful stop would wait on it.
            let mut st = d.lock();
            if let Some(u) = &queued {
                st.leases.devices.retain(|x| x != u);
            }
            st.leases.save();
            drop(st);
            d.changed();
            let id = lease.id;
            bail!(
                "saving the template failed: {e:#}; your simulator is kept as dibs {id} (`collie \
                dibs release {id}` when done)"
            );
        }
    };
    if let Some(old) = old.filter(|o| o.udid != template.udid) {
        queue_retirement(d, &old.udid, true);
    }
    // Cosmetic: everything goes by UDID.
    let name = format!("collie template {}", t.name);
    let (udid, new_name, rename_dev) = (template.udid.clone(), name.clone(), dev);
    match tokio::task::spawn_blocking(move || pf.rename(&udid, &new_name, rename_dev.as_deref()))
        .await?
    {
        Ok(()) => {
            template.name = name;
            let (path, tt, tm) = (d.dir.join("sims.json"), t.clone(), template.clone());
            drop(
                tokio::task::spawn_blocking(move || store_template(&path, &tt, Some(&tm)))
                    .await??,
            );
        }
        Err(e) => elog!("warn: {e:#}"),
    }
    drop(drop_leases(d, |ls| ls.release(lease.id, now_ms())).await);
    Ok(json!({"target": t.name, "template": template}))
}

/// Queues simulator `udid` (a replaced or removed template) for deletion through `devices`, as
/// created devices are: with `now`, deleted right away; else recorded only, so a kill before the
/// caller's next step leaves it to the next start (which retires it unless sims.json still stores
/// it as a template).
pub(super) fn queue_retirement(d: &D, udid: &str, now: bool) {
    let mut st = d.lock();
    if !st.leases.devices.iter().any(|u| u == udid) {
        st.leases.devices.push(udid.into());
        st.leases.save();
    }
    if let (true, Some(tx)) = (now, &st.leases.retire) {
        drop(tx.send(udid.into()));
    }
}

/// The UDIDs `sims.json` (its parsed content) stores as templates; restarts never retire them.
pub(super) fn template_udids(sims: &Value) -> Vec<String> {
    let choices = sims
        .as_object()
        .into_iter()
        .flat_map(|m| m.values())
        .flat_map(|t| t.as_object().into_iter().flat_map(|m| m.values()));
    choices
        .filter_map(|c| c.at("template").at("udid").as_str().map(String::from))
        .collect()
}

/// `sim.template`: saves the simulator of `holder`'s latest run of `target` as its template
/// (`save_template`), or with `rm` drops the template.
pub(super) async fn template(
    d: &D,
    cwd: &Path,
    target: Option<&str>,
    holder: &str,
    p: &Value,
) -> Result<Value> {
    let name = target.context("missing target")?;
    let t = detect(cwd).await?.into_iter().find(|t| t.name == name);
    let t =
        t.ok_or_else(|| coded("not_found", format!("no target {name} in {}", cwd.display())))?;
    if !eco::get(&t.ecosystem)?.needs(&t).contains(&Resource::Simulator) {
        bail!(coded("bad_request", format!("{name} does not run on a simulator")));
    }
    // One save or removal at a time: interleaved queue-then-store steps could orphan a template.
    let _one = TEMPLATES.lock().await;
    if p["rm"] != true {
        let env = serde_json::from_value(p["env"].clone()).unwrap_or_default();
        return save_template(d, &t, holder, &env).await;
    }
    // Queued before it is dropped from sims.json, so a kill in between can't orphan the device.
    let (path, tt) = (d.dir.join("sims.json"), t.clone());
    if let Some(u) = tokio::task::spawn_blocking(move || {
        stored(&path, &tt).1.at("template").at("udid").as_str().map(String::from)
    })
    .await?
    {
        queue_retirement(d, &u, false);
    }
    let (drop_path, drop_t) = (d.dir.join("sims.json"), t.clone());
    if let Some(old) =
        tokio::task::spawn_blocking(move || store_template(&drop_path, &drop_t, None)).await??
    {
        queue_retirement(d, &old.udid, true);
    }
    Ok(json!({"target": t.name, "template": null}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builds::Slots;
    use crate::daemon::leases::{Lease, Leases};
    use crate::daemon::sim_devices::template_for;
    use crate::daemon::sims::next_choice;
    use crate::daemon::testkit::*;
    use crate::daemon::{Daemon, State};
    use crate::eco::SimKind;
    use std::collections::HashSet;
    use std::sync::{Arc, Mutex};
    use tokio::sync::{broadcast, mpsc};

    #[test]
    fn templates_are_cloned_only_for_their_kind_and_stored_beside_the_choice() {
        let tm = Sim {
            udid: "TMPL".into(),
            name: "collie template MyApp DEV".into(),
            device: "iPhone 17 Pro Max".into(),
            runtime: "iOS 26.5".into(),
            slim: None,
            platform: "ios".into(),
        };
        let kind = |device: &str, runtime: &str| SimKind {
            device: String::new(),
            device_name: device.into(),
            runtime: String::new(),
            runtime_name: runtime.into(),
        };
        assert_eq!(
            template_for(Some(&tm), &kind("iPhone 17 Pro Max", "iOS 26.5"))
                .map(|s| s.udid.as_str()),
            Some("TMPL")
        );
        assert!(
            template_for(Some(&tm), &kind("iPhone 17 Pro Max", "iOS 27.0")).is_none(),
            "another runtime: created fresh"
        );
        assert!(
            template_for(Some(&tm), &kind("iPhone 18 Pro", "iOS 26.5")).is_none(),
            "another device: created fresh"
        );
        assert!(template_for(None, &kind("iPhone 17 Pro Max", "iOS 26.5")).is_none());

        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/tmp/templates");
        drop(std::fs::remove_dir_all(&dir));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sims.json");
        let t = Target {
            name: "MyApp DEV".into(),
            ecosystem: "xcode".into(),
            dir: dir.clone(),
            kind: "app".into(),
            package: None,
            needs_port: false,
            port: None,
            cargo_target_dir: None,
            offload: None,
        };
        let (repo, _) = stored(&path, &t);
        store(
            &path,
            &repo,
            &t.name,
            Some(json!({"device": "d", "runtime": "r", "head": true})),
        )
        .unwrap();
        assert_eq!(store_template(&path, &t, Some(&tm)).unwrap(), None);
        let choice = stored(&path, &t).1;
        assert_eq!(
            (&choice["head"], &choice["template"]["udid"]),
            (&json!(true), &json!("TMPL")),
            "the choice stays"
        );
        assert_eq!(
            next_choice(&choice, &json!({"head": false}), None, None)["template"]["udid"],
            "TMPL",
            "sim.set keeps it"
        );
        let newer = Sim { udid: "TMPL2".into(), ..tm.clone() };
        assert_eq!(
            store_template(&path, &t, Some(&newer)).unwrap(),
            Some(tm.clone()),
            "saving again hands back the old one to delete"
        );
        assert_eq!(store_template(&path, &t, None).unwrap(), Some(newer));
        assert_eq!(stored(&path, &t).1, json!({"device": "d", "runtime": "r", "head": true}));
        store(&path, &repo, &t.name, None).unwrap();
        drop(store_template(&path, &t, Some(&tm)).unwrap());
        assert_eq!(store_template(&path, &t, None).unwrap().map(|s| s.udid), Some("TMPL".into()));
        assert_eq!(
            stored(&path, &t).1,
            Value::Null,
            "an entry that only held a template goes with it"
        );

        let file = || serde_json::from_slice::<Value>(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(file(), json!({}), "nor an empty repo entry");

        // A restart's sweep spares what sims.json stores as a template, even when queued in
        // devices.json for deletion (a kill between queueing a replaced template and storing the
        // new one).
        drop(store_template(&path, &t, Some(&tm)).unwrap());
        assert_eq!(template_udids(&file()), ["TMPL"]);
        std::fs::write(dir.join("devices.json"), r#"["RUN","TMPL"]"#).unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let ls = Leases::load(&dir, tx);
        assert_eq!(rx.try_recv().unwrap(), "RUN");
        assert!(rx.try_recv().is_err() && !ls.devices.contains(&"TMPL".to_owned()));
    }

    #[tokio::test]
    async fn a_failed_template_save_keeps_the_simulator_as_dibs() {
        let mut ls = Leases {
            retire: Some(mpsc::unbounded_channel().0),
            ..Default::default()
        };
        let id = ls.reserve();
        // No such device: `simctl clone` fails (as it does for a booted one) without touching any
        // simulator.
        let sim = Sim {
            udid: "00000000-0000-0000-0000-0000C0111E00".into(),
            name: "collie 1".into(),
            device: "iPhone 17 Pro Max".into(),
            runtime: "iOS 26.5".into(),
            slim: None,
            platform: "ios".into(),
        };
        let l = ls.grant(Lease {
            id,
            holder: "w1:p1".into(),
            simulator: Some(sim),
            run: true,
            ..Default::default()
        });
        let p = my_app("APP-1", vec![l.id], &l, true);
        let t = p.t.clone();
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/tmp/template-fail");
        drop(std::fs::remove_dir_all(&dir));
        std::fs::create_dir_all(&dir).unwrap();
        let d: D = Arc::new(Daemon {
            st: Mutex::new(State {
                procs: vec![p],
                leases: ls,
                stopping: false,
                writing: HashSet::new(),
                pruned_at: 0,
                slots: Slots::default(),
            }),
            tx: broadcast::channel(16).0,
            dir: dir.clone(),
            logs: dir.join("logs"),
            built: 0,
            wake: tokio::sync::Notify::default(),
        });
        let err = save_template(&d, &t, "w1:p1", &HashMap::new()).await.unwrap_err().to_string();
        assert!(err.contains(&format!("kept as dibs {id}")), "{err}");
        let st = d.lock();
        let kept = st.leases.held.iter().find(|x| x.id == id).expect("the lease stays");
        // Set at the carry (the failure path no longer touches it), so a kill mid-save keeps it as
        // dibs too.
        assert_eq!((kept.holder.as_str(), kept.run), ("w1:p1", false));
        assert!(
            st.leases.pending.is_empty() && st.procs.is_empty(),
            "the process was stopped, the pending name dropped"
        );
        drop(st);
        assert!(!dir.join("sims.json").exists(), "nothing stored");
    }
}

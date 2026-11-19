use super::exec::stop_where;
use super::leases::{Lease, drop_leases};
use super::run::carry;
use super::{D, coded, detect, now_ms, repo_of};
use crate::eco::{self, Level, Platform, Resource, Sim, SimKind, Target};
use anyhow::{Context as _, Result, bail};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio::time::sleep;

/// `t`'s repo key in `sims.json`, and its stored choice there (`{"device": id, "runtime": id,
/// "head": bool}`, just `{"head": bool}` before a kind is picked, or null; plus `"physical": udid`
/// while a physical device is chosen).
pub(super) fn stored(path: &Path, t: &Target) -> (String, Value) {
    let repo = repo_of(&t.dir);
    let all: Value = std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    let choice = all[&repo][&t.name].clone();
    (repo, choice)
}

/// Held across `sim.set`'s read of a choice and its write back, so concurrent sets don't lose each
/// other's change.
pub(super) static SIMS: Mutex<()> = Mutex::new(());

/// Held across a whole `sim.template` save or removal, which awaits simctl, hence a tokio one.
pub(super) static TEMPLATES: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub(super) fn store(path: &Path, repo: &str, target: &str, choice: Option<Value>) -> Result<()> {
    let mut all: Value = std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    match choice {
        Some(c) => all[repo][target] = c,
        None => drop(all[repo].as_object_mut().map(|m| m.remove(target))),
    }
    if all[repo].as_object().is_some_and(serde_json::Map::is_empty) {
        all.as_object_mut().map(|m| m.remove(repo));
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(&all)?)?;
    Ok(std::fs::rename(&tmp, path)?)
}

/// What `sim.set` stores: `head`, plus the kind only once one has been picked, so `--head` alone
/// keeps following the default kind; plus `physical` (the UDID `sim.set` resolved, else the stored
/// one unless a kind is picked now). The kind is kept while a device is chosen, so switching back
/// restores it. `k` is the kind resolved from `p`'s device or runtime; needed only when `p` picks
/// one. `slim` (`p`'s `"on"`, `"off"` or an except list) is kept likewise.
pub(super) fn next_choice(
    choice: &Value,
    p: &Value,
    k: Option<&SimKind>,
    physical: Option<&str>,
) -> Value {
    let head = p["head"].as_bool().unwrap_or_else(|| choice["head"] == true);
    let picked = p["device"].is_string() || p["runtime"].is_string();
    let mut next = match (picked.then_some(k).flatten(), choice["device"].is_string()) {
        (Some(k), _) => json!({"device": k.device, "runtime": k.runtime, "head": head}),
        (None, true) => {
            json!({"device": choice["device"], "runtime": choice["runtime"], "head": head})
        }
        (None, false) => json!({"head": head}),
    };
    if let Some(u) = physical.or_else(|| choice["physical"].as_str().filter(|_| !picked)) {
        next["physical"] = u.into();
    }
    // The template outlives any change of kind: a run of another kind just doesn't clone it.
    if choice["template"].is_object() {
        next["template"] = choice["template"].clone();
    }
    let slim = next_slim(choice, p);
    if !slim.is_null() {
        next["slim"] = slim;
    }
    next
}

/// The slim setting `sim.set` stores: `p`'s (`"off"`: none), else the stored one.
pub(super) fn next_slim(choice: &Value, p: &Value) -> Value {
    match p["slim"].as_str() {
        Some("off") => Value::Null,
        Some(set) => json!(except_list(set)),
        None => choice["slim"].clone(),
    }
}

/// An except list as typed (`on`: none, `icloud,web`), sorted so equal settings compare equal.
pub(super) fn except_list(set: &str) -> Vec<String> {
    let mut l: Vec<String> = set
        .split(',')
        .map(str::trim)
        .filter(|c| !c.is_empty() && *c != "on")
        .map(String::from)
        .collect();
    l.sort();
    l.dedup();
    l
}

/// A run's slim setting: its own `slim` param (`false`: stock; an array: slim but for those
/// categories) over the target's stored one; stock with neither. On a physical device a stored
/// setting just doesn't apply, and a param is `bad_request`: simslim is simulator-only.
pub(super) fn slim_for(
    param: &Value,
    stored: &Value,
    physical: bool,
) -> Result<Option<Vec<String>>> {
    if physical {
        if !param.is_null() {
            bail!(coded(
                "bad_request",
                "simslim is simulator-only: --slim and --stock don't apply to a physical device"
            ));
        }
        return Ok(None);
    }
    let v = if param.is_null() { stored } else { param };
    let list = v
        .as_array()
        .map(|a| a.iter().map(|c| c.as_str().map(String::from)).collect::<Option<Vec<_>>>());
    match (v, list) {
        (Value::Null | Value::Bool(false), _) => Ok(None),
        (_, Some(Some(mut l))) => {
            l.sort();
            l.dedup();
            Ok(Some(l))
        }
        _ => bail!(coded(
            "bad_request",
            format!(
                "slim is {v}: it takes false (stock) or an array of categories to keep ([]: slim \
                 everything)"
            )
        )),
    }
}

/// Checks an except list against the categories simslim knows; code `bad_request` naming them for
/// an unknown one, `simslim_missing` when it isn't installed.
pub(super) fn check_slim(pf: &dyn Platform, except: &[String]) -> Result<()> {
    let known = pf.slim_categories()?;
    if let Some(bad) = except.iter().find(|c| !known.contains(c)) {
        bail!(coded(
            "bad_request",
            format!("no simslim category {bad}; there are: {}", known.join(", "))
        ));
    }
    Ok(())
}

/// `targets`' and `sim.set`'s `physical`: the chosen device as `sims` lists it, or a stand-in when
/// it isn't listed.
pub(super) fn physical_json(list: &[eco::Physical], udid: &str) -> Value {
    list.iter()
        .find(|d| d.udid == udid)
        .map_or_else(|| json!({"udid": udid, "name": udid, "state": "unavailable"}), |d| json!(d))
}

/// `targets`' `sim`: the kind a run without overrides uses. Names fall back to ids when it isn't
/// installed.
pub(super) fn sim_json(pf: &dyn Platform, rts: &Result<Vec<Value>>, choice: &Value) -> Value {
    match rts.as_ref().map(|r| pf.resolve(r, choice, None, None)) {
        Ok(Ok(k)) => {
            let mut v = json!(k);
            v["default"] = choice["device"].is_null().into();
            v["installed"] = true.into();
            v["head"] = (choice["head"] == true).into();
            v["template"] = choice["template"].is_object().into();
            v["slim"] = choice["slim"].clone();
            v
        }
        _ if choice["device"].is_null() => Value::Null,
        _ => {
            let (dev, rt, head, template) = (
                &choice["device"],
                &choice["runtime"],
                choice["head"] == true,
                choice["template"].is_object(),
            );
            json!({
                "device": dev, "device_name": dev, "runtime": rt, "runtime_name": rt,
                "default": false, "installed": false, "head": head, "template": template,
                "slim": choice["slim"]
            })
        }
    }
}

/// Where a run of `t` goes: the stored physical device (checked ready) unless the run overrides the
/// simulator kind, else the simulator kind (the overrides, else the stored choice, else the
/// default) and whether it shows. Also the target's template, for a new simulator to clone.
pub(super) async fn destination(
    d: &D,
    pf: &'static dyn Platform,
    t: &Target,
    device: Option<&str>,
    runtime: Option<&str>,
    dev: Option<String>,
) -> Result<(Option<SimKind>, Option<Sim>, bool, Option<Sim>)> {
    let (path, t, device, runtime) = (
        d.dir.join("sims.json"),
        t.clone(),
        device.map(String::from),
        runtime.map(String::from),
    );
    tokio::task::spawn_blocking(move || {
        let choice = stored(&path, &t).1;
        if let (Some(u), None, None) = (choice["physical"].as_str(), &device, &runtime) {
            return Ok((
                None,
                Some(pf.find_physical(&pf.physical_devices()?, u, true)?.sim()),
                false,
                None,
            ));
        }
        let kind = pf.resolve(
            &pf.runtimes(dev.as_deref())?,
            &choice,
            device.as_deref(),
            runtime.as_deref(),
        )?;
        Ok((
            Some(kind),
            None,
            choice["head"] == true,
            serde_json::from_value(choice["template"].clone()).ok(),
        ))
    })
    .await?
}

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
        st.leases.creating += 1;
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
        st.leases.creating -= 1;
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
fn template_for<'a>(template: Option<&'a Sim>, kind: &SimKind) -> Option<&'a Sim> {
    template.filter(|s| s.device == kind.device_name && s.runtime == kind.runtime_name)
}

/// Records `template` (None: none) as `t`'s in `sims.json`, keeping the rest of its stored choice;
/// returns the one it replaces, whose device the caller deletes.
pub(super) fn store_template(
    path: &Path,
    t: &Target,
    template: Option<&Sim>,
) -> Result<Option<Sim>> {
    let _sims = SIMS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let (repo, mut choice) = stored(path, t);
    let old = serde_json::from_value(choice["template"].clone()).ok();
    match template {
        Some(s) => choice["template"] = json!(s),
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
    stop_where(d, |p| p.id == pid).await;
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
                stored(&path, &tt).1["template"]["udid"].as_str().map(String::from)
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
            tokio::task::spawn_blocking(move || store_template(&path, &tt, Some(&tm))).await??;
        }
        Err(e) => elog!("warn: {e:#}"),
    }
    drop_leases(d, |ls| ls.release(lease.id, now_ms())).await;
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
        .filter_map(|c| c["template"]["udid"].as_str().map(String::from))
        .collect()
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
    let deadline = Instant::now() + Duration::from_secs(15);
    while d.lock().leases.retiring() && Instant::now() < deadline {
        sleep(Duration::from_millis(100)).await;
    }
}

/// `targets`: the targets in `cwd`, each with what it needs and, unless `p["sims"]` is false, its
/// simulator choice.
pub(super) async fn targets(d: &D, cwd: &Path, p: &Value) -> Result<Value> {
    let ts = detect(cwd).await?;
    let path = d.dir.join("sims.json");
    let sims = p["sims"] != false;
    let ts = tokio::task::spawn_blocking(move || {
        // Each platform's lists, read once.
        let (mut rts, mut phys) = (HashMap::new(), HashMap::new());
        let ts: Vec<Value> = ts
            .iter()
            .map(|t| {
                let e = eco::get(&t.ecosystem);
                let needs = e.needs(t);
                let mut v = json!(t);
                if let (true, true, Some(pf)) =
                    (sims, needs.contains(&Resource::Simulator), e.platform())
                {
                    let choice = stored(&path, t).1;
                    v["sim"] = sim_json(
                        pf,
                        rts.entry(pf.id()).or_insert_with(|| pf.runtimes(None)),
                        &choice,
                    );
                    if let Some(u) = choice["physical"].as_str() {
                        v["sim"]["physical"] = physical_json(
                            phys.entry(pf.id())
                                .or_insert_with(|| pf.physical_devices().unwrap_or_default()),
                            u,
                        );
                    }
                }
                v["needs"] = json!(needs);
                v
            })
            .collect();
        ts
    });
    Ok(json!({"targets": ts.await?}))
}

/// `sims`: the simulator runtimes and kinds, the physical devices, and every stored template.
pub(super) async fn sims(d: &D) -> Result<Value> {
    let path = d.dir.join("sims.json");
    let sims = tokio::task::spawn_blocking(move || {
        // iOS's lists, in iOS's shape; a second platform would give `sims` a `platform` param.
        let pf = &eco::Ios;
        let mut v = eco::sims_json(&pf.runtimes(None)?);
        match pf.physical_devices() {
            Ok(ds) => v["physical"] = json!(ds),
            Err(e) => {
                (v["physical"], v["physical_error"]) = (json!([]), format!("{e:#}").into());
            }
        }
        let all: Value = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let mut templates = vec![];
        for (repo, targets) in all.as_object().into_iter().flatten() {
            for (target, choice) in targets
                .as_object()
                .into_iter()
                .flatten()
                .filter(|(_, c)| c["template"].is_object())
            {
                let mut tm = choice["template"].clone();
                (tm["repo"], tm["target"]) = (repo.as_str().into(), target.as_str().into());
                templates.push(tm);
            }
        }
        v["templates"] = templates.into();
        Ok::<_, anyhow::Error>(v)
    });
    sims.await?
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
    if !eco::get(&t.ecosystem).needs(&t).contains(&Resource::Simulator) {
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
        stored(&path, &tt).1["template"]["udid"].as_str().map(String::from)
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

/// `sim.set`: stores `target`'s simulator choice (kind, physical device, head, slim, or `reset`).
pub(super) async fn set_sim(d: &D, cwd: &Path, target: Option<&str>, p: &Value) -> Result<Value> {
    let name = target.context("missing target")?;
    let t = detect(cwd).await?.into_iter().find(|t| t.name == name);
    let t =
        t.ok_or_else(|| coded("not_found", format!("no target {name} in {}", cwd.display())))?;
    let e = eco::get(&t.ecosystem);
    let (true, Some(pf)) = (e.needs(&t).contains(&Resource::Simulator), e.platform()) else {
        bail!(coded("bad_request", format!("{name} does not run on a simulator")));
    };
    if p["physical"].is_string()
        && (p["device"].is_string() || p["runtime"].is_string() || p["reset"] == true)
    {
        bail!(coded(
            "bad_request",
            "physical picks a device instead of a simulator kind: pass it alone"
        ));
    }
    if let Some(set) = p["slim"].as_str() {
        if p["physical"].is_string() {
            bail!(coded(
                "bad_request",
                "simslim is simulator-only: --slim doesn't go with --physical"
            ));
        }
        if set != "off" {
            let except = except_list(set);
            tokio::task::spawn_blocking(move || check_slim(pf, &except)).await??;
        }
    }
    let (path, p) = (d.dir.join("sims.json"), p.clone());
    let set = tokio::task::spawn_blocking(move || {
        // Resolved only when a kind is picked, so choosing a physical device needs no simulator
        // runtime.
        let rts = pf.runtimes(None);
        let mut list = None;
        let physical = match p["physical"].as_str() {
            Some(wanted) => Some(
                pf.find_physical(list.insert(pf.physical_devices()?), wanted, false)?
                    .udid
                    .clone(),
            ),
            None => None,
        };
        let _sims = SIMS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let (repo, choice) = stored(&path, &t);
        let next = if p["reset"] == true {
            // Back to the default kind; the template (`sims template --rm` deletes it) and slim
            // stay, unless this call sets slim too.
            let mut kept = serde_json::Map::new();
            for (k, v) in [
                ("template", choice["template"].clone()),
                ("slim", next_slim(&choice, &p)),
            ] {
                if !v.is_null() {
                    kept.insert(k.into(), v);
                }
            }
            let kept = (!kept.is_empty()).then_some(Value::Object(kept));
            store(&path, &repo, &t.name, kept.clone())?;
            kept.unwrap_or(Value::Null)
        } else {
            let picked = match (p["device"].as_str(), p["runtime"].as_str(), &rts) {
                (None, None, _) => None,
                (dev, rt, Ok(rts)) => Some(pf.resolve(rts, &choice, dev, rt)?),
                (_, _, Err(err)) => bail!(coded("no_xcode", format!("{err:#}"))),
            };
            let next = next_choice(&choice, &p, picked.as_ref(), physical.as_deref());
            store(&path, &repo, &t.name, Some(next.clone()))?;
            next
        };
        let mut sim = sim_json(pf, &rts, &next);
        if let Some(u) = next["physical"].as_str() {
            sim["physical"] = physical_json(
                &list.take().unwrap_or_else(|| pf.physical_devices().unwrap_or_default()),
                u,
            );
        }
        Ok::<_, anyhow::Error>(json!({"target": t.name, "sim": sim}))
    });
    set.await?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builds::Slots;
    use crate::daemon::leases::Leases;
    use crate::daemon::run::sim_fits;
    use crate::daemon::testkit::*;
    use crate::daemon::{Coded, Daemon, State};
    use std::collections::HashSet;
    use std::sync::Arc;
    use tokio::sync::broadcast;

    #[test]
    fn head_alone_keeps_following_the_default_kind() {
        let iphone = |id: &str| json!({"identifier": id, "name": id, "productFamily": "iPhone"});
        let rt = |v: &str, devices: Vec<Value>| {
            json!({
                "identifier": v, "name": v, "version": v, "supportedDeviceTypes": devices
            })
        };
        let rts = vec![rt("27.0", vec![iphone("18 Pro"), iphone("17 Pro")])];
        let k = eco::resolve(&rts, &Value::Null, None, None).unwrap();
        let next = next_choice(&Value::Null, &json!({"head": true}), Some(&k), None);
        assert_eq!(next, json!({"head": true}));
        let v = sim_json(&eco::Ios, &Ok(rts.clone()), &next);
        assert_eq!(
            (&v["default"], &v["head"], &v["device_name"]),
            (&json!(true), &json!(true), &json!("18 Pro"))
        );
        // A newer runtime installed later becomes the kind, since nothing was pinned.
        let newer = vec![rt("28.0", vec![iphone("19 Pro")]), rts[0].clone()];
        assert_eq!(sim_json(&eco::Ios, &Ok(newer), &next)["device_name"], "19 Pro");
        let picked = eco::resolve(&rts, &next, Some("17 Pro"), None).unwrap();
        let next = next_choice(&next, &json!({"device": "17 Pro"}), Some(&picked), None);
        assert_eq!(next, json!({"device": "17 Pro", "runtime": "27.0", "head": true}));
        assert_eq!(sim_json(&eco::Ios, &Ok(rts), &next)["default"], false);
    }

    #[test]
    fn a_runs_slim_flag_beats_the_stored_setting_and_carry_keeps_to_it() {
        let some = |v: &[&str]| Some(v.iter().map(ToString::to_string).collect::<Vec<_>>());
        let code = |r: Result<Option<Vec<String>>>| {
            r.unwrap_err().downcast_ref::<Coded>().unwrap().0.clone()
        };
        assert_eq!(slim_for(&Value::Null, &Value::Null, false).unwrap(), None, "neither: stock");
        assert_eq!(
            slim_for(&Value::Null, &json!(["web", "icloud"]), false).unwrap(),
            some(&["icloud", "web"]),
            "the stored one"
        );
        assert_eq!(
            slim_for(&json!(false), &json!([]), false).unwrap(),
            None,
            "--stock over a stored slim"
        );
        assert_eq!(
            slim_for(&json!(["store"]), &Value::Null, false).unwrap(),
            some(&["store"]),
            "--slim=store over stock"
        );
        assert_eq!(
            slim_for(&Value::Null, &json!([]), true).unwrap(),
            None,
            "a physical device: the stored one doesn't apply"
        );
        assert_eq!(
            code(slim_for(&json!([]), &Value::Null, true)),
            "bad_request",
            "nor does a flag"
        );
        // Stored, beside head: set, kept, changed, removed.
        let next = next_choice(&json!({"head": true}), &json!({"slim": "web,icloud"}), None, None);
        assert_eq!(next, json!({"head": true, "slim": ["icloud", "web"]}));
        assert_eq!(
            next_choice(&next, &json!({"head": false}), None, None)["slim"],
            json!(["icloud", "web"])
        );
        assert_eq!(next_choice(&next, &json!({"slim": "on"}), None, None)["slim"], json!([]));
        assert!(next_choice(&next, &json!({"slim": "off"}), None, None)["slim"].is_null());
        // `--reset` keeps the stored setting unless it sets one too.
        assert_eq!(next_slim(&next, &json!({"reset": true})), json!(["icloud", "web"]));
        assert!(next_slim(&next, &json!({"reset": true, "slim": "off"})).is_null());
        assert_eq!(next_slim(&next, &json!({"reset": true, "slim": "store"})), json!(["store"]));
        // Anything but null, false or an array of category ids is refused, not read as stock.
        for bad in [json!(true), json!("on"), json!([1]), json!({})] {
            assert_eq!(code(slim_for(&bad, &Value::Null, false)), "bad_request", "{bad}");
        }
        let iphone = json!({"identifier": "17 Pro", "name": "17 Pro", "productFamily": "iPhone"});
        let rts = vec![json!({
            "identifier": "27.0", "name": "iOS 27.0", "version": "27.0",
            "supportedDeviceTypes": [iphone]
        })];
        assert_eq!(sim_json(&eco::Ios, &Ok(rts), &next)["slim"], json!(["icloud", "web"]));
        // A re-run keeps a device only with the same setting, and never a no-reboot slim one
        // (before iOS 18.5).
        let mut ls = Leases::default();
        let mut lease = |runtime: &str, slim: Option<Vec<String>>| {
            let id = ls.reserve();
            let sim = Sim {
                udid: format!("U{id}"),
                name: format!("collie {id}"),
                device: "iPhone 17 Pro".into(),
                runtime: runtime.into(),
                slim,
                platform: "ios".into(),
            };
            ls.grant(Lease {
                id,
                holder: "w1:p1".into(),
                simulator: Some(sim),
                run: true,
                ..Default::default()
            })
        };
        let (slim27, stock27, slim18) = (
            lease("iOS 27.0", some(&[])),
            lease("iOS 27.0", None),
            lease("iOS 18.0", some(&[])),
        );
        let k27 = kind("iPhone 17 Pro");
        let k18 = SimKind {
            runtime_name: "iOS 18.0".into(),
            ..k27.clone()
        };
        assert!(
            sim_fits(&k27, some(&[]).as_deref())(&slim27)
                && !sim_fits(&k27, some(&[]).as_deref())(&stock27)
        );
        assert!(!sim_fits(&k27, None)(&slim27) && sim_fits(&k27, None)(&stock27));
        assert!(!sim_fits(&k27, some(&["web"]).as_deref())(&slim27), "another except list");
        assert!(!sim_fits(&k18, some(&[]).as_deref())(&slim18), "may have rebooted stock");
    }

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
        store_template(&path, &t, Some(&tm)).unwrap();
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
        store_template(&path, &t, Some(&tm)).unwrap();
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

    #[test]
    fn physical_choice_round_trips_and_a_kind_clears_it() {
        let iphone = |id: &str| json!({"identifier": id, "name": id, "productFamily": "iPhone"});
        let rts = vec![json!({
            "identifier": "27.0", "name": "27.0", "version": "27.0",
            "supportedDeviceTypes": [iphone("18 Pro"), iphone("17 Pro")]
        })];
        let picked = json!({"device": "17 Pro", "runtime": "27.0", "head": true});
        // Choosing a device resolves no kind: sim.set does it without a runtime installed.
        let next = next_choice(&picked, &json!({"physical": "Test iPhone"}), None, Some("U"));
        assert_eq!(
            next,
            json!({"device": "17 Pro", "runtime": "27.0", "head": true, "physical": "U"}),
            "the simulator kind is kept"
        );
        assert_eq!(
            next_choice(&next, &json!({"head": false}), None, None)["physical"],
            "U",
            "head leaves it"
        );
        let k = eco::resolve(&rts, &next, None, Some("27.0")).unwrap();
        assert_eq!(
            next_choice(&next, &json!({"runtime": "27.0"}), Some(&k), None),
            json!({"device": "17 Pro", "runtime": "27.0", "head": true})
        );
        let alone = next_choice(&Value::Null, &json!({"physical": "Test iPhone"}), None, Some("U"));
        assert_eq!(alone, json!({"head": false, "physical": "U"}));
        assert_eq!(
            sim_json(&eco::Ios, &Err(anyhow::anyhow!("no runtimes")), &alone),
            Value::Null,
            "sim.set then answers with just `physical`"
        );
        let ds = [eco::Physical {
            udid: "U".into(),
            name: "Test iPhone".into(),
            model: "iPhone 13 Pro".into(),
            os: "iOS 27.0".into(),
            state: "connected".into(),
            developer_mode: true,
            paired: true,
        }];
        assert_eq!(physical_json(&ds, "U")["model"], "iPhone 13 Pro");
        assert_eq!(
            physical_json(&[], "U"),
            json!({"udid": "U", "name": "U", "state": "unavailable"})
        );
    }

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
        d.lock().leases.release(l.id, 0);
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

use super::pins;
use super::{At as _, Shared, coded, detect, repo_of};
use crate::eco::{self, Platform, Resource, Sim, SimKind, Target};
use anyhow::{Context as _, Result, bail};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::fs;
use std::path::Path;
use std::sync::Mutex;
use std::sync::PoisonError;
use tokio::task;

/// `target`'s repo key in `sims.json`, and its stored choice there (`{"device": id, "runtime": id,
/// "head": bool}`, just `{"head": bool}` before a kind is picked, or null; plus `"physical": udid`
/// while a physical device is chosen).
pub(super) fn stored(path: &Path, target: &Target) -> (String, Value) {
    let repo = repo_of(&target.dir);
    let all: Value = fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    let choice = all.at(&repo).at(&target.name).clone();
    (repo, choice)
}

/// Whether a run with `run`'s `params` goes to the physical device stored in `choice`: one is
/// stored and the run doesn't trade it for a simulator (`--device`/`--runtime`).
pub(super) fn on_stored_physical(params: &Value, choice: &Value) -> bool {
    choice["physical"].is_string() && params["device"].is_null() && params["runtime"].is_null()
}

/// Held across `sim.set`'s read of a choice and its write back, so concurrent sets don't lose each
/// other's change.
pub(super) static SIMS: Mutex<()> = Mutex::new(());

pub(super) fn store(path: &Path, repo: &str, target: &str, choice: Option<Value>) -> Result<()> {
    let mut all: Value = fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    match choice {
        Some(picked) => *all.at_mut(repo).at_mut(target) = picked,
        None => drop(all.at_mut(repo).as_object_mut().map(|map| map.remove(target))),
    }
    if all.at(repo).as_object().is_some_and(serde_json::Map::is_empty) {
        drop(all.as_object_mut().map(|map| map.remove(repo)));
    }
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, serde_json::to_vec_pretty(&all)?)?;
    Ok(fs::rename(&tmp, path)?)
}

/// What `sim.set` stores: `head`, plus the kind only once one has been picked, so `--head` alone
/// keeps following the default kind; plus `physical` (the UDID `sim.set` resolved, else the stored
/// one unless a kind is picked now). The kind is kept while a device is chosen, so switching back
/// restores it. `kind` is the kind resolved from `params`'s device or runtime; needed only when
/// `params` picks one. `slim` (`params`'s `"on"`, `"off"` or an except list) is kept likewise.
pub(super) fn next_choice(
    choice: &Value,
    params: &Value,
    kind: Option<&SimKind>,
    physical: Option<&str>,
) -> Value {
    let head = params["head"].as_bool().unwrap_or_else(|| choice["head"] == true);
    let picked = params["device"].is_string() || params["runtime"].is_string();
    let mut next = match (picked.then_some(kind).flatten(), choice["device"].is_string()) {
        (Some(picked_kind), _) => {
            json!({"device": picked_kind.device, "runtime": picked_kind.runtime, "head": head})
        }
        (None, true) => {
            json!({"device": choice["device"], "runtime": choice["runtime"], "head": head})
        }
        (None, false) => json!({"head": head}),
    };
    if let Some(udid) = physical.or_else(|| choice["physical"].as_str().filter(|_| !picked)) {
        *next.at_mut("physical") = udid.into();
    }
    // The template outlives any change of kind: a run of another kind just doesn't clone it.
    if choice["template"].is_object() {
        *next.at_mut("template") = choice["template"].clone();
    }
    let slim = next_slim(choice, params);
    if !slim.is_null() {
        *next.at_mut("slim") = slim;
    }
    next
}

/// The slim setting `sim.set` stores: `params`'s (`"off"`: none), else the stored one.
pub(super) fn next_slim(choice: &Value, params: &Value) -> Value {
    match params["slim"].as_str() {
        Some("off") => Value::Null,
        Some(set) => json!(except_list(set)),
        None => choice["slim"].clone(),
    }
}

/// An except list as typed (`on`: none, `icloud,web`), sorted so equal settings compare equal.
pub(super) fn except_list(set: &str) -> Vec<String> {
    let mut list: Vec<String> = set
        .split(',')
        .map(str::trim)
        .filter(|category| !category.is_empty() && *category != "on")
        .map(String::from)
        .collect();
    list.sort();
    list.dedup();
    list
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
    let chosen = if param.is_null() { stored } else { param };
    let parsed = chosen.as_array().map(|list| {
        list.iter()
            .map(|category| category.as_str().map(String::from))
            .collect::<Option<Vec<_>>>()
    });
    match (chosen, parsed) {
        (Value::Null | Value::Bool(false), _) => Ok(None),
        (_, Some(Some(mut list))) => {
            list.sort();
            list.dedup();
            Ok(Some(list))
        }
        _ => bail!(coded(
            "bad_request",
            format!(
                "slim is {chosen}: it takes false (stock) or an array of categories to keep \
                ([]: slim everything)"
            )
        )),
    }
}

/// Checks an except list against the categories simslim knows; code `bad_request` naming them for
/// an unknown one, `simslim_missing` when it isn't installed.
pub(super) fn check_slim(pf: &dyn Platform, except: &[String]) -> Result<()> {
    let known = pf.slim_categories()?;
    if let Some(bad) = except.iter().find(|category| !known.contains(category)) {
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
    list.iter().find(|device| device.udid == udid).map_or_else(
        || json!({"udid": udid, "name": udid, "state": "unavailable"}),
        |device| json!(device),
    )
}

/// `targets`' `sim`: the kind a run without overrides uses. Names fall back to ids when it isn't
/// installed.
pub(super) fn sim_json(pf: &dyn Platform, rts: &Result<Vec<Value>>, choice: &Value) -> Value {
    match rts.as_ref().map(|runtimes| pf.resolve(runtimes, choice, None, None)) {
        Ok(Ok(kind)) => {
            let mut shown = json!(kind);
            *shown.at_mut("default") = choice["device"].is_null().into();
            *shown.at_mut("installed") = true.into();
            *shown.at_mut("head") = (choice["head"] == true).into();
            *shown.at_mut("template") = choice["template"].is_object().into();
            *shown.at_mut("slim") = choice["slim"].clone();
            shown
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

/// Where a run of `target` goes: the stored physical device (checked ready) unless the run
/// overrides the simulator kind, else the simulator kind (the overrides, else the stored choice,
/// else the default) and whether it shows. Also the target's template, for a new simulator to
/// clone.
pub(super) async fn destination(
    daemon: &Shared,
    pf: &'static dyn Platform,
    target: &Target,
    device: Option<&str>,
    runtime: Option<&str>,
    dev: Option<String>,
) -> Result<(Option<SimKind>, Option<Sim>, bool, Option<Sim>)> {
    let (path, target_owned, device_owned, runtime_owned) = (
        daemon.dir.join("sims.json"),
        target.clone(),
        device.map(String::from),
        runtime.map(String::from),
    );
    task::spawn_blocking(move || {
        let choice = stored(&path, &target_owned).1;
        if let (Some(udid), None, None) =
            (choice.at("physical").as_str(), &device_owned, &runtime_owned)
        {
            return Ok((
                None,
                Some(pf.find_physical(&pf.physical_devices()?, udid, true)?.sim()),
                false,
                None,
            ));
        }
        let kind = pf.resolve(
            &pf.runtimes(dev.as_deref())?,
            &choice,
            device_owned.as_deref(),
            runtime_owned.as_deref(),
        )?;
        Ok((
            Some(kind),
            None,
            choice.at("head") == true,
            serde_json::from_value(choice.at("template").clone()).ok(),
        ))
    })
    .await?
}

/// `targets`: the targets in `cwd`, each with what it needs, whether it is pinned, the profiles its
/// `collie.toml` defines and, unless `params["sims"]` is false, its simulator choice.
pub(super) async fn targets(daemon: &Shared, cwd: &Path, params: &Value) -> Result<Value> {
    let detected = detect(cwd).await?;
    let path = daemon.dir.join("sims.json");
    let sims = params["sims"] != false;
    let pins_path = daemon.dir.join("pins.json");
    let ts = task::spawn_blocking(move || {
        let pinned = pins::read(&pins_path).unwrap_or_default();
        // Each folder's place in `pins.json`, asked of git once and only when something is pinned.
        let mut places = HashMap::new();
        // Each platform's lists, read once.
        let (mut rts, mut phys) = (HashMap::new(), HashMap::new());
        // Each collie.toml's profile names, read once.
        let mut profiles = HashMap::new();
        detected
            .iter()
            .map(|target| {
                let ecosystem = eco::get(&target.ecosystem)?;
                let needs = ecosystem.needs(target);
                let mut shown = json!(target);
                if let (true, true, Some(pf)) =
                    (sims, needs.contains(&Resource::Simulator), ecosystem.platform())
                {
                    let choice = stored(&path, target).1;
                    *shown.at_mut("sim") = sim_json(
                        pf,
                        rts.entry(pf.id()).or_insert_with(|| pf.runtimes(None)),
                        &choice,
                    );
                    if let Some(udid) = choice.at("physical").as_str() {
                        *shown.at_mut("sim").at_mut("physical") = physical_json(
                            phys.entry(pf.id())
                                .or_insert_with(|| pf.physical_devices().unwrap_or_default()),
                            udid,
                        );
                    }
                }
                *shown.at_mut("needs") = json!(needs);
                *shown.at_mut("pinned") = (!pinned.is_empty() && {
                    let (repo, folder) = places
                        .entry(target.dir.clone())
                        .or_insert_with(|| pins::place(&target.dir));
                    pinned
                        .get(repo)
                        .and_then(|folders| folders.get(folder))
                        .is_some_and(|names| names.contains(&target.name))
                })
                .into();
                let names = match profiles.entry(target.dir.clone()) {
                    Entry::Occupied(known) => known.into_mut(),
                    Entry::Vacant(slot) => slot.insert(
                        eco::profiles_of(&target.dir)?.into_keys().collect::<Vec<String>>(),
                    ),
                };
                if !names.is_empty() {
                    *shown.at_mut("profiles") = json!(names);
                }
                Ok(shown)
            })
            .collect::<Result<Vec<_>>>()
    });
    Ok(json!({"targets": ts.await??}))
}

/// `sims`: the simulator runtimes and kinds, the physical devices, and every stored template.
pub(super) async fn sims(daemon: &Shared) -> Result<Value> {
    let path = daemon.dir.join("sims.json");
    let sims = task::spawn_blocking(move || {
        // iOS's lists, in iOS's shape; a second platform would give `sims` a `platform` param.
        let pf = &eco::Ios;
        let mut sims = eco::sims_json(&pf.runtimes(None)?);
        match pf.physical_devices() {
            Ok(ds) => *sims.at_mut("physical") = json!(ds),
            Err(err) => {
                *sims.at_mut("physical") = json!([]);
                *sims.at_mut("physical_error") = format!("{err:#}").into();
            }
        }
        let all: Value = fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        let mut templates = vec![];
        for (repo, targets) in all.as_object().into_iter().flatten() {
            for (target, choice) in targets
                .as_object()
                .into_iter()
                .flatten()
                .filter(|(_, choice)| choice["template"].is_object())
            {
                let mut tm = choice["template"].clone();
                *tm.at_mut("repo") = repo.as_str().into();
                *tm.at_mut("target") = target.as_str().into();
                templates.push(tm);
            }
        }
        *sims.at_mut("templates") = templates.into();
        Ok::<_, anyhow::Error>(sims)
    });
    sims.await?
}

/// `sim.set`: stores `target`'s simulator choice (kind, physical device, head, slim, or `reset`).
pub(super) async fn set_sim(
    daemon: &Shared,
    cwd: &Path,
    target_name: Option<&str>,
    params: &Value,
) -> Result<Value> {
    let name = target_name.context("missing target")?;
    let found = detect(cwd).await?.into_iter().find(|candidate| candidate.name == name);
    let target = found
        .ok_or_else(|| coded("not_found", format!("no target {name} in {}", cwd.display())))?;
    let ecosystem = eco::get(&target.ecosystem)?;
    let (true, Some(pf)) =
        (ecosystem.needs(&target).contains(&Resource::Simulator), ecosystem.platform())
    else {
        bail!(coded("bad_request", format!("{name} does not run on a simulator")));
    };
    if params.at("physical").is_string()
        && (params.at("device").is_string()
            || params.at("runtime").is_string()
            || params.at("reset") == true)
    {
        bail!(coded(
            "bad_request",
            "physical picks a device instead of a simulator kind: pass it alone"
        ));
    }
    if let Some(set) = params.at("slim").as_str() {
        if params.at("physical").is_string() {
            bail!(coded(
                "bad_request",
                "simslim is simulator-only: --slim doesn't go with --physical"
            ));
        }
        if set != "off" {
            let except = except_list(set);
            task::spawn_blocking(move || check_slim(pf, &except)).await??;
        }
    }
    let (path, owned) = (daemon.dir.join("sims.json"), params.clone());
    let set = task::spawn_blocking(move || {
        // Resolved only when a kind is picked, so choosing a physical device needs no simulator
        // runtime.
        let rts = pf.runtimes(None);
        let mut list = None;
        let physical = match owned.at("physical").as_str() {
            Some(wanted) => Some(
                pf.find_physical(list.insert(pf.physical_devices()?), wanted, false)?
                    .udid
                    .clone(),
            ),
            None => None,
        };
        let _sims = SIMS.lock().unwrap_or_else(PoisonError::into_inner);
        let (repo, choice) = stored(&path, &target);
        let next = if owned.at("reset") == true {
            // Back to the default kind; the template (`sims template --rm` deletes it) and slim
            // stay, unless this call sets slim too.
            let mut kept = serde_json::Map::new();
            for (key, value) in [
                ("template", choice.at("template").clone()),
                ("slim", next_slim(&choice, &owned)),
            ] {
                if !value.is_null() {
                    drop(kept.insert(key.into(), value));
                }
            }
            let kept_value = (!kept.is_empty()).then_some(Value::Object(kept));
            store(&path, &repo, &target.name, kept_value.clone())?;
            kept_value.unwrap_or(Value::Null)
        } else {
            let picked = match (owned.at("device").as_str(), owned.at("runtime").as_str(), &rts) {
                (None, None, _) => None,
                (dev, rt, Ok(listed)) => Some(pf.resolve(listed, &choice, dev, rt)?),
                (_, _, Err(err)) => bail!(coded("no_xcode", format!("{err:#}"))),
            };
            let next = next_choice(&choice, &owned, picked.as_ref(), physical.as_deref());
            store(&path, &repo, &target.name, Some(next.clone()))?;
            next
        };
        let mut sim = sim_json(pf, &rts, &next);
        if let Some(udid) = next.at("physical").as_str() {
            *sim.at_mut("physical") = physical_json(
                &list.take().unwrap_or_else(|| pf.physical_devices().unwrap_or_default()),
                udid,
            );
        }
        Ok::<_, anyhow::Error>(json!({"target": target.name, "sim": sim}))
    });
    set.await?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::Coded;
    use crate::daemon::leases::{Lease, Leases};
    use crate::daemon::run_leases::sim_fits;
    use crate::daemon::testkit::*;

    #[test]
    fn head_alone_keeps_following_the_default_kind() {
        let iphone = |id: &str| json!({"identifier": id, "name": id, "productFamily": "iPhone"});
        let rt = |version: &str, devices: Vec<Value>| {
            json!({
                "identifier": version, "name": version, "version": version,
                "supportedDeviceTypes": devices
            })
        };
        let rts = vec![rt("27.0", vec![iphone("18 Pro"), iphone("17 Pro")])];
        let kind = eco::resolve(&rts, &Value::Null, None, None).unwrap();
        let next = next_choice(&Value::Null, &json!({"head": true}), Some(&kind), None);
        assert_eq!(next, json!({"head": true}));
        let shown = sim_json(&eco::Ios, &Ok(rts.clone()), &next);
        assert_eq!(
            (&shown["default"], &shown["head"], &shown["device_name"]),
            (&json!(true), &json!(true), &json!("18 Pro"))
        );
        // A newer runtime installed later becomes the kind, since nothing was pinned.
        let newer = vec![rt("28.0", vec![iphone("19 Pro")]), rts[0].clone()];
        assert_eq!(sim_json(&eco::Ios, &Ok(newer), &next)["device_name"], "19 Pro");
        let picked = eco::resolve(&rts, &next, Some("17 Pro"), None).unwrap();
        let again = next_choice(&next, &json!({"device": "17 Pro"}), Some(&picked), None);
        assert_eq!(again, json!({"device": "17 Pro", "runtime": "27.0", "head": true}));
        assert_eq!(sim_json(&eco::Ios, &Ok(rts), &again)["default"], false);
    }

    #[test]
    fn a_runs_slim_flag_beats_the_stored_setting_and_carry_keeps_to_it() {
        let some = |words: &[&str]| Some(words.iter().map(ToString::to_string).collect::<Vec<_>>());
        let code = |result: Result<Option<Vec<String>>>| {
            result.unwrap_err().downcast_ref::<Coded>().unwrap().0.clone()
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
        for bad in [json!(true), json!("on"), json!([1_i32]), json!({})] {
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
        let kind = eco::resolve(&rts, &next, None, Some("27.0")).unwrap();
        assert_eq!(
            next_choice(&next, &json!({"runtime": "27.0"}), Some(&kind), None),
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
}

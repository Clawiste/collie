use super::platform::ios;
use super::{Physical, Platform, Sim, SimKind};
use crate::daemon::At as _;
use crate::daemon::{coded, inherit_stdio_only};
use anyhow::{Result, bail, ensure};
use serde_json::{Value, json};
use std::cmp::Reverse;
use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::process::Command;

/// With `developer_dir`, simctl of that Xcode; else of the daemon's.
fn simctl(args: &[&str], developer_dir: Option<&str>) -> Result<Vec<u8>> {
    let mut cmd = Command::new("xcrun");
    if let Some(dev) = developer_dir {
        _ = cmd.env("DEVELOPER_DIR", dev);
    }
    let out = inherit_stdio_only(&mut cmd).arg("simctl").args(args).output()?;
    ensure!(
        out.status.success(),
        "simctl {}: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(out.stdout)
}

fn version(rt: &Value) -> Vec<u32> {
    rt["version"]
        .as_str()
        .unwrap_or_default()
        .split('.')
        .filter_map(|n| n.parse().ok())
        .collect()
}

/// Available iOS runtimes from `simctl list runtimes --json` output, newest first (simctl lists
/// oldest first).
fn ios_runtimes(list: &Value) -> Vec<Value> {
    let mut rts: Vec<Value> = list["runtimes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|runtime| runtime["platform"] == "iOS" && runtime["isAvailable"] == true)
        .cloned()
        .collect();
    rts.sort_by_key(|runtime| Reverse(version(runtime)));
    rts
}

/// Installed iOS runtimes, newest first, in raw simctl form. Code `no_xcode` when simctl fails.
pub(super) fn sim_runtimes(developer_dir: Option<&str>) -> Result<Vec<Value>> {
    let out = simctl(&["list", "runtimes", "available", "--json"], developer_dir);
    let listed = out.map_err(|err| coded("no_xcode", format!("{err:#}")))?;
    Ok(ios_runtimes(&serde_json::from_slice(&listed)?))
}

/// The caller's `DEVELOPER_DIR` for the simctl calls a run of a target in `dir` makes, unless
/// `.xcode-version` (nearest up from `dir`) pins the Xcode; pool tooling then stays on the
/// daemon's.
pub(crate) fn caller_developer_dir(dir: &Path, env: &HashMap<String, String>) -> Option<String> {
    if dir.ancestors().any(|ancestor| ancestor.join(".xcode-version").is_file()) {
        None
    } else {
        env.get("DEVELOPER_DIR").cloned()
    }
}

/// The `sims` response shape of `sim_runtimes()`.
pub(crate) fn sims_json(rts: &[Value]) -> Value {
    let runtimes: Vec<Value> = rts
        .iter()
        .map(|runtime| {
            let devices: Vec<Value> = runtime["supportedDeviceTypes"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|device| json!({"id": device["identifier"], "name": device["name"]}))
                .collect();
            json!({
                "id": runtime["identifier"], "name": runtime["name"], "version": runtime["version"],
                "devices": devices
            })
        })
        .collect();
    json!({"runtimes": runtimes})
}

/// Resolves `device` (id or name) and `runtime` (id, name or version); a missing half comes from
/// `base` (`{"device": id, "runtime": id}` or null), else the default: the newest runtime and its
/// first iPhone.
pub(crate) fn resolve(
    rts: &[Value],
    base: &Value,
    device: Option<&str>,
    runtime: Option<&str>,
) -> Result<SimKind> {
    let eq = |value: &Value, wanted: &str| {
        value.as_str().is_some_and(|text| text.eq_ignore_ascii_case(wanted))
    };
    let rt = match runtime.or_else(|| base["runtime"].as_str()) {
        Some(wanted) => rts
            .iter()
            .find(|entry| {
                eq(&entry["identifier"], wanted)
                    || eq(&entry["name"], wanted)
                    || eq(&entry["version"], wanted)
            })
            .ok_or_else(|| {
                let have: Vec<_> = rts.iter().filter_map(|entry| entry["name"].as_str()).collect();
                coded(
                    "not_installed",
                    format!(
                        "iOS runtime {wanted} is not installed; installed: {}",
                        have.join(", ")
                    ),
                )
            })?,
        None => rts.first().ok_or_else(|| coded("not_installed", "no iOS runtimes installed"))?,
    };
    let rt_name = rt["name"].as_str().unwrap_or_default();
    let types = rt["supportedDeviceTypes"].as_array().map(Vec::as_slice).unwrap_or_default();
    let dt = device.or_else(|| base["device"].as_str()).map_or_else(
        || types.iter().find(|entry| entry["productFamily"] == "iPhone"),
        |wanted| {
            types
                .iter()
                .find(|entry| eq(&entry["identifier"], wanted) || eq(&entry["name"], wanted))
        },
    );
    let device_type = dt.ok_or_else(|| {
        coded(
            "bad_request",
            format!(
                "{} isn't on {rt_name}",
                device.or_else(|| base["device"].as_str()).unwrap_or("an iPhone")
            ),
        )
    })?;
    let text_of = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    Ok(SimKind {
        device: text_of(&device_type["identifier"]),
        device_name: text_of(&device_type["name"]),
        runtime: text_of(&rt["identifier"]),
        runtime_name: rt_name.into(),
    })
}

/// Creates a shut-down device named `name`.
pub(super) fn create_sim(name: &str, kind: &SimKind, developer_dir: Option<&str>) -> Result<Sim> {
    let udid =
        String::from_utf8(simctl(&["create", name, &kind.device, &kind.runtime], developer_dir)?)?
            .trim()
            .to_owned();
    Ok(Sim {
        udid,
        name: name.into(),
        device: kind.device_name.clone(),
        runtime: kind.runtime_name.clone(),
        slim: None,
        platform: ios(),
    })
}

/// Shuts `src` down (cloning needs it shut down; a no-op when it already is) and clones it, data
/// and all, into a shut-down device named `name`.
pub(super) fn clone_sim(src: &Sim, name: &str, developer_dir: Option<&str>) -> Result<Sim> {
    drop(simctl(&["shutdown", &src.udid], developer_dir)); // fails when already shut down
    let udid = String::from_utf8(simctl(&["clone", &src.udid, name], developer_dir)?)?
        .trim()
        .to_owned();
    // A clone of a slimmed device comes out stock (simslim 0.13, measured): it is slimmed on its
    // own if wanted.
    Ok(Sim {
        udid,
        name: name.into(),
        device: src.device.clone(),
        runtime: src.runtime.clone(),
        slim: None,
        platform: ios(),
    })
}

/// Whether a runtime (`iOS 27.0`) keeps simslim's disables across a reboot, as iOS 18.5 and later
/// do; earlier ones are slimmed for the current boot only.
pub(super) fn slim_persists(runtime_name: &str) -> bool {
    let parts: Vec<u32> = runtime_name
        .rsplit(' ')
        .next()
        .unwrap_or_default()
        .split('.')
        .filter_map(|n| n.parse().ok())
        .collect();
    parts >= vec![18, 5]
}

/// `simslim on`'s args to slim `udid`, leaving `except` categories enabled: persistent (the device
/// shut down: simslim boots it once, slim, and leaves it booted, so the launch boots nothing more)
/// or for this boot only (`--no-reboot`, the device booted).
pub(super) fn slim_args(udid: &str, except: &[String], persistent: bool) -> Vec<String> {
    let mut args = vec!["on".to_owned(), udid.into()];
    if !persistent {
        args.push("--no-reboot".into());
    }
    if !except.is_empty() {
        args.extend(["--except".into(), except.join(",")]);
    }
    args
}

/// `simslim verify`'s args: whether booted `udid` is slim but for `except`, as JSON.
pub(super) fn verify_args(udid: &str, except: &[String]) -> Vec<String> {
    let mut args = vec!["verify".to_owned(), udid.into()];
    if !except.is_empty() {
        args.extend(["--except".into(), except.join(",")]);
    }
    args.push("--json".into());
    args
}

/// `simslim <args>`'s stdout. Code `simslim_missing` when it isn't installed, `slim_failed` with
/// its message when it fails.
fn simslim(args: &[String], developer_dir: Option<&str>) -> Result<Vec<u8>> {
    let mut cmd = Command::new("simslim");
    _ = cmd.args(args);
    if let Some(dev) = developer_dir {
        _ = cmd.env("DEVELOPER_DIR", dev);
    }
    let out = match inherit_stdio_only(&mut cmd).output() {
        Err(err) if err.kind() == io::ErrorKind::NotFound => bail!(coded(
            "simslim_missing",
            "slimming needs simslim: brew install mobai-app/tap/simslim"
        )),
        result => result?,
    };
    if !out.status.success() {
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stderr),
            String::from_utf8_lossy(&out.stdout)
        );
        let mut tail: Vec<&str> =
            text.lines().filter(|line| !line.trim().is_empty()).rev().take(3).collect();
        tail.reverse();
        let verb = args.first().map_or("", String::as_str);
        bail!(coded("slim_failed", format!("simslim {verb}: {}", tail.join(" / "))));
    }
    Ok(out.stdout)
}

/// The category ids simslim knows (`simslim profiles --json`), for checking an except list.
pub(super) fn slim_categories() -> Result<Vec<String>> {
    let profiles: Value =
        serde_json::from_slice(&simslim(&["profiles".into(), "--json".into()], None)?)?;
    Ok(profiles
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|profile| profile["id"].as_str().map(String::from))
        .collect())
}

/// Slims shut-down device `sim` but for `except`, leaving it booted, then verifies it: `sim.slim`
/// is set only once verify passes, so a device never reads slim when it isn't.
pub(super) fn slim_sim(
    sim: &mut Sim,
    except: &[String],
    developer_dir: Option<&str>,
) -> Result<()> {
    let persistent = slim_persists(&sim.runtime);
    if !persistent {
        drop(simctl(&["bootstatus", &sim.udid, "-b"], developer_dir)?);
    }
    drop(simslim(&slim_args(&sim.udid, except, persistent), developer_dir)?);
    let verified: Value =
        serde_json::from_slice(&simslim(&verify_args(&sim.udid, except), developer_dir)?)?;
    if verified.at("ok") != true {
        let missing = verified.at("missing").as_array().map_or(0, Vec::len);
        bail!(coded(
            "slim_failed",
            format!("simslim verify: {missing} daemons still run on {}", sim.udid)
        ));
    }
    sim.slim = Some(except.to_vec());
    Ok(())
}

pub(super) fn rename_sim(udid: &str, name: &str, developer_dir: Option<&str>) -> Result<()> {
    simctl(&["rename", udid, name], developer_dir).map(|_| ())
}

pub(super) fn list_devices() -> Result<Value> {
    Ok(serde_json::from_slice(&simctl(&["list", "devices", "--json"], None)?)?)
}

/// UDIDs of the devices in `simctl list devices --json` output named exactly one of `names`.
pub(super) fn named(list: &Value, names: &[String]) -> Vec<String> {
    let devices = list["devices"]
        .as_object()
        .into_iter()
        .flat_map(|map| map.values())
        .flat_map(|group| group.as_array().into_iter().flatten());
    devices
        .filter(|device| names.iter().any(|n| device["name"] == n.as_str()))
        .filter_map(|device| device["udid"].as_str().map(Into::into))
        .collect()
}

/// Shuts the device down and deletes it; Ok when it is gone, including when it already was.
pub(super) fn retire_sim(udid: &str) -> Result<()> {
    drop(simctl(&["shutdown", udid], None)); // fails when already shut down
    match simctl(&["delete", udid], None) {
        Err(err) if !format!("{err:#}").contains("Invalid device") => {
            crate::daemon::elog!("warn: {err:#}");
            Err(err)
        }
        _ => Ok(()),
    }
}

/// The physical iOS devices in `devicectl list devices -j -` output, which lists simulators too.
fn physical(list: &Value) -> Vec<Physical> {
    let text_of = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    let devices = list
        .at("result")
        .at("devices")
        .as_array()
        .into_iter()
        .flatten()
        .map(|device| &device["properties"]);
    devices
        .filter(|props| {
            props.at("hardware").at("reality") == "physical"
                && props.at("hardware").at("platform") == "iOS"
        })
        .map(|props| Physical {
            udid: text_of(props.at("hardware").at("udid")),
            name: text_of(props.at("state").at("name")),
            model: text_of(props.at("hardware").at("marketingName")),
            os: format!(
                "iOS {}",
                text_of(props.at("software").at("osVersionNumber").at("stringValue"))
            ),
            state: text_of(props.at("connection").at("state")),
            // An enum: `{"enabled": {"mode": 1}}`, `disabled`, `notSupported` (before iOS 16) or
            // `unknown`; only `disabled` is known to refuse a launch.
            developer_mode: props.at("state").at("developerModeStatus").get("disabled").is_none(),
            paired: props.at("connection").at("pairingState") == "paired",
        })
        .collect()
}

/// Physical iOS devices, paired or not. Code `no_xcode` when devicectl fails.
pub(super) fn physical_devices() -> Result<Vec<Physical>> {
    let out = Command::new("xcrun").args(["devicectl", "list", "devices", "-j", "-"]).output();
    let listed = out.map_err(|err| coded("no_xcode", format!("devicectl: {err}")))?;
    if !listed.status.success() {
        bail!(coded(
            "no_xcode",
            format!("devicectl list devices: {}", String::from_utf8_lossy(&listed.stderr).trim())
        ));
    }
    Ok(physical(&serde_json::from_slice(&listed.stdout)?))
}

/// The listed, paired device `query` (UDID, else name; any case). With `ready` (a run is about to
/// use it) it must also be reachable and in Developer Mode, and one that isn't listed is
/// `unavailable` rather than `not_found`.
pub(super) fn find_physical<'list>(
    list: &'list [Physical],
    query: &str,
    ready: bool,
) -> Result<&'list Physical> {
    // Default device names use a typographic apostrophe ("Dev’s iPhone"), which nobody types.
    let plain = |text: &str| text.replace('\u{2019}', "'");
    let found = list.iter().find(|device| device.udid.eq_ignore_ascii_case(query)).or_else(|| {
        list.iter()
            .find(|device| plain(&device.name).eq_ignore_ascii_case(&plain(query)))
    });
    let device = found.ok_or_else(|| {
        coded(
            if ready { "unavailable" } else { "not_found" },
            format!("physical device {query} isn't listed; see `collie sims`"),
        )
    })?;
    let fail =
        |why: &str| Err(coded("unavailable", format!("{} ({}) {why}", device.name, device.udid)));
    if !device.paired {
        return fail("isn't paired with this Mac; pair it in Xcode's Devices window");
    }
    if ready && device.state == "unavailable" {
        return fail(
            "is unavailable: unlock it and bring it onto this Mac's network, or connect it by \
            cable",
        );
    }
    if ready && !device.developer_mode {
        return fail(
            "has Developer Mode off (Settings \u{203a} Privacy & Security \u{203a} Developer Mode)",
        );
    }
    Ok(device)
}

/// Simulators through simctl (and simslim), physical devices through devicectl.
pub(crate) struct Ios;

impl Platform for Ios {
    fn id(&self) -> &'static str {
        "ios"
    }
    fn runtimes(&self, dev: Option<&str>) -> Result<Vec<Value>> {
        sim_runtimes(dev)
    }
    fn resolve(
        &self,
        rts: &[Value],
        base: &Value,
        device: Option<&str>,
        runtime: Option<&str>,
    ) -> Result<SimKind> {
        resolve(rts, base, device, runtime)
    }
    fn create(&self, name: &str, kind: &SimKind, dev: Option<&str>) -> Result<Sim> {
        create_sim(name, kind, dev)
    }
    fn retire(&self, id: &str) -> Result<()> {
        retire_sim(id)
    }
    fn named(&self, names: &[String]) -> Result<Vec<String>> {
        Ok(named(&list_devices()?, names))
    }
    fn clone_device(&self, src: &Sim, name: &str, dev: Option<&str>) -> Result<Sim> {
        clone_sim(src, name, dev)
    }
    fn rename(&self, id: &str, name: &str, dev: Option<&str>) -> Result<()> {
        rename_sim(id, name, dev)
    }
    fn slim(&self, sim: &mut Sim, except: &[String], dev: Option<&str>) -> Result<()> {
        slim_sim(sim, except, dev)
    }
    fn slim_categories(&self) -> Result<Vec<String>> {
        slim_categories()
    }
    fn slim_persists(&self, runtime: &str) -> bool {
        slim_persists(runtime)
    }
    fn physical_devices(&self) -> Result<Vec<Physical>> {
        physical_devices()
    }
    fn find_physical<'list>(
        &self,
        list: &'list [Physical],
        query: &str,
        ready: bool,
    ) -> Result<&'list Physical> {
        find_physical(list, query, ready)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::Coded;
    use crate::eco::testkit::*;
    use std::fs;

    #[test]
    fn simslim_persists_from_ios_18_5_and_gets_its_args() {
        assert!(
            slim_persists("iOS 27.0") && slim_persists("iOS 18.5") && slim_persists("iOS 26.5")
        );
        assert!(
            !slim_persists("iOS 18.0") && !slim_persists("iOS 17.5") && !slim_persists("iOS 18.3")
        );
        let strings = |words: &[&str]| words.iter().map(ToString::to_string).collect::<Vec<_>>();
        assert_eq!(
            slim_args("U", &[], true),
            ["on", "U"],
            "persistent: simslim boots it once, slim"
        );
        assert_eq!(
            slim_args("U", &strings(&["icloud", "web"]), false),
            ["on", "U", "--no-reboot", "--except", "icloud,web"]
        );
        assert_eq!(verify_args("U", &[]), ["verify", "U", "--json"]);
        assert_eq!(
            verify_args("U", &strings(&["store"])),
            ["verify", "U", "--except", "store", "--json"]
        );
        // Recorded before slimming existed: stock.
        let old: Sim = serde_json::from_str(concat!(
            r#"{"udid": "U", "name": "collie 1", "#,
            r#""device": "iPhone 17 Pro", "runtime": "iOS 27.0"}"#
        ))
        .unwrap();
        assert_eq!(old.slim, None);
        assert_eq!(serde_json::to_value(&old).unwrap()["slim"], Value::Null, "always in the JSON");
    }

    // `simctl list runtimes available --json`, trimmed (oldest first, as simctl lists them); an
    // iPad is moved first in 27.0.
    const RUNTIMES: &str = include_str!("../../tests/fixtures/simctl-runtimes.json");

    #[test]
    fn sim_kind_resolves_names_versions_and_defaults() {
        let rts = ios_runtimes(&serde_json::from_str(RUNTIMES).unwrap());
        assert_eq!(
            rts.iter()
                .map(|runtime| runtime["version"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["27.0", "18.5"]
        );
        let names = |kind: SimKind| (kind.device_name, kind.runtime_name);
        assert_eq!(
            names(resolve(&rts, &Value::Null, None, None).unwrap()),
            ("iPhone 18 Pro".into(), "iOS 27.0".into())
        );
        let kind = resolve(&rts, &Value::Null, Some("iPhone 16 Pro"), Some("18.5")).unwrap();
        assert_eq!(
            (kind.device.as_str(), kind.runtime.as_str()),
            (
                "com.apple.CoreSimulator.SimDeviceType.iPhone-16-Pro",
                "com.apple.CoreSimulator.SimRuntime.iOS-18-5"
            )
        );
        assert_eq!(
            resolve(&rts, &Value::Null, Some("iphone 16 pro"), Some("iOS 18.5")).unwrap(),
            kind
        );
        let base = json!({"device": kind.device, "runtime": kind.runtime});
        assert_eq!(
            names(resolve(&rts, &base, None, Some("27.0")).unwrap()),
            ("iPhone 16 Pro".into(), "iOS 27.0".into())
        );
        let code = |result: Result<SimKind>| {
            result.unwrap_err().downcast_ref::<Coded>().unwrap().0.clone()
        };
        assert_eq!(code(resolve(&rts, &Value::Null, None, Some("26.5"))), "not_installed");
        assert_eq!(
            code(resolve(&rts, &Value::Null, Some("iPhone 18 Pro"), Some("18.5"))),
            "bad_request"
        );
        assert_eq!(
            sims_json(&rts)["runtimes"][0]["devices"][1],
            json!({
                "id": "com.apple.CoreSimulator.SimDeviceType.iPhone-18-Pro",
                "name": "iPhone 18 Pro"
            })
        );
    }

    #[test]
    fn devicectl_lists_physical_devices_only() {
        // `devicectl list devices -j -` with Xcode 27.0, trimmed: the simulator `collie 3` is
        // dropped.
        let mut list: Value =
            serde_json::from_slice(&fs::read(fixture("devicectl-devices.json")).unwrap()).unwrap();
        let ds = physical(&list);
        let row = |device: &Physical| {
            (
                device.name.clone(),
                device.model.clone(),
                device.os.clone(),
                device.state.clone(),
                device.developer_mode,
            )
        };
        let expected = |n: &str, model: &str, os: &str, st: &str| {
            (n.to_owned(), model.to_owned(), os.to_owned(), st.to_owned(), true)
        };
        assert_eq!(
            ds.iter().map(row).collect::<Vec<_>>(),
            [
                expected("iPad", "iPad (9th generation)", "iOS 18.3.1", "disconnected"),
                expected("iPhone 13 mini", "iPhone 13 mini", "iOS 27.0.1", "unavailable"),
                expected("Test iPhone", "iPhone 13 Pro", "iOS 27.0", "connected"),
            ]
        );
        assert_eq!(
            json!(ds[2]),
            json!({
                "udid": "00000000-0000000000000001", "name": "Test iPhone",
                "model": "iPhone 13 Pro", "os": "iOS 27.0", "state": "connected",
                "developer_mode": true
            })
        );
        let code = |result: Result<&Physical>| {
            result.unwrap_err().downcast_ref::<Coded>().unwrap().0.clone()
        };
        assert_eq!(
            find_physical(&ds, "test iphone", true).unwrap().udid,
            "00000000-0000000000000001"
        );
        assert_eq!(
            find_physical(&ds, "00000000-0000000000000002", true).unwrap().name,
            "iPad",
            "disconnected is reachable"
        );
        assert_eq!(code(find_physical(&ds, "iPhone 13 mini", true)), "unavailable");
        assert!(
            find_physical(&ds, "iPhone 13 mini", false).is_ok(),
            "a choice can be stored while it's away"
        );
        assert_eq!(code(find_physical(&ds, "collie 3", false)), "not_found");
        assert_eq!(code(find_physical(&ds, "collie 3", true)), "unavailable");
        let phone = &mut list["result"]["devices"][3]["properties"];
        phone["state"]["name"] = json!("Dev\u{2019}s iPhone");
        let curly = physical(&list);
        assert_eq!(
            find_physical(&curly, "dev's iphone", true).unwrap().udid,
            "00000000-0000000000000001"
        );
        assert_eq!(
            find_physical(&curly, "Dev\u{2019}s iPhone", true).unwrap().udid,
            "00000000-0000000000000001"
        );
        let unpaired_phone = &mut list["result"]["devices"][3]["properties"];
        unpaired_phone["state"]["developerModeStatus"] = json!({"disabled": {}});
        unpaired_phone["connection"]["pairingState"] = json!("unpaired");
        let unpaired = physical(&list);
        assert!(!unpaired[2].developer_mode);
        assert_eq!(
            code(find_physical(&unpaired, "00000000-0000000000000001", false)),
            "unavailable",
            "unpaired"
        );
    }

    #[test]
    fn pending_names_find_only_those_devices() {
        let list = json!({"devices": {
            "com.apple.CoreSimulator.SimRuntime.iOS-27-0": [
                {"name": "iPhone 18 Pro", "udid": "USERS_OWN"},
                {"name": "collie 7 creating 4242-1793200000000", "udid": "MINE"},
                {"name": "collie 7", "udid": "OTHER_DAEMONS_COLLIE_7"},
                {"name": "collie 7 creating 999-1793200000000", "udid": "OTHER_DAEMONS_PENDING"}]
        }});
        assert_eq!(named(&list, &["collie 7 creating 4242-1793200000000".into()]), ["MINE"]);
        assert_eq!(named(&list, &[]), Vec::<String>::new());
    }
}

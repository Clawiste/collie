use super::Ios;
use crate::daemon::coded;
use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A simulator kind: simctl identifiers and their display names.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct SimKind {
    pub device: String,
    pub device_name: String,
    pub runtime: String,
    pub runtime_name: String,
}

/// A device a lease holds: a created, disposable one (simulator or emulator), or an existing
/// physical one.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Sim {
    pub udid: String,
    pub name: String,
    pub device: String,
    pub runtime: String,
    /// Slimmed by simslim, and verified so: null when stock (as anything recorded before slimming
    /// read), else the categories it left enabled (`[]`: none).
    #[serde(default)]
    pub slim: Option<Vec<String>>,
    /// The `Platform` it is on. Left out for iOS, so everything recorded before platforms, and
    /// every iOS device's JSON, reads and looks as it did.
    #[serde(default = "ios", skip_serializing_if = "is_ios")]
    pub platform: String,
}

pub(super) fn ios() -> String {
    Ios.id().into()
}

fn is_ios(platform: &String) -> bool {
    *platform == Ios.id()
}

impl Sim {
    pub(crate) fn key(&self) -> String {
        device_key(&self.platform, &self.udid)
    }
}

/// How `devices.json` and the retire queue name created device `id`: bare on iOS (as before
/// platforms), else `<platform>:<id>`.
// ponytail: the prefix only matters once a second platform exists; templates stay iOS-only (no
// other clones).
pub(crate) fn device_key(platform: &str, id: &str) -> String {
    if platform == Ios.id() {
        id.into()
    } else {
        format!("{platform}:{id}")
    }
}

/// A physical iOS device as `devicectl list devices` reports it; serialized as `sims`' `physical`
/// entries.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub(crate) struct Physical {
    pub udid: String,
    /// The user's name for it, e.g. "Test iPhone".
    pub name: String,
    pub model: String,
    /// e.g. "iOS 27.0".
    pub os: String,
    /// devicectl's `connection.state`: `connected`, `disconnected` or `unavailable`.
    pub state: String,
    pub developer_mode: bool,
    #[serde(skip)]
    pub paired: bool,
}

impl Physical {
    /// The device as a lease and a process carry it.
    pub(crate) fn sim(&self) -> Sim {
        Sim {
            udid: self.udid.clone(),
            name: self.name.clone(),
            device: self.model.clone(),
            runtime: self.os.clone(),
            slim: None,
            platform: ios(),
        }
    }
}

/// Where an ecosystem's devices come from: created, disposable ones (simulators or emulators) a
/// lease holds and retires, and existing physical ones. A trait with one impl (`Ios`) so a second
/// ecosystem can bring its own. `dev` is the ecosystem's pinned toolchain (Xcode's
/// `DEVELOPER_DIR`), opaque to the daemon. What a platform can't do is code `bad_request` naming
/// it.
pub(crate) trait Platform: Sync {
    fn id(&self) -> &'static str;
    /// Installed runtimes with the device types each runs, newest first, as `resolve` reads them.
    fn runtimes(&self, dev: Option<&str>) -> Result<Vec<Value>>;
    /// The device kind `device` and `runtime` name, the rest from `base` (the stored choice), else
    /// the default.
    fn resolve(
        &self,
        rts: &[Value],
        base: &Value,
        device: Option<&str>,
        runtime: Option<&str>,
    ) -> Result<SimKind>;
    /// A new, shut-down device named `name`.
    fn create(&self, name: &str, kind: &SimKind, dev: Option<&str>) -> Result<Sim>;
    /// Shuts a created device down and deletes it; Ok when it is gone, including when it already
    /// was.
    fn retire(&self, id: &str) -> Result<()>;
    /// The ids of created devices named one of `names`: those a daemon killed mid-create left
    /// behind.
    fn named(&self, names: &[String]) -> Result<Vec<String>>;
    /// A shut-down copy of `src`, data and all, named `name` (templates).
    fn clone_device(&self, _src: &Sim, _name: &str, _dev: Option<&str>) -> Result<Sim> {
        Err(unsupported(self.id(), "cloning a device (templates)"))
    }
    fn rename(&self, _id: &str, _name: &str, _dev: Option<&str>) -> Result<()> {
        Err(unsupported(self.id(), "renaming a device"))
    }
    /// Slims shut-down `sim` but for `except` categories, leaving it booted; sets `sim.slim` once
    /// verified.
    fn slim(&self, _sim: &mut Sim, _except: &[String], _dev: Option<&str>) -> Result<()> {
        Err(unsupported(self.id(), "slimming"))
    }
    /// The category ids `slim` takes.
    fn slim_categories(&self) -> Result<Vec<String>> {
        Err(unsupported(self.id(), "slimming"))
    }
    /// Whether a slim device on `runtime` stays slim across a reboot, so a re-run may keep it.
    fn slim_persists(&self, _runtime: &str) -> bool {
        false
    }
    fn physical_devices(&self) -> Result<Vec<Physical>> {
        Err(unsupported(self.id(), "physical devices"))
    }
    /// Listed device `q` (id, else name); with `ready`, also usable by a run now.
    fn find_physical<'list>(
        &self,
        _list: &'list [Physical],
        _q: &str,
        _ready: bool,
    ) -> Result<&'list Physical> {
        Err(unsupported(self.id(), "physical devices"))
    }
}

fn unsupported(platform: &str, what: &str) -> anyhow::Error {
    coded("bad_request", format!("{platform} devices don't support {what}"))
}

pub(crate) const PLATFORMS: [&dyn Platform; 1] = [&Ios];

pub(crate) fn platform(id: &str) -> Option<&'static dyn Platform> {
    PLATFORMS.iter().find(|platform| platform.id() == id).copied()
}

/// Retires the created device `devices.json` names `key` (`Sim::key`) on its platform among
/// `platforms`.
pub(crate) fn retire_device(platforms: &[&dyn Platform], key: &str) -> Result<()> {
    let (prefix, id) = key.split_once(':').unwrap_or_else(|| (Ios.id(), key));
    let platform = platforms
        .iter()
        .find(|x| x.id() == prefix)
        .with_context(|| format!("{key}: no platform {prefix}"))?;
    platform.retire(id)
}

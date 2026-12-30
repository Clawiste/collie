use crate::daemon::Coded;
use crate::daemon::coded;
use crate::logs::Record;
use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::PoisonError;

mod cargo;
mod classify;
mod config;
mod diagnostics;
mod ios;
mod node;
mod platform;
mod task;
#[cfg(test)]
mod testkit;
mod xcode;
mod xcode_build;
mod xcode_device;
mod xcode_launch;
mod xcode_output;

use config::config;

pub(crate) use cargo::{Cargo, CargoTool, cargo_progress_env};
pub(crate) use classify::{failed_banner, waits_for_lock};
pub(crate) use config::{
    Prepare, Profile, newest_change, offload_of, prepare_of, profiles_of, watch_matches,
    watch_warning, watch_warnings,
};
pub(crate) use diagnostics::diagnostic;
#[cfg(test)]
pub(crate) use ios::resolve;
pub(crate) use ios::{Ios, caller_developer_dir, sims_json};
pub(crate) use node::Node;
pub(crate) use platform::{
    PLATFORMS, Physical, Platform, Sim, SimKind, device_key, platform, retire_device,
};
pub(crate) use task::Task;
pub(crate) use xcode::{Xcode, XcodeTool};
pub(crate) use xcode_device::XcodeDevice;

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Target {
    pub name: String,
    pub ecosystem: String,
    /// Workspace root (cargo) or package.json dir (node); `collie.toml` is read from here.
    pub dir: PathBuf,
    pub kind: String,
    pub package: Option<String>,
    pub needs_port: bool,
    pub port: Option<u16>,
    /// Cargo's `target_directory`; None for other ecosystems.
    #[serde(rename = "target_dir")]
    pub cargo_target_dir: Option<PathBuf>,
    /// `collie.toml`'s `offload`: false keeps it on this machine, true lets a task run on the
    /// `[remote]` and wins over the project's switch (`offload_of`). None: by its kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offload: Option<bool>,
    /// `collie.toml`'s `profile`: the `[profiles.*]` a run uses when it names none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Source {
    Build,
    Stdout,
    Stderr,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Level {
    Debug,
    Info,
    Warn,
    Error,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub(crate) enum Resource {
    Port { preferred: Option<u16> }, // later: Device, BuildSlot
    Simulator,
}

/// Leased resources a command needs other than through env.
#[derive(Default)]
pub(crate) struct Ctx {
    /// UDID of the leased simulator device.
    pub simulator: Option<String>,
    /// UDID of the leased physical device; build and run use it instead of `simulator`.
    pub device: Option<String>,
    /// Open the device in `DeviceHub`; headless otherwise.
    pub head: bool,
    /// The caller's env, for commands the adapter runs itself (the daemon adds it to the commands
    /// it returns).
    pub env: HashMap<String, String>,
    /// The run args, for a build that must match its run (`cargo test`); the daemon appends them to
    /// the run itself.
    pub args: Vec<String>,
    /// The process's log file; a test run's result files go beside it (`<id>.xcresult`).
    pub log: PathBuf,
    /// What of the run's profile to apply: only keys its ecosystem's `profile_keys` allowed.
    pub profile: Profile,
}

/// How far a build has got (`Proc.progress`): `done` of `total` `unit`s (`crates`, `steps`).
/// `estimated` when `total` is the step count of an earlier build rather than the tool's own;
/// `targets` from Xcode's dependency graph.
#[derive(Clone, Debug, Default, Serialize)]
pub(crate) struct Progress {
    pub(crate) done: u64,
    pub(crate) total: Option<u64>,
    pub(crate) unit: &'static str,
    pub(crate) estimated: bool,
    pub(crate) targets: Option<Targets>,
    /// Targets named in Xcode's step headers so far.
    #[serde(skip)]
    seen: HashSet<String>,
    /// In an Xcode step or the dependency graph, whose indented lines follow its first line.
    #[serde(skip)]
    step: bool,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub(crate) struct Targets {
    pub started: u64,
    pub total: u64,
}

/// A kind of project collie detects and runs. Adding one:
/// - implement the required methods: `id`, `detect` (its targets in a dir), `needs` (port,
///   simulator, device), `build` (None: no build step), `run` and `classify` (a log line's level);
/// - override what it supports: `launched` (an app's launch line), `results` (an ended test run's
///   tests), `select` (`run --only`), `check_args` (refusing run args its run phase would drop),
///   `outcome` (live test counts), `progress` (live build progress), `continues` (lines that belong
///   to the record before them, beyond the default's code frames) and `platform` (where its
///   devices come from: an existing `Platform`, or a new one registered in `PLATFORMS`) and
///   `profile_keys` (the `[profiles.*]` keys it applies, read from `Ctx.profile`);
/// - register it in `ECOSYSTEMS` (the daemon finds a target's ecosystem by `id` there);
/// - add a project under `tests/fixtures/` and a test of `detect` and `run` on it in the test
///   module of its own file in `src/eco/`, as the existing adapters have.
pub(crate) trait Ecosystem: Sync {
    fn id(&self) -> &'static str;
    fn detect(&self, dir: &Path) -> Result<Vec<Target>>;
    fn needs(&self, target: &Target) -> Vec<Resource>;
    /// None = no build step.
    fn build(&self, target: &Target, ctx: &Ctx) -> Option<Command>;
    /// The daemon adds the caller's env and `PORT` to the returned command.
    fn run(&self, target: &Target, ctx: &Ctx) -> Command;
    fn classify(&self, src: Source, line: &str) -> (Level, String);
    /// Whether this run-phase line shows the app has launched. Asked only for targets that need a
    /// simulator; for others `launched` is reached with `running`.
    fn launched(&self, _src: Source, _line: &str) -> bool {
        false
    }
    /// An ended test run's results, from its log `recs` (each with its cursor) or files beside
    /// `ctx.log`: `{"sep": <id separator>, "tests": [{"id", "name", "status", "duration_ms",
    /// "failure": {"message", "file", "line", "cursor"} | null}]}`. None when there are none.
    fn results(&self, _t: &Target, _ctx: &Ctx, _recs: &[(String, Record)]) -> Option<Value> {
        None
    }
    /// `args` that make `target` run only the tests `ids` (from `results`; a group's ends in its
    /// `sep`); `ids` is never empty. Code `bad_request` when `target` can't.
    fn select(&self, target: &Target, _ids: &[String], _args: Vec<String>) -> Result<Vec<String>> {
        bail!(coded("bad_request", only_refused(target)))
    }
    /// Refuses (code `bad_request`) non-empty run `args` that `t`'s run phase wouldn't pass on.
    fn check_args(&self, _t: &Target, _args: &[String]) -> Result<()> {
        Ok(())
    }
    /// The outcome (`passed`, `failed`, `skipped`) a run-phase line reports for one test, for live
    /// totals.
    fn outcome(&self, _line: &str) -> Option<&'static str> {
        None
    }
    /// Reads build progress from raw build line `line` (any line of an exec) into `p`, one per
    /// output stream, and returns what of the line belongs in the log: None for none (a progress
    /// bar, a build step's header and command).
    fn progress<'line>(
        &self,
        line: &'line str,
        _p: &mut Option<Progress>,
    ) -> Option<Cow<'line, str>> {
        Some(line.into())
    }
    /// Whether raw `line` continues the open record (whose first line is `open`) rather than
    /// starting one: the daemon joins such lines to that record, and classifies the record by its
    /// first line alone. By default, a code frame does (`code_frame`: `> 1 | …`, `    | ^`).
    fn continues(&self, _open: &str, line: &str) -> bool {
        classify::code_frame(line)
    }
    /// The platform its simulator and physical-device runs use; None when it has none.
    fn platform(&self) -> Option<&'static dyn Platform> {
        None
    }
    /// The profile keys a run of `target` applies, on a physical device when `physical`; the
    /// daemon refuses a profile that sets any other.
    fn profile_keys(&self, _target: &Target, _physical: bool) -> &'static [&'static str] {
        &[]
    }
}

fn only_refused(target: &Target) -> String {
    format!(
        "{} can't run some of its tests (`only`): only cargo and Xcode test targets can",
        target.name
    )
}

pub(crate) const ECOSYSTEMS: [&dyn Ecosystem; 4] = [&Cargo, &Node, &Xcode, &Task];

pub(crate) fn get(id: &str) -> Result<&'static dyn Ecosystem> {
    ECOSYSTEMS
        .into_iter()
        .find(|eco| eco.id() == id)
        .with_context(|| format!("no ecosystem {id}"))
}

pub(crate) fn detect_all(dir: &Path) -> Result<Vec<Target>> {
    let (mut all, mut err) = (vec![], None);
    for eco in ECOSYSTEMS {
        match eco.detect(dir) {
            Ok(ts) => all.extend(ts),
            // The user's own file: they must see it's broken, not get targets with its overrides
            // quietly missing.
            Err(x) if x.downcast_ref::<Coded>().is_some_and(|coded| coded.0 == "bad_config") => {
                return Err(x);
            }
            Err(x) => {
                // Once per distinct warning: a pane polls `targets` every 2 s, which would fill
                // daemon.log.
                static WARNED: Mutex<Vec<String>> = Mutex::new(Vec::new());
                let line = format!("warn: {} detect in {}: {x:#}", eco.id(), dir.display());
                let mut warned = WARNED.lock().unwrap_or_else(PoisonError::into_inner);
                if !warned.contains(&line) {
                    crate::daemon::elog!("{line}");
                    warned.push(line);
                }
                drop(warned);
                err = Some(x);
            }
        }
    }
    if let (true, Some(x)) = (all.is_empty(), err) {
        return Err(x);
    }
    for target in &mut all {
        let parsed = config(&target.dir)?;
        if let Some(overrides) = parsed.targets.get(&target.name) {
            target.port = overrides.port.or(target.port);
            target.needs_port = overrides.needs_port.unwrap_or(target.needs_port);
            target.offload = overrides.offload.or(target.offload);
            target.profile.clone_from(&overrides.profile);
        }
        if let Some(name) =
            target.profile.as_ref().filter(|name| !parsed.profiles.contains_key(*name))
        {
            let path = target.dir.join("collie.toml");
            bail!(coded(
                "bad_config",
                format!(
                    "{}: target \"{}\" uses profile \"{name}\", which no [profiles.*] there \
                    defines",
                    path.display(),
                    target.name
                )
            ));
        }
    }
    // `run` resolves by name, so a task shadowing a detected target would make it pick one of the
    // two silently.
    for target in all.iter().filter(|target| target.ecosystem == "task") {
        if let Some(other) =
            all.iter().find(|other| other.name == target.name && other.ecosystem != "task")
        {
            let path = target.dir.join("collie.toml");
            bail!(coded(
                "bad_config",
                format!(
                    "{}: task \"{}\" clashes with {} target \"{}\"",
                    path.display(),
                    target.name,
                    other.ecosystem,
                    other.name
                )
            ));
        }
    }
    Ok(all)
}

fn port_need(target: &Target) -> Vec<Resource> {
    if target.needs_port || target.port.is_some() {
        vec![Resource::Port { preferred: target.port }]
    } else {
        vec![]
    }
}

/// Whether `argv` runs xcodebuild or tuist (or `xcrun xcodebuild`), whose output `Xcode`'s rules
/// read.
// ponytail: argv[0] (and xcrun's argv[1]) only: `sh -c "…xcodebuild…"`, a script or `env X=1
// xcodebuild` don't match, so their output gets the generic heuristic; look inside `sh -c` too if
// that misclassifies.
pub(crate) fn runs_xcode(argv: &[String]) -> bool {
    let base = |word: &String| {
        Path::new(word)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    match argv {
        [first, ..] if matches!(base(first).as_str(), "xcodebuild" | "tuist") => true,
        [first, second, ..] => base(first) == "xcrun" && second == "xcodebuild",
        _ => false,
    }
}

/// Whether `argv` runs cargo (`argv[0]` only, as `runs_xcode`), whose progress bar `CargoTool`
/// reads.
pub(crate) fn runs_cargo(argv: &[String]) -> bool {
    argv.first()
        .is_some_and(|first| Path::new(first).file_name().is_some_and(|n| n == "cargo"))
}

/// The command `target` runs, as words: an exec's own `args`; a task's `collie.toml` line split on
/// whitespace; else none.
pub(crate) fn command_of(target: &Target, args: &[String]) -> Vec<String> {
    match (target.ecosystem.as_str(), target.kind.as_str()) {
        ("task", "exec") => args.to_vec(),
        ("task", _) => config(&target.dir)
            .ok()
            .and_then(|config| {
                config
                    .tasks
                    .get(&target.name)
                    .map(|task| task.cmd.split_whitespace().map(String::from).collect())
            })
            .unwrap_or_default(),
        _ => vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::testkit::*;
    use super::*;

    #[test]
    fn xcodebuild_and_tuist_commands_are_recognised() {
        let argv = |line: &str| line.split_whitespace().map(String::from).collect::<Vec<_>>();
        for yes in [
            "xcodebuild -scheme X",
            "/usr/bin/xcodebuild",
            "xcrun xcodebuild -list",
            "tuist",
            "tuist test --foo",
        ] {
            assert!(runs_xcode(&argv(yes)), "{yes}");
        }
        for no in ["xcrun simctl list", "cargo test", "sh -c 'xcodebuild'", ""] {
            assert!(!runs_xcode(&argv(no)), "{no}");
        }
        let exec = Target {
            name: "b".into(),
            ecosystem: "task".into(),
            dir: "/w".into(),
            kind: "exec".into(),
            package: None,
            needs_port: false,
            port: None,
            cargo_target_dir: None,
            offload: None,
            profile: None,
        };
        assert_eq!(command_of(&exec, &argv("tuist test")), argv("tuist test"));
    }

    #[test]
    fn broken_ecosystem_does_not_hide_others() {
        let targets = detect_all(&fixture("broken-cargo")).unwrap();
        assert_eq!(
            targets
                .iter()
                .map(|target| (target.ecosystem.as_str(), target.name.as_str()))
                .collect::<Vec<_>>(),
            [("node", "dev")]
        );
    }
}

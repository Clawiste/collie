use crate::daemon::coded;
use anyhow::Result;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// `collie.toml`: `[targets.<name>]` overrides, `[tasks.<name>]` declared tasks and `[prepare]`.
#[derive(Deserialize, Default)]
pub(super) struct Config {
    #[serde(default)]
    pub(super) targets: HashMap<String, Overrides>,
    #[serde(default)]
    pub(super) tasks: BTreeMap<String, TaskDef>,
    prepare: Option<Prepare>,
}

/// `[prepare]`: a command that brings generated project files up to date (`tuist generate`,
/// `xcodegen`, `pod install`). The daemon runs it before a target builds, in the dir of the
/// `collie.toml` that declares it, when a `watch` path changed since it last succeeded (always when
/// `watch` is empty).
#[derive(Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Prepare {
    pub cmd: String,
    /// Paths relative to that dir; a directory counts everything under it, so adding or removing a
    /// file in it counts.
    #[serde(default)]
    pub watch: Vec<String>,
}

/// The `[prepare]` of the nearest `collie.toml` at or above `dir`, with that file's dir.
pub(crate) fn prepare_of(dir: &Path) -> Result<Option<(PathBuf, Prepare)>> {
    let Some(root) = dir.ancestors().find(|ancestor| ancestor.join("collie.toml").is_file()) else {
        return Ok(None);
    };
    Ok(config(root)?.prepare.map(|prepare| (root.to_path_buf(), prepare)))
}

/// The newest modification time among `watch` (relative to `root`), recursing into directories;
/// None when none exist.
pub(crate) fn newest_change(root: &Path, watch: &[String]) -> Option<SystemTime> {
    fn walk(path: &Path, newest: &mut Option<SystemTime>) {
        let Ok(meta) = fs::symlink_metadata(path) else {
            return;
        };
        if let Ok(time) = meta.modified() {
            *newest = (*newest).max(Some(time));
        }
        if meta.is_dir() {
            for entry in fs::read_dir(path).into_iter().flatten().flatten() {
                walk(&entry.path(), newest);
            }
        }
    }
    let mut newest = None;
    for w in watch {
        walk(&root.join(w), &mut newest);
    }
    newest
}

#[derive(Deserialize)]
pub(super) struct Overrides {
    pub(super) port: Option<u16>,
    pub(super) needs_port: Option<bool>,
    pub(super) offload: Option<bool>,
}

#[derive(Deserialize)]
pub(super) struct TaskDef {
    pub(super) cmd: String,
    pub(super) offload: Option<bool>,
}

/// `dir`'s `collie.toml`; empty when there is none. Code `bad_config` when it can't be read or
/// parsed.
pub(super) fn config(dir: &Path) -> Result<Config> {
    let path = dir.join("collie.toml");
    let bad = |err: &dyn fmt::Display| coded("bad_config", format!("{}: {err}", path.display()));
    match fs::read_to_string(&path) {
        Ok(text) => toml::from_str(&text).map_err(|err| bad(&err)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Config::default()),
        Err(err) => Err(bad(&err)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::Coded;
    use crate::eco::testkit::*;
    use crate::eco::{Cargo, Ecosystem as _, Resource, detect_all};

    #[test]
    fn a_broken_collie_toml_fails_detection_with_bad_config() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/tmp/bad-config");
        drop(fs::remove_dir_all(&dir));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("package.json"), r#"{"scripts": {"dev": "node x.js"}}"#).unwrap();
        let err = |toml: &str| {
            fs::write(dir.join("collie.toml"), toml).unwrap();
            let err = detect_all(&dir).unwrap_err();
            (err.downcast_ref::<Coded>().unwrap().0.clone(), err.to_string())
        };
        let (code, msg) = err("[tasks.lint]\ncmd = 'unterminated\n");
        assert_eq!(code, "bad_config", "even though node still has targets");
        assert!(msg.starts_with(&format!("{}: ", dir.join("collie.toml").display())), "{msg}");
        let (mistyped_code, mistyped_msg) = err("[targets.dev]\nport = \"3000\"\n");
        assert_eq!(mistyped_code, "bad_config", "a mistyped override isn't skipped");
        assert!(mistyped_msg.contains("port"), "{mistyped_msg}");
        fs::write(dir.join("collie.toml"), "[targets.dev]\nport = 3000\n").unwrap();
        let dev = detect_all(&dir)
            .unwrap()
            .into_iter()
            .find(|target| target.name == "dev")
            .unwrap();
        assert_eq!(dev.port, Some(3000));
        fs::write(
            dir.join("collie.toml"),
            "[targets.dev]\noffload = false\n[tasks.check]\ncmd = \"true\"\noffload = true\n",
        )
        .unwrap();
        let ts = detect_all(&dir).unwrap();
        let by = |n: &str| ts.iter().find(|target| target.name == n).unwrap().offload;
        assert_eq!(
            (by("dev"), by("check")),
            (Some(false), Some(true)),
            "offload from [targets.*] and [tasks.*]"
        );
        let (clash_code, clash_msg) = err("[tasks.dev]\ncmd = \"true\"\n");
        assert_eq!(clash_code, "bad_config");
        assert!(
            clash_msg.ends_with("collie.toml: task \"dev\" clashes with node target \"dev\""),
            "{clash_msg}"
        );
    }

    #[test]
    fn collie_toml_overrides_port() {
        let target = detect_all(&fixture("cargo-ws"))
            .unwrap()
            .into_iter()
            .find(|target| target.name == "alpha")
            .unwrap();
        assert_eq!(Cargo.needs(&target), [Resource::Port { preferred: Some(3999) }]);
    }
}

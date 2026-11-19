use anyhow::Result;
use serde::Deserialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// `collie.toml`: `[targets.<name>]` overrides, `[tasks.<name>]` declared tasks and `[prepare]`.
#[derive(Deserialize, Default)]
pub(super) struct Config {
    #[serde(default)]
    pub(super) targets: HashMap<String, Overrides>,
    #[serde(default)]
    pub(super) tasks: std::collections::BTreeMap<String, TaskDef>,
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
    let Some(root) = dir.ancestors().find(|d| d.join("collie.toml").is_file()) else {
        return Ok(None);
    };
    Ok(config(root)?.prepare.map(|p| (root.to_path_buf(), p)))
}

/// The newest modification time among `watch` (relative to `root`), recursing into directories;
/// None when none exist.
pub(crate) fn newest_change(root: &Path, watch: &[String]) -> Option<std::time::SystemTime> {
    fn walk(p: &Path, newest: &mut Option<std::time::SystemTime>) {
        let Ok(m) = std::fs::symlink_metadata(p) else {
            return;
        };
        if let Ok(t) = m.modified() {
            *newest = (*newest).max(Some(t));
        }
        if m.is_dir() {
            for e in std::fs::read_dir(p).into_iter().flatten().flatten() {
                walk(&e.path(), newest);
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
    let bad = |e: &dyn std::fmt::Display| {
        crate::daemon::coded("bad_config", format!("{}: {e}", path.display()))
    };
    match std::fs::read_to_string(&path) {
        Ok(s) => toml::from_str(&s).map_err(|e| bad(&e)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
        Err(e) => Err(bad(&e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eco::testkit::*;
    use crate::eco::{Cargo, Ecosystem as _, Resource, detect_all};

    #[test]
    fn a_broken_collie_toml_fails_detection_with_bad_config() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/tmp/bad-config");
        drop(std::fs::remove_dir_all(&dir));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("package.json"), r#"{"scripts": {"dev": "node x.js"}}"#).unwrap();
        let err = |toml: &str| {
            std::fs::write(dir.join("collie.toml"), toml).unwrap();
            let e = detect_all(&dir).unwrap_err();
            (e.downcast_ref::<crate::daemon::Coded>().unwrap().0.clone(), e.to_string())
        };
        let (code, msg) = err("[tasks.lint]\ncmd = 'unterminated\n");
        assert_eq!(code, "bad_config", "even though node still has targets");
        assert!(msg.starts_with(&format!("{}: ", dir.join("collie.toml").display())), "{msg}");
        let (mistyped_code, mistyped_msg) = err("[targets.dev]\nport = \"3000\"\n");
        assert_eq!(mistyped_code, "bad_config", "a mistyped override isn't skipped");
        assert!(mistyped_msg.contains("port"), "{mistyped_msg}");
        std::fs::write(dir.join("collie.toml"), "[targets.dev]\nport = 3000\n").unwrap();
        let dev = detect_all(&dir).unwrap().into_iter().find(|t| t.name == "dev").unwrap();
        assert_eq!(dev.port, Some(3000));
        std::fs::write(
            dir.join("collie.toml"),
            "[targets.dev]\noffload = false\n[tasks.check]\ncmd = \"true\"\noffload = true\n",
        )
        .unwrap();
        let ts = detect_all(&dir).unwrap();
        let by = |n: &str| ts.iter().find(|t| t.name == n).unwrap().offload;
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
        let t = detect_all(&fixture("cargo-ws"))
            .unwrap()
            .into_iter()
            .find(|t| t.name == "alpha")
            .unwrap();
        assert_eq!(Cargo.needs(&t), [Resource::Port { preferred: Some(3999) }]);
    }
}

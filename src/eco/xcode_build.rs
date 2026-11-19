use super::{Ctx, Target, Xcode};
use crate::daemon::At as _;
use anyhow::{Result, bail};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;

impl Xcode {
    /// `xcodebuild` with the container, scheme and destination that build and showBuildSettings
    /// must share, and the caller's env with `.xcode-version`'s `DEVELOPER_DIR` (an Xcode in
    /// `apps`) over it.
    pub(super) fn xcodebuild(t: &Target, ctx: &Ctx, apps: &Path) -> Result<Command> {
        let base = || -> Result<Command> {
            let container = t.package.as_deref().unwrap_or_default();
            let flag = if container.ends_with(".xcworkspace") {
                "-workspace"
            } else {
                "-project"
            };
            let mut cmd = Command::new("xcodebuild");
            _ = cmd.envs(&ctx.env);
            if let Some(dev) = developer_dir(&t.dir, apps)? {
                _ = cmd.env("DEVELOPER_DIR", dev);
            }
            // An app scheme's tests are the target `<scheme> (test)`; detection refuses a scheme of
            // that name next to the app.
            // ponytail: a lone test-only scheme named `… (test)` loses the suffix too; keep the
            // scheme name in Target if one appears
            let scheme = if t.kind == "test" {
                t.name.strip_suffix(" (test)").unwrap_or(&t.name)
            } else {
                &t.name
            };
            _ = cmd.args([flag, container, "-scheme", scheme]).current_dir(&t.dir);
            Ok(cmd)
        };
        let mut cmd = base()?;
        if let Some(udid) = ctx.device.as_deref().or(ctx.simulator.as_deref()) {
            _ = cmd.args(["-destination", &format!("id={udid}")]);
        } else if let Some(d) = generic_destination(base()?) {
            _ = cmd.args(["-destination", d]);
        }
        Ok(cmd)
    }
}

/// Each scheme's `generic_destination`, by its `xcodebuild` args (container and scheme): asking
/// takes seconds on a big workspace.
// ponytail: a scheme whose platforms change keeps its old destination until the daemon restarts.
static DESTINATIONS: std::sync::Mutex<Vec<Destination>> = std::sync::Mutex::new(Vec::new());

type Destination = (Vec<String>, Option<&'static str>);

/// A generic destination for what scheme `xb` (an `xcodebuild` without one) builds, from its
/// targets' `SUPPORTED_PLATFORMS`; None to let xcodebuild pick.
fn generic_destination(mut xb: Command) -> Option<&'static str> {
    let key: Vec<String> = xb.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
    let cached = DESTINATIONS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, d)| *d);
    if let Some(d) = cached {
        return d;
    }
    let mut ask = || -> Option<&'static str> {
        let out = xb.args(["-showBuildSettings", "-json"]).output().ok()?;
        let all: Value = serde_json::from_slice(&out.stdout).ok()?;
        let platforms: Vec<&str> = all
            .as_array()?
            .iter()
            .filter_map(|e| e.at("buildSettings").at("SUPPORTED_PLATFORMS").as_str())
            .flat_map(|s| s.split(' '))
            .collect();
        generic_for(&platforms)
    };
    let found = ask();
    DESTINATIONS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push((key, found));
    found
}

/// The generic destination for one of `platforms` (`SUPPORTED_PLATFORMS` values): a simulator
/// before a device, which would need signing, and iOS before the others.
pub(super) fn generic_for(platforms: &[&str]) -> Option<&'static str> {
    let order = [
        ("iphonesimulator", "generic/platform=iOS Simulator"),
        ("macosx", "generic/platform=macOS"),
        ("xrsimulator", "generic/platform=visionOS Simulator"),
        ("watchsimulator", "generic/platform=watchOS Simulator"),
        ("appletvsimulator", "generic/platform=tvOS Simulator"),
    ];
    order.iter().find(|(p, _)| platforms.contains(p)).map(|(_, d)| *d)
}

/// `DEVELOPER_DIR` of the Xcode in `apps` whose version equals `.xcode-version` (nearest up from
/// `dir`); None without the file.
pub(super) fn developer_dir(dir: &Path, apps: &Path) -> Result<Option<PathBuf>> {
    let Some(want) = dir
        .ancestors()
        .find_map(|d| std::fs::read_to_string(d.join(".xcode-version")).ok())
    else {
        return Ok(None);
    };
    let want = want.trim();
    let mut have = vec![];
    for e in std::fs::read_dir(apps)?.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if !(name.starts_with("Xcode") && Path::new(&name).extension().is_some_and(|x| x == "app"))
        {
            continue;
        }
        let plist =
            std::fs::read_to_string(e.path().join("Contents/version.plist")).unwrap_or_default();
        let version = plist
            .split("<key>CFBundleShortVersionString</key>")
            .nth(1)
            .and_then(|s| s.split("<string>").nth(1));
        let version = version.and_then(|s| s.split("</string>").next()).unwrap_or_default();
        if version == want {
            return Ok(Some(e.path().join("Contents/Developer")));
        }
        have.push(format!("{version} at {}", e.path().display()));
    }
    have.sort();
    bail!(
        ".xcode-version wants Xcode {want}, installed: {}; install it with `xcodes install {want}`",
        have.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eco::testkit::*;
    use crate::eco::{Ecosystem as _, caller_developer_dir};
    use std::collections::HashMap;

    #[test]
    fn xcode_version_picks_the_matching_xcode() {
        let tmp = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/tmp/xcode-version");
        drop(std::fs::remove_dir_all(&tmp));
        let (apps, proj) = (tmp.join("Applications"), tmp.join("proj/sub"));
        for (app, v) in [
            ("Xcode-27.0.0-release.candidate.app", "27.0"),
            ("Xcode-27.1.0.app", "27.1"),
        ] {
            std::fs::create_dir_all(apps.join(app).join("Contents")).unwrap();
            let plist = format!(
                "<dict>\n\t<key>CFBundleShortVersionString</key>\n\t<string>{v}</string>\n</dict>"
            );
            std::fs::write(apps.join(app).join("Contents/version.plist"), plist).unwrap();
        }
        std::fs::create_dir_all(&proj).unwrap();
        assert_eq!(developer_dir(&proj, &apps).unwrap(), None);
        // The caller's env reaches showBuildSettings and simctl; a pinned Xcode wins over its
        // DEVELOPER_DIR.
        let env: HashMap<String, String> = [("DEVELOPER_DIR", "/caller"), ("FOO", "1")]
            .map(|(k, v)| (k.into(), v.into()))
            .into();
        let ctx = Ctx {
            simulator: Some("U".into()),
            env: env.clone(),
            ..Default::default()
        };
        let t = Target {
            dir: proj.clone(),
            package: Some("A.xcworkspace".into()),
            ..Xcode.detect(&fixture("xcode-ws")).unwrap()[0].clone()
        };
        let envs = |target: &Target| -> HashMap<String, String> {
            let cmd = Xcode::xcodebuild(target, &ctx, &apps).unwrap();
            cmd.get_envs()
                .map(|(k, v)| (k.to_string_lossy().into(), v.unwrap().to_string_lossy().into()))
                .collect()
        };
        assert_eq!(
            (envs(&t)["DEVELOPER_DIR"].as_str(), envs(&t)["FOO"].as_str()),
            ("/caller", "1")
        );
        assert_eq!(caller_developer_dir(&proj, &env).as_deref(), Some("/caller"));
        std::fs::write(tmp.join("proj/.xcode-version"), "27.0\n").unwrap();
        assert_eq!(
            developer_dir(&proj, &apps).unwrap(),
            Some(apps.join("Xcode-27.0.0-release.candidate.app/Contents/Developer"))
        );
        let pinned = apps.join("Xcode-27.0.0-release.candidate.app/Contents/Developer");
        assert_eq!(envs(&t)["DEVELOPER_DIR"], pinned.to_string_lossy());
        assert_eq!(caller_developer_dir(&proj, &env), None);
        std::fs::write(tmp.join("proj/.xcode-version"), "99.0").unwrap();
        let e = developer_dir(&proj, &apps).unwrap_err().to_string();
        for want in [
            "Xcode 99.0",
            "27.0 at ",
            "27.1 at ",
            "Xcode-27.1.0.app",
            "xcodes install 99.0",
        ] {
            assert!(e.contains(want), "{e}");
        }
    }
}

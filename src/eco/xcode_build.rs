use super::{Ctx, Target, Xcode};
use crate::daemon::{At as _, inherit_stdio_only};
use anyhow::{Result, bail};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::PoisonError;

impl Xcode {
    /// `xcodebuild` with the container, scheme, configuration and destination that build and
    /// showBuildSettings must share, and the caller's env with `.xcode-version`'s `DEVELOPER_DIR`
    /// (an Xcode in `apps`) over it.
    pub(super) fn xcodebuild(target: &Target, ctx: &Ctx, apps: &Path) -> Result<Command> {
        let base = || -> Result<Command> {
            let container = target.package.as_deref().unwrap_or_default();
            let flag = if container.ends_with(".xcworkspace") {
                "-workspace"
            } else {
                "-project"
            };
            let mut cmd = Command::new("xcodebuild");
            _ = cmd.envs(&ctx.env);
            if let Some(dev) = developer_dir(&target.dir, apps)? {
                _ = cmd.env("DEVELOPER_DIR", dev);
            }
            // An app scheme's tests are the target `<scheme> (test)`; detection refuses a scheme of
            // that name next to the app.
            // ponytail: a lone test-only scheme named `… (test)` loses the suffix too; keep the
            // scheme name in Target if one appears
            let scheme = if target.kind == "test" {
                target.name.strip_suffix(" (test)").unwrap_or(&target.name)
            } else {
                &target.name
            };
            _ = cmd.args([flag, container, "-scheme", scheme]).current_dir(&target.dir);
            Ok(cmd)
        };
        let mut cmd = base()?;
        if let Some(configuration) = &ctx.profile.configuration {
            _ = cmd.args(["-configuration", configuration]);
        }
        if let Some(udid) = ctx.device.as_deref().or(ctx.simulator.as_deref()) {
            _ = cmd.args(["-destination", &format!("id={udid}")]);
        } else if let Some(dest) = generic_destination(base()?) {
            _ = cmd.args(["-destination", dest]);
        }
        Ok(cmd)
    }
}

/// Each scheme's `generic_destination`, by its `xcodebuild` args (container and scheme): asking
/// takes seconds on a big workspace.
// ponytail: a scheme whose platforms change keeps its old destination until the daemon restarts.
static DESTINATIONS: Mutex<Vec<Destination>> = Mutex::new(Vec::new());

type Destination = (Vec<String>, Option<&'static str>);

/// A generic destination for what scheme `xb` (an `xcodebuild` without one) builds, from its
/// targets' `SUPPORTED_PLATFORMS`; None to let xcodebuild pick.
fn generic_destination(mut xb: Command) -> Option<&'static str> {
    let key: Vec<String> = xb.get_args().map(|arg| arg.to_string_lossy().into_owned()).collect();
    let cached = DESTINATIONS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .find(|(args, _)| *args == key)
        .map(|(_, dest)| *dest);
    if let Some(dest) = cached {
        return dest;
    }
    let mut ask = || -> Option<&'static str> {
        let out = inherit_stdio_only(&mut xb)
            .args(["-showBuildSettings", "-json"])
            .output()
            .ok()?;
        let all: Value = serde_json::from_slice(&out.stdout).ok()?;
        let platforms: Vec<&str> = all
            .as_array()?
            .iter()
            .filter_map(|entry| entry.at("buildSettings").at("SUPPORTED_PLATFORMS").as_str())
            .flat_map(|list| list.split(' '))
            .collect();
        generic_for(&platforms)
    };
    let found = ask();
    DESTINATIONS.lock().unwrap_or_else(PoisonError::into_inner).push((key, found));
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
    order
        .iter()
        .find(|(platform, _)| platforms.contains(platform))
        .map(|(_, dest)| *dest)
}

/// `DEVELOPER_DIR` of the Xcode in `apps` whose version equals `.xcode-version` (nearest up from
/// `dir`); None without the file.
pub(super) fn developer_dir(dir: &Path, apps: &Path) -> Result<Option<PathBuf>> {
    let Some(want) = dir
        .ancestors()
        .find_map(|ancestor| fs::read_to_string(ancestor.join(".xcode-version")).ok())
    else {
        return Ok(None);
    };
    let wanted = want.trim();
    let mut have = vec![];
    for entry in fs::read_dir(apps)?.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !(name.starts_with("Xcode") && Path::new(&name).extension().is_some_and(|x| x == "app"))
        {
            continue;
        }
        let plist =
            fs::read_to_string(entry.path().join("Contents/version.plist")).unwrap_or_default();
        let version = plist
            .split("<key>CFBundleShortVersionString</key>")
            .nth(1)
            .and_then(|text| text.split("<string>").nth(1));
        let found = version.and_then(|text| text.split("</string>").next()).unwrap_or_default();
        if found == wanted {
            return Ok(Some(entry.path().join("Contents/Developer")));
        }
        have.push(format!("{found} at {}", entry.path().display()));
    }
    have.sort();
    bail!(
        ".xcode-version wants Xcode {wanted}, installed: {}; install it with \
        `xcodes install {wanted}`",
        have.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eco::testkit::*;
    use crate::eco::{Ecosystem as _, Profile, caller_developer_dir};
    use std::collections::HashMap;

    #[test]
    fn a_profiles_configuration_reaches_every_xcodebuild() {
        let app = &Xcode.detect(&fixture("xcode-ws")).unwrap()[0];
        let ctx = Ctx {
            simulator: Some("U".into()),
            profile: Profile {
                configuration: Some("Release".into()),
                ..Profile::default()
            },
            ..Default::default()
        };
        let xb = Xcode::xcodebuild(app, &ctx, Path::new("/Applications")).unwrap();
        let args: Vec<String> =
            xb.get_args().map(|arg| arg.to_string_lossy().into_owned()).collect();
        assert!(
            args.windows(2).any(|pair| pair == ["-configuration", "Release"]),
            "build, the launch's showBuildSettings and test-without-building: {args:?}"
        );
    }

    #[test]
    fn xcode_version_picks_the_matching_xcode() {
        let tmp = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/tmp/xcode-version");
        drop(fs::remove_dir_all(&tmp));
        let (apps, proj) = (tmp.join("Applications"), tmp.join("proj/sub"));
        for (app, version) in [
            ("Xcode-27.0.0-release.candidate.app", "27.0"),
            ("Xcode-27.1.0.app", "27.1"),
        ] {
            fs::create_dir_all(apps.join(app).join("Contents")).unwrap();
            let plist = format!(
                "<dict>\n\t<key>CFBundleShortVersionString</key>\n\t<string>{version}</string>\n\
                </dict>"
            );
            fs::write(apps.join(app).join("Contents/version.plist"), plist).unwrap();
        }
        fs::create_dir_all(&proj).unwrap();
        assert_eq!(developer_dir(&proj, &apps).unwrap(), None);
        // The caller's env reaches showBuildSettings and simctl; a pinned Xcode wins over its
        // DEVELOPER_DIR.
        let env: HashMap<String, String> = [("DEVELOPER_DIR", "/caller"), ("FOO", "1")]
            .map(|(key, value)| (key.into(), value.into()))
            .into();
        let ctx = Ctx {
            simulator: Some("U".into()),
            env: env.clone(),
            ..Default::default()
        };
        let app = Target {
            dir: proj.clone(),
            package: Some("A.xcworkspace".into()),
            ..Xcode.detect(&fixture("xcode-ws")).unwrap()[0].clone()
        };
        let envs = |target: &Target| -> HashMap<String, String> {
            let cmd = Xcode::xcodebuild(target, &ctx, &apps).unwrap();
            cmd.get_envs()
                .map(|(key, value)| {
                    (key.to_string_lossy().into(), value.unwrap().to_string_lossy().into())
                })
                .collect()
        };
        assert_eq!(
            (envs(&app)["DEVELOPER_DIR"].as_str(), envs(&app)["FOO"].as_str()),
            ("/caller", "1")
        );
        assert_eq!(caller_developer_dir(&proj, &env).as_deref(), Some("/caller"));
        fs::write(tmp.join("proj/.xcode-version"), "27.0\n").unwrap();
        assert_eq!(
            developer_dir(&proj, &apps).unwrap(),
            Some(apps.join("Xcode-27.0.0-release.candidate.app/Contents/Developer"))
        );
        let pinned = apps.join("Xcode-27.0.0-release.candidate.app/Contents/Developer");
        assert_eq!(envs(&app)["DEVELOPER_DIR"], pinned.to_string_lossy());
        assert_eq!(caller_developer_dir(&proj, &env), None);
        fs::write(tmp.join("proj/.xcode-version"), "99.0").unwrap();
        let err = developer_dir(&proj, &apps).unwrap_err().to_string();
        for want in [
            "Xcode 99.0",
            "27.0 at ",
            "27.1 at ",
            "Xcode-27.1.0.app",
            "xcodes install 99.0",
        ] {
            assert!(err.contains(want), "{err}");
        }
    }
}

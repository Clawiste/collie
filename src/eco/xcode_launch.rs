use super::xcode::on_simulator;
use super::{Ctx, Target, Xcode};
use crate::daemon::inherit_stdio_only;
use anyhow::{Context as _, Result, ensure};
use serde_json::Value;
use std::path::Path;
use std::process::Command;

/// On the booted device (`on_simulator`), streams the app's unified log, installs and launches it,
/// and runs until the app exits. Args: udid, app path, bundle id, executable name, `1` to open the
/// device in `DeviceHub`, then the app's own. Opening goes through `DeviceHub`'s (undocumented)
/// `devices:` URL (a simulator's `CoreDevice` id is its UDID): `DeviceHub` ignores a
/// `-CurrentDeviceUDID` argument. The app's stdout/stderr go to files that are followed only after
/// simctl's `<bundle id>: <pid>` line is printed, so no app output can come before that line. The
/// pid is a host process, so `kill -0` sees it exit. The files live under ~/Library because the
/// simulator maps `/tmp` and `/var/folders` (`$TMPDIR`) into the device's own data directory. Each
/// run removes the dirs of runs whose script is gone (killed with SIGKILL, so its EXIT trap never
/// ran).
const LAUNCH: &str = include_str!("xcode_launch.sh");

/// Installs and launches the app on a physical device and runs until it exits. Args: udid, app
/// path, bundle id, then the app's own. `--console` bridges the app's streams only "if the app is
/// not already running", hence `--terminate-existing`; a TERM to devicectl is forwarded to the
/// app. No `-e` (it overrides every `DEVICECTL_CHILD_*`), no `-j -` (refused with `--console`).
const LAUNCH_DEVICE: &str = include_str!("xcode_launch_device.sh");

impl Xcode {
    pub(super) fn launch(target: &Target, ctx: &Ctx) -> Result<Command> {
        let mut xb = Self::xcodebuild(target, ctx, Path::new("/Applications"))?;
        let out = inherit_stdio_only(&mut xb).args(["-showBuildSettings", "-json"]).output()?;
        ensure!(
            out.status.success(),
            "xcodebuild -showBuildSettings: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
        let all: Value = serde_json::from_slice(&out.stdout)?;
        let found = all
            .as_array()
            .into_iter()
            .flatten()
            .map(|entry| &entry["buildSettings"])
            .find(|settings| settings["WRAPPER_EXTENSION"] == "app");
        let settings = found.context("scheme builds no .app")?;
        Ok(Self::launch_script(target, ctx, settings, &xb))
    }

    /// The launch script for app `settings` (its build settings), with `xb`'s env.
    pub(super) fn launch_script(
        target: &Target,
        ctx: &Ctx,
        settings: &Value,
        xb: &Command,
    ) -> Command {
        let get = |key: &str| settings[key].as_str().unwrap_or_default().to_owned();
        let app = format!("{}/{}", get("TARGET_BUILD_DIR"), get("WRAPPER_NAME"));
        let mut cmd = Command::new("sh");
        let bundle = get("PRODUCT_BUNDLE_IDENTIFIER");
        let mut app_args = vec![];
        if let Some(language) = &ctx.profile.language {
            app_args.extend(["-AppleLanguages".to_owned(), format!("({language})")]);
        }
        if let Some(region) = &ctx.profile.region {
            app_args.extend(["-AppleLocale".to_owned(), region.clone()]);
        }
        if let Some(udid) = &ctx.device {
            _ = cmd
                .args(["-c", LAUNCH_DEVICE, "sh", udid, &app, &bundle])
                .current_dir(&target.dir);
            // devicectl would read a leading-dash app arg as its own option; its first `--` ends
            // them and isn't passed on.
            if !app_args.is_empty() {
                _ = cmd.arg("--");
            }
        } else {
            let udid = ctx.simulator.clone().unwrap_or_default();
            let head = if ctx.head { "1" } else { "0" };
            _ = cmd
                .args([
                    "-c",
                    LAUNCH,
                    "sh",
                    &udid,
                    &app,
                    &bundle,
                    &get("EXECUTABLE_NAME"),
                    head,
                ])
                .current_dir(&target.dir);
        }
        _ = cmd.args(app_args);
        for (key, set) in xb.get_envs() {
            if let Some(value) = set {
                _ = cmd.env(key, value);
            }
        }
        if ctx.device.is_some() {
            // A device has no `log stream` for collie to follow: this has the app mirror its
            // `Logger` output to stderr, which `--console` bridges, debug level included (DT_MODE
            // alone mirrors info and up). Set here so it beats the caller's env.
            _ = cmd
                .env("DEVICECTL_CHILD_OS_ACTIVITY_DT_MODE", "enable")
                .env("DEVICECTL_CHILD_OS_ACTIVITY_MODE", "debug");
        }
        on_simulator(ctx, cmd)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eco::Profile;
    use crate::eco::config::Appearance;
    use serde_json::json;

    #[test]
    fn a_profile_reaches_the_simulator_and_the_apps_launch_args() {
        let target = Target {
            name: "A".into(),
            ecosystem: "xcode".into(),
            dir: "/w".into(),
            kind: "app".into(),
            package: None,
            needs_port: false,
            port: None,
            cargo_target_dir: None,
            offload: None,
            profile: None,
        };
        let german = Profile {
            language: Some("de".into()),
            region: Some("de_DE".into()),
            location: Some("52.5200,13.4050".into()),
            appearance: Some(Appearance::Dark),
            configuration: Some("Release".into()),
        };
        let settings = json!({
            "TARGET_BUILD_DIR": "/b/Release-iphonesimulator",
            "WRAPPER_NAME": "A.app",
            "PRODUCT_BUNDLE_IDENTIFIER": "a.b",
            "EXECUTABLE_NAME": "A"
        });
        let args = |ctx: &Ctx| {
            Xcode::launch_script(&target, ctx, &settings, &Command::new("xcodebuild"))
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join(" ")
        };
        let sim = args(&Ctx {
            simulator: Some("U".into()),
            profile: german.clone(),
            ..Default::default()
        });
        assert!(
            sim.contains("xcrun simctl bootstatus")
                && sim.contains(" sh U dark 52.5200,13.4050 appearance,location sh -c "),
            "booted, and the simulator-wide keys set, before the launch script runs: {sim}"
        );
        assert!(
            sim.ends_with(
                " sh U /b/Release-iphonesimulator/A.app a.b A 0 -AppleLanguages (de) -AppleLocale \
                de_DE"
            ),
            "{sim}"
        );
        let phone = args(&Ctx {
            device: Some("P".into()),
            profile: german,
            ..Default::default()
        });
        assert!(
            phone.ends_with(
                " sh P /b/Release-iphonesimulator/A.app a.b -- -AppleLanguages (de) -AppleLocale \
                de_DE"
            ),
            "{phone}"
        );
        assert!(!phone.contains("bootstatus"), "a device gets no simulator-wide keys: {phone}");
        let plain = args(&Ctx {
            device: Some("P".into()),
            ..Default::default()
        });
        assert!(plain.ends_with(" sh P /b/Release-iphonesimulator/A.app a.b"), "{plain}");
    }
}

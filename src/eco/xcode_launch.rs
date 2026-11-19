use super::{Ctx, Target, Xcode};
use anyhow::{Context as _, Result, ensure};
use serde_json::Value;
use std::path::Path;
use std::process::Command;

/// Boots the device, streams the app's unified log, installs and launches it, and runs until the
/// app exits. Args: udid, app path, bundle id, executable name, `1` to open the device in
/// `DeviceHub`. That goes through `DeviceHub`'s (undocumented) `devices:` URL (a simulator's
/// `CoreDevice` id is its UDID): `DeviceHub` ignores a `-CurrentDeviceUDID` argument. The app's
/// stdout/stderr go to files that are followed only after simctl's `<bundle id>: <pid>` line is
/// printed, so no app output can come before that line. The pid is a host process, so `kill -0`
/// sees it exit. The files live under ~/Library because the simulator maps `/tmp` and
/// `/var/folders` (`$TMPDIR`) into the device's own data directory. Each run removes the dirs of
/// runs whose script is gone (killed with SIGKILL, so its EXIT trap never ran).
const LAUNCH: &str = r#"
xcrun simctl bootstatus "$1" -b || exit 1
[ "$5" = 1 ] && open "devices://device/open?id=$1"
for d in "$HOME"/Library/Caches/collie.*.*; do
  p=${d##*/collie.}; p=${p%%.*}
  case $p in ''|*[!0-9]*) continue ;; esac
  [ -d "$d" ] && ! kill -0 "$p" 2>/dev/null && rm -rf "$d"
done
out=$(mktemp -d "$HOME/Library/Caches/collie.$$.XXXXXX") || exit 1
trap 'kill $log $tails 2>/dev/null; rm -rf "$out"' EXIT
trap 'exit 143' TERM INT
xcrun simctl spawn "$1" log stream --style ndjson --level debug --predicate "process == \"$4\"" &
log=$!
xcrun simctl install "$1" "$2" || exit 1
# As Xcode does: with stdout a file, print() would otherwise only show up when its buffer fills or
# the app exits.
export SIMCTL_CHILD_NSUnbufferedIO="${SIMCTL_CHILD_NSUnbufferedIO:-YES}"
# The first launch on a freshly slimmed device (simslim 0.13, iOS 27.0) takes ~6 s and often fails
# "did not return a process handle" (NSPOSIXErrorDomain 3) though the app did start; so does a
# relaunch that terminates that app. Asking again without terminating gets the running app's pid (or
# launches it, if it really didn't start).
udid=$1 bundle=$3
launch() {
  xcrun simctl launch "$@" --stdout="$out/stdout" --stderr="$out/stderr" "$udid" "$bundle"
}
if ! launched=$(launch --terminate-running-process 2>"$out/launch"); then
  cat "$out/launch" >&2
  grep -q "did not return a process handle" "$out/launch" || exit 1
  echo "collie: launch failed, retrying"
  sleep 1
  launched=$(launch) || exit 1
fi
echo "$launched"
tail -F -n +1 "$out/stdout" 2>/dev/null & tails=$!
tail -F -n +1 "$out/stderr" >&2 2>/dev/null & tails="$tails $!"
while kill -0 "${launched##*: }" 2>/dev/null; do sleep 1; done
sleep 1
"#;

/// Installs and launches the app on a physical device and runs until it exits. Args: udid, app
/// path, bundle id. `--console` bridges the app's streams only "if the app is not already running",
/// hence `--terminate-existing`; a TERM to devicectl is forwarded to the app. No `-e` (it overrides
/// every `DEVICECTL_CHILD_*`), no `-j -` (refused with `--console`).
const LAUNCH_DEVICE: &str = r#"
xcrun devicectl device install app --device "$1" "$2" || exit 1
export DEVICECTL_CHILD_NSUnbufferedIO="${DEVICECTL_CHILD_NSUnbufferedIO:-YES}"
exec xcrun devicectl device process launch --console --terminate-existing --device "$1" "$3"
"#;

impl Xcode {
    pub(super) fn launch(t: &Target, ctx: &Ctx) -> Result<Command> {
        let mut xb = Self::xcodebuild(t, ctx, Path::new("/Applications"))?;
        let out = xb.args(["-showBuildSettings", "-json"]).output()?;
        ensure!(
            out.status.success(),
            "xcodebuild -showBuildSettings: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
        let all: Value = serde_json::from_slice(&out.stdout)?;
        let s = all
            .as_array()
            .into_iter()
            .flatten()
            .map(|e| &e["buildSettings"])
            .find(|s| s["WRAPPER_EXTENSION"] == "app");
        let s = s.context("scheme builds no .app")?;
        Ok(Self::launch_script(t, ctx, s, &xb))
    }

    /// The launch script for app `settings` (its build settings), with `xb`'s env.
    pub(super) fn launch_script(t: &Target, ctx: &Ctx, s: &Value, xb: &Command) -> Command {
        let get = |k: &str| s[k].as_str().unwrap_or_default().to_owned();
        let app = format!("{}/{}", get("TARGET_BUILD_DIR"), get("WRAPPER_NAME"));
        let mut cmd = Command::new("sh");
        let bundle = get("PRODUCT_BUNDLE_IDENTIFIER");
        if let Some(udid) = &ctx.device {
            cmd.args(["-c", LAUNCH_DEVICE, "sh", udid, &app, &bundle]).current_dir(&t.dir);
        } else {
            let udid = ctx.simulator.clone().unwrap_or_default();
            let head = if ctx.head { "1" } else { "0" };
            cmd.args([
                "-c",
                LAUNCH,
                "sh",
                &udid,
                &app,
                &bundle,
                &get("EXECUTABLE_NAME"),
                head,
            ])
            .current_dir(&t.dir);
        }
        for (k, v) in xb.get_envs() {
            if let Some(v) = v {
                cmd.env(k, v);
            }
        }
        if ctx.device.is_some() {
            // A device has no `log stream` for collie to follow: this has the app mirror its
            // `Logger` output to stderr, which `--console` bridges, debug level included (DT_MODE
            // alone mirrors info and up). Set here so it beats the caller's env.
            cmd.env("DEVICECTL_CHILD_OS_ACTIVITY_DT_MODE", "enable");
            cmd.env("DEVICECTL_CHILD_OS_ACTIVITY_MODE", "debug");
        }
        cmd
    }
}

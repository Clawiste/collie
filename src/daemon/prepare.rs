use super::exec::exec;
use super::output::{Sink, emit};
use super::remote::moved;
use super::update::{REQUEST, prepare_id};
use super::{Shared, St, coded, now_ms, unix_ms};
use crate::eco::{self, Ecosystem, Level, Source};
use crate::logs::{LogFile, Record};
use anyhow::{Context as _, Result, bail};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::Mutex;
use std::time::UNIX_EPOCH;
use tokio::process::Command as AsyncCommand;
use tokio::sync::Mutex as AsyncMutex;

/// Serialises `[prepare]` runs and `prepared.json`: two builds in one repo mustn't generate its
/// project at once.
// ponytail: one lock for every repo; per repo if prepares in different repos queue behind each
// other noticeably.
pub(super) static PREPARE: AsyncMutex<()> = AsyncMutex::const_new(());

/// The `[prepare]` covering `dir` when it is due: it never succeeded, has no `watch`, or a watched
/// path changed after it last did (`prepared.json` in the state dir, by the declaring dir).
pub(super) fn prepare_due(state: &Path, dir: &Path) -> Result<Option<(PathBuf, eco::Prepare)>> {
    let Some((root, prep)) = eco::prepare_of(dir)? else {
        return Ok(None);
    };
    let stamps: HashMap<String, u64> = fs::read(state.join("prepared.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    let changed = |at: u64| {
        let newest = eco::newest_change(&root, &prep.watch);
        newest.is_some_and(|time| unix_ms(time.duration_since(UNIX_EPOCH).unwrap_or_default()) > at)
    };
    let due = match stamps.get(&*root.to_string_lossy()) {
        Some(&at) => prep.watch.is_empty() || changed(at),
        None => true,
    };
    Ok(due.then_some((root, prep)))
}

/// Records that `root`'s `[prepare]` succeeded now. Taken at the end, not the start: the command
/// itself may write under a watched dir (`tuist generate` writes each module's `.xcodeproj`).
pub(super) fn prepared(state: &Path, root: &Path) {
    let path = state.join("prepared.json");
    let mut stamps: HashMap<String, u64> = fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    _ = stamps.insert(root.to_string_lossy().into(), now_ms());
    if let Err(err) = fs::write(&path, json!(stamps).to_string()) {
        elog!("collie: couldn't write {}: {err}", path.display());
    }
}

/// Runs the `[prepare]` covering `dir` when due, logged as build output of process `id`; Err with
/// its exit (None: it couldn't run) when it fails.
pub(super) async fn prepare(
    daemon: &Shared,
    id: &str,
    log: &Mutex<LogFile>,
    ecosystem: &dyn Ecosystem,
    dir: &Path,
    env: &HashMap<String, String>,
) -> Result<(), Option<ExitStatus>> {
    let _g = PREPARE.lock().await;
    let say = |level, line: String| {
        emit(
            daemon,
            id,
            log,
            Record {
                ts: now_ms(),
                source: Source::Build,
                level,
                line,
            },
        );
    };
    let (root, prep) = match prepare_due(&daemon.dir, dir) {
        Ok(Some(due)) => due,
        Ok(None) => return Ok(()),
        Err(x) => {
            say(Level::Error, format!("collie: {x:#}"));
            return Err(None);
        }
    };
    say(Level::Info, format!("collie: prepare: {} (in {})", prep.cmd, root.display()));
    let mut cmd = Command::new("sh");
    _ = cmd.args(["-c", &prep.cmd]).current_dir(&root);
    let status = exec(Sink { daemon, id, log, ecosystem }, cmd, env, None, St::Building)
        .await
        .map(|(exit, _)| exit);
    if status.is_none() && moved(daemon, id) {
        return Err(None);
    }
    if !status.is_some_and(|exit| exit.success()) {
        say(Level::Error, "collie: prepare failed; the build didn't start".into());
        return Err(status);
    }
    prepared(&daemon.dir, &root);
    Ok(())
}

/// Runs the `[prepare]` covering `cwd` when due, outside any process (there is no target to log
/// under yet), with `params`'s env. False when none is due; error `prepare_failed` with its
/// output's tail when it fails.
pub(super) async fn prepare_up_front(daemon: &Shared, cwd: &Path, params: &Value) -> Result<bool> {
    let _g = PREPARE.lock().await;
    let Some((root, prep)) = prepare_due(&daemon.dir, cwd)? else {
        return Ok(false);
    };
    let env: HashMap<String, String> =
        serde_json::from_value(params["env"].clone()).unwrap_or_default();
    let mut cmd = AsyncCommand::new("sh");
    let id = REQUEST.try_with(|key| prepare_id(*key)).unwrap_or_default();
    _ = cmd
        .args(["-c", &prep.cmd])
        .current_dir(&root)
        .envs(env)
        .env("COLLIE_RUN", id)
        .stdin(Stdio::null());
    let out = cmd.output().await.with_context(|| format!("prepare: {}", prep.cmd))?;
    if !out.status.success() {
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stderr),
            String::from_utf8_lossy(&out.stdout)
        );
        let mut tail: Vec<&str> = text.lines().rev().take(20).collect();
        tail.reverse();
        bail!(coded(
            "prepare_failed",
            format!(
                "prepare `{}` in {} failed ({}):\n{}",
                prep.cmd,
                root.display(),
                out.status,
                tail.join("\n")
            )
        ));
    }
    prepared(&daemon.dir, &root);
    Ok(true)
}

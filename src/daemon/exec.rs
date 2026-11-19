use super::history::{prune_soon, record};
use super::leases::Lease;
use super::output::{Sink, emit, emit_line, pump};
use super::problems::save_problems;
use super::remote::{moved, remote_stop};
use super::results::save_results;
use super::run::{adopt, with_udid};
use super::slots::Slot;
use super::{D, Proc, Scope, St, Stage, State, now_ms, unix_ms};
use crate::builds;
use crate::eco::{self, Ctx, Ecosystem, Level, Source, Target};
use crate::logs::{LogFile, Record};
use anyhow::Result;
use serde_json::json;
use std::collections::HashMap;
use std::os::unix::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};
use tokio::sync::oneshot;
use tokio::time::sleep;

pub(super) async fn kill_group(pgid: u32) {
    let sig = |s: &str| {
        tokio::process::Command::new("kill")
            .args(["-s", s, "--", &format!("-{pgid}")])
            .stderr(Stdio::null())
            .status()
    };
    drop(sig("TERM").await);
    for _ in 0..30 {
        if !sig("0").await.is_ok_and(|s| s.success()) {
            return;
        }
        sleep(Duration::from_millis(100)).await;
    }
    drop(sig("KILL").await);
}

/// When process `pid` started (`ps`'s `lstart`, to the second); None once it is gone. With the pid
/// it names one process: a reused pid would also need the same start second.
pub(super) fn started(pid: u32) -> Option<String> {
    let out = std::process::Command::new("ps")
        .env("LC_ALL", "C")
        .args(["-o", "lstart=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    let s = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    (out.status.success() && !s.is_empty()).then_some(s)
}

/// The recorded groups whose leader is still the process recorded, so a pid reused since is left
/// alone.
// ponytail: a group whose leader exited while its members live on is missed; walk `ps -g` members
// if that bites
pub(super) fn survivors(
    groups: &[(u32, String)],
    started: impl Fn(u32) -> Option<String>,
) -> Vec<u32> {
    groups
        .iter()
        .filter(|(g, at)| started(*g).as_ref() == Some(at))
        .map(|(g, _)| *g)
        .collect()
}

/// Removes matching processes, records the live ones in the history, releases their leases and
/// kills their process groups; those on the `[remote]`, ended ones too, are stopped there.
pub(super) async fn stop_where(d: &D, pred: impl Fn(&Proc) -> bool) -> Vec<String> {
    let gone: Vec<Proc> = {
        let mut st = d.lock();
        let (gone, keep): (Vec<_>, _) =
            std::mem::take(&mut st.procs).into_iter().partition(|p| pred(p));
        st.procs = keep;
        // Here, not in `finish`: it finds the process gone. Before `changed`, so a client that sees
        // it vanish finds it in the history. ponytail: says SIGTERM even when `kill_group`
        // escalates to KILL; return its signal if that matters.
        for p in gone.iter().filter(|p| !p.ended()) {
            let mut p = p.clone();
            (p.state, p.code, p.signal, p.pid, p.ended_at, p.blocked) =
                (St::Stopped, None, Some(15), None, Some(now_ms()), false);
            record(&d.dir, &p);
        }
        let ids: Vec<u64> = gone.iter().flat_map(|p| p.leases.clone()).collect();
        let of_gone = |p: &Option<String>| gone.iter().any(|g| p.as_ref() == Some(&g.id));
        st.leases.queue.retain(|w| !of_gone(&w.process));
        st.leases.remove(|l| ids.contains(&l.id) || of_gone(&l.process), now_ms());
        gone
    };
    if !gone.is_empty() {
        d.changed();
    }
    for p in &gone {
        if let Some(pid) = p.pid {
            kill_group(pid).await;
        }
    }
    // Not yet there (no id): `start_remote` stops it once it is. Spawned: a sleeping remote mustn't
    // hold up a restart. Awaited while the daemon stops: it ends the ssh forward and drops its
    // tasks right after, stranding them there.
    let there: Vec<(&Proc, String)> = gone
        .iter()
        .filter_map(|p| Some((p, p.remote.as_ref()?["id"].as_str()?.to_owned())))
        .collect();
    if !there.is_empty()
        && let Some(r) = builds::remote(&builds::config_path())
    {
        let stops: Vec<_> = there
            .into_iter()
            .map(|(p, rid)| {
                let (d, r, t, holder) = (Arc::clone(d), r.clone(), p.t.clone(), p.holder.clone());
                tokio::spawn(async move { remote_stop(&d, &r, &t, &holder, &rid).await })
            })
            .collect();
        if d.lock().stopping {
            for s in stops {
                drop(s.await);
            }
        }
    }
    gone.into_iter().map(|p| p.id).collect()
}

/// Serialises `[prepare]` runs and `prepared.json`: two builds in one repo mustn't generate its
/// project at once.
// ponytail: one lock for every repo; per repo if prepares in different repos queue behind each
// other noticeably.
pub(super) static PREPARE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The `[prepare]` covering `dir` when it is due: it never succeeded, has no `watch`, or a watched
/// path changed after it last did (`prepared.json` in the state dir, by the declaring dir).
pub(super) fn prepare_due(state: &Path, dir: &Path) -> Result<Option<(PathBuf, eco::Prepare)>> {
    let Some((root, prep)) = eco::prepare_of(dir)? else {
        return Ok(None);
    };
    let stamps: HashMap<String, u64> = std::fs::read(state.join("prepared.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    let changed = |at: u64| {
        let newest = eco::newest_change(&root, &prep.watch);
        newest.is_some_and(|t| unix_ms(t.duration_since(UNIX_EPOCH).unwrap_or_default()) > at)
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
    let mut stamps: HashMap<String, u64> = std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    stamps.insert(root.to_string_lossy().into(), now_ms());
    if let Err(e) = std::fs::write(&path, json!(stamps).to_string()) {
        elog!("collie: couldn't write {}: {e}", path.display());
    }
}

/// Runs the `[prepare]` covering `dir` when due, logged as build output of process `id`; Err with
/// its exit (None: it couldn't run) when it fails.
async fn prepare(
    d: &D,
    id: &str,
    log: &Mutex<LogFile>,
    e: &dyn Ecosystem,
    dir: &Path,
    env: &HashMap<String, String>,
) -> Result<(), Option<ExitStatus>> {
    let _g = PREPARE.lock().await;
    let say = |level, line: String| {
        emit(
            d,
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
    let (root, prep) = match prepare_due(&d.dir, dir) {
        Ok(Some(due)) => due,
        Ok(None) => return Ok(()),
        Err(x) => {
            say(Level::Error, format!("collie: {x:#}"));
            return Err(None);
        }
    };
    say(Level::Info, format!("collie: prepare: {} (in {})", prep.cmd, root.display()));
    let mut cmd = std::process::Command::new("sh");
    cmd.args(["-c", &prep.cmd]).current_dir(&root);
    let status = exec(Sink { d, id, log, e }, cmd, env, None, St::Building).await.map(|(s, _)| s);
    if status.is_none() && moved(d, id) {
        return Err(None);
    }
    if !status.is_some_and(|s| s.success()) {
        say(Level::Error, "collie: prepare failed; the build didn't start".into());
        return Err(status);
    }
    prepared(&d.dir, &root);
    Ok(())
}

/// Reads `child`'s output (`out` and `err`) into the log until it exits: its exit, and the Xcode
/// steps its output counted.
async fn read_output(
    sink: Sink<'_>,
    child: &mut tokio::process::Child,
    out: Source,
    err: Source,
    watch: bool,
) -> (std::io::Result<ExitStatus>, Option<u64>) {
    let Sink { d, id, log, .. } = sink;
    let (mut stdout, mut stderr) =
        (child.stdout.take().expect("piped"), child.stderr.take().expect("piped"));
    let (status, drained) = {
        let pumps = async {
            tokio::join!(pump(sink, &mut stdout, out, watch), pump(sink, &mut stderr, err, watch))
        };
        tokio::pin!(pumps);
        let mut drained = None;
        let status = tokio::select! {
            status = child.wait() => status,
            both = &mut pumps => {
                drained = Some(both);
                child.wait().await
            }
        };
        // A pump ends at EOF, which never comes while a process it left running (outside its group,
        // or not killed with it) still holds the pipe; that would hold the slot and `writing` for
        // as long.
        let drained = match drained {
            Some(both) => Some(both),
            None => tokio::time::timeout(Duration::from_secs(5), &mut pumps).await.ok(),
        };
        (status, drained)
    };
    let steps = if let Some((a, b)) = drained {
        a.into_iter().chain(b).find(|pr| pr.unit == "steps").map(|pr| pr.done)
    } else {
        let line = "collie: stopped reading its output 5 s after it exited: a process it left \
                    running still holds it"
            .to_owned();
        emit(
            d,
            id,
            log,
            Record {
                ts: now_ms(),
                source: err,
                level: Level::Warn,
                line,
            },
        );
        // Drained, not closed: a closed pipe would kill the leftover with SIGPIPE on its next
        // write.
        tokio::spawn(async move {
            let (mut a, mut b) = (tokio::io::sink(), tokio::io::sink());
            drop(tokio::join!(
                tokio::io::copy(&mut stdout, &mut a),
                tokio::io::copy(&mut stderr, &mut b)
            ));
        });
        let shown = d.lock().procs.iter().find(|p| p.id == id).and_then(|p| p.progress.clone());
        shown.filter(|pr| pr["unit"] == "steps").and_then(|pr| pr["done"].as_u64())
    };
    (status, steps)
}

/// Runs one phase: its exit, and the Xcode steps it counted (`progress`); None if it could not
/// spawn or the process was stopped meanwhile. A build phase, and every phase of an exec or test
/// run, first waits for a build slot.
async fn exec(
    sink: Sink<'_>,
    cmd: std::process::Command,
    env: &HashMap<String, String>,
    port: Option<u16>,
    phase: St,
) -> Option<(ExitStatus, Option<u64>)> {
    let Sink { d, id, log, .. } = sink;
    // The adapter's env (DEVELOPER_DIR from .xcode-version) must beat the caller's, so it is
    // applied again last.
    let own: Vec<_> = cmd
        .get_envs()
        .filter_map(|(k, v)| Some((k.to_owned(), v?.to_owned())))
        .collect();
    let mut cmd = tokio::process::Command::from(cmd);
    // Line by line through the pipe unless the caller says otherwise. ponytail: C programs on stdio
    // still buffer a pipe; only a pty covers them (dropped for launches in cac2a18).
    cmd.envs([("PYTHONUNBUFFERED", "1"), ("NSUnbufferedIO", "YES")]);
    cmd.envs(env)
        .envs(own)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    if let Some(p) = port {
        cmd.env("PORT", p.to_string());
    }
    let (out, err) = if phase == St::Building {
        (Source::Build, Source::Build)
    } else {
        (Source::Stdout, Source::Stderr)
    };
    let kind = d.lock().procs.iter().find(|p| p.id == id).map(|p| p.kind.clone());
    // An app's or server's run phase holds none: it may run for hours, and its CPU isn't a build's.
    let _slot = if phase == St::Building || matches!(kind.as_deref(), Some("exec" | "test")) {
        Some(Slot::take(d, id).await?)
    } else {
        None
    };
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(x) => {
            emit(
                d,
                id,
                log,
                Record {
                    ts: now_ms(),
                    source: err,
                    level: Level::Error,
                    line: format!("spawn failed: {x}"),
                },
            );
            return None;
        }
    };
    let pid = child.id();
    let watch = {
        let mut st = d.lock();
        let watch = match st.procs.iter_mut().find(|p| p.id == id) {
            Some(p) => {
                p.pid = pid;
                (p.state, p.output_at) = (phase, Some(now_ms()));
                if phase == St::Running {
                    let bare = p.simulator.is_none() && p.device.is_none();
                    p.stage = p.stage.max(if bare { Stage::Launched } else { Stage::Built });
                }
                // A test run launches no app of its own; its output mustn't pass for the launch
                // line either.
                Some(phase == St::Running && p.stage != Stage::Launched && p.t.kind != "test")
            }
            None => None,
        };
        if watch.is_some() {
            st.writing.insert(id.to_owned());
        }
        watch
    };
    let Some(watch) = watch else {
        if let Some(pid) = pid {
            kill_group(pid).await;
        }
        return None;
    };
    d.changed();
    // After `p.pid` is set, so a stop meanwhile still finds the group to kill.
    // ponytail: a SIGKILL between spawn and this record orphans the group; record before spawn
    // (pre_exec) if that bites
    if let Some(p) = pid
        && let Ok(Some(at)) = tokio::task::spawn_blocking(move || started(p)).await
    {
        let mut st = d.lock();
        st.leases.groups.push((p, at));
        st.leases.save();
    }
    let (status, steps) = read_output(sink, &mut child, out, err, watch).await;
    {
        let mut st = d.lock();
        if let Some(p) = st.procs.iter_mut().find(|p| p.id == id) {
            p.progress = None;
        }
        st.writing.remove(id);
        st.leases.groups.retain(|(g, _)| Some(*g) != pid);
        st.leases.save();
    }
    d.changed();
    status.ok().map(|s| (s, steps))
}

pub(super) fn finish(d: &D, id: &str, status: Option<ExitStatus>) {
    {
        let mut st = d.lock();
        let State { procs, leases, .. } = &mut *st;
        // A run that ends while queued (its build failed) mustn't be handed the device later, nor
        // keep one handed to it during the build.
        leases.queue.retain(|w| w.process.as_deref() != Some(id));
        leases.remove(|l| l.process.as_deref() == Some(id), now_ms());
        let Some(p) = procs.iter_mut().find(|p| p.id == id) else {
            return;
        };
        (p.code, p.signal) = (status.and_then(|s| s.code()), status.and_then(|s| s.signal()));
        p.state = match p.ending {
            Some(ending) => ending,
            None if status.is_some_and(|s| s.success()) => St::Exited,
            None => St::Crashed,
        };
        (p.pid, p.ended_at, p.blocked) = (None, Some(now_ms()), false);
        // A simulator whose app never launched (failed build or launch, and every test run, which
        // never gets `launched`) stays leased to the ended process, so the holder's next run (of
        // any test target in the same dir, for a test) carries it; stop, pane close, TTL, release
        // or another holder's run still retire it. Not after a timeout: a hung run may have left
        // the device wedged, so the next run gets a fresh one.
        let kept: Vec<u64> = if p.simulator.is_some()
            && p.stage != Stage::Launched
            && p.ending != Some(St::TimedOut)
        {
            leases
                .held
                .iter()
                .filter(|l| l.simulator.is_some() && p.leases.contains(&l.id))
                .map(|l| l.id)
                .collect()
        } else {
            vec![]
        };
        let ids: Vec<u64> = std::mem::take(&mut p.leases)
            .into_iter()
            .filter(|lease_id| !kept.contains(lease_id))
            .collect();
        p.leases = kept;
        leases.remove(|l| ids.contains(&l.id), now_ms());
        record(&d.dir, p);
        drop(st);
    }
    d.changed();
    prune_soon(d);
}

/// Gives process `id` the Xcode step count of its build `ran` (`exec`'s), when that succeeded.
fn set_steps(d: &D, id: &str, ran: Option<(ExitStatus, Option<u64>)>) {
    if let Some((s, Some(n))) = ran
        && s.success()
        && let Some(p) = d.lock().procs.iter_mut().find(|p| p.id == id)
    {
        p.steps = Some(n);
    }
}

/// What `lifecycle` builds and runs: process `id` of target `t`, on simulator `udid` or `device`,
/// once `queued` hands it its lease.
pub(super) struct Launch {
    pub(super) id: String,
    pub(super) t: Target,
    pub(super) env: HashMap<String, String>,
    pub(super) port: Option<u16>,
    pub(super) udid: Option<String>,
    pub(super) device: Option<String>,
    pub(super) head: bool,
    pub(super) queued: Option<oneshot::Receiver<Lease>>,
    pub(super) args: Vec<String>,
    pub(super) limit: Option<Duration>,
    pub(super) log: Mutex<LogFile>,
}

/// The prepare and build phases of `launch`: whether it built anything, or None once it ended
/// (failed, moved to the remote, or a `build` target or a build-only run built).
async fn build_phases(d: &D, launch: &Launch, e: &'static dyn Ecosystem) -> Option<bool> {
    let Launch {
        id,
        t,
        env,
        port,
        udid,
        device,
        head,
        args,
        log,
        ..
    } = launch;
    // Before build(), which may read the generated project (xcodebuild -showBuildSettings). Not for
    // exec: the agent's command is its own.
    if t.kind != "exec"
        && let Err(status) = prepare(d, id, log, e, &t.dir, env).await
    {
        // Moved to the remote while its prepare waited for a slot: the mirror ends it.
        if moved(d, id) {
            return None;
        }
        save_problems(d, id, t, true, true).await;
        finish(d, id, status);
        return None;
    }
    // build() and run() may shell out (xcodebuild -showBuildSettings takes seconds).
    let (bt, bu, bd, bh) = (t.clone(), udid.clone(), device.clone(), *head);
    let (be, build_args) = (env.clone(), args.clone());
    let bl = d.log_path(id);
    let Ok(build) = tokio::task::spawn_blocking(move || {
        e.build(
            &bt,
            &Ctx {
                simulator: bu,
                device: bd,
                head: bh,
                env: be,
                args: build_args,
                log: bl,
            },
        )
    })
    .await
    else {
        finish(d, id, None);
        return None;
    };
    let builds = build.is_some();
    let build_only = d.lock().procs.iter().any(|p| p.id == *id && p.scope == Scope::BuildOnly);
    if build_only && !builds {
        let line = format!("collie: {} has no build step: nothing to build", t.name);
        emit_line(d, id, log, Level::Error, line);
        finish(d, id, None);
        return None;
    }
    if let Some(cmd) = build {
        let ran = exec(Sink { d, id, log, e }, cmd, env, *port, St::Building).await;
        let status = ran.map(|(s, _)| s);
        if status.is_none() && moved(d, id) {
            return None;
        }
        if !status.is_some_and(|s| s.success()) {
            save_problems(d, id, t, true, true).await;
            finish(d, id, status);
            return None;
        }
        set_steps(d, id, ran);
        if t.kind == "build" || build_only {
            if let Some(p) = d.lock().procs.iter_mut().find(|p| p.id == *id) {
                (p.stage, p.pid) = (p.stage.max(Stage::Built), None);
            }
            save_problems(d, id, t, true, false).await;
            finish(d, id, status);
            return None;
        }
    }
    Some(builds)
}

/// Waits, built, for the device `rx` grants a run that queued for it: false once it ended without
/// it.
async fn await_device(
    d: &D,
    id: &str,
    t: &Target,
    log: &Mutex<LogFile>,
    rx: oneshot::Receiver<Lease>,
    builds: bool,
) -> bool {
    if let Some(p) = d.lock().procs.iter_mut().find(|p| p.id == id) {
        // The build's group is gone: a stop while queued (hours, maybe) mustn't kill whatever
        // reuses the pid.
        (p.state, p.pid) = (St::Queued, None);
    }
    d.changed();
    let Ok(l) = rx.await else {
        save_problems(d, id, t, builds, false).await;
        finish(d, id, None);
        return false;
    };
    let adopted = adopt(&mut d.lock(), id, &l);
    d.changed();
    if !adopted {
        if d.lock().procs.iter().any(|p| p.id == id) {
            let line =
                "collie: its dibs on the device expired while it built; run it again".to_owned();
            emit_line(d, id, log, Level::Error, line);
        }
        save_problems(d, id, t, builds, false).await;
        finish(d, id, None);
        return false;
    }
    true
}

/// Whose classifier reads a run phase's output: the tool `command` runs (xcodebuild, cargo), the
/// device log of an app on a physical device, or else the target's own ecosystem `e`.
fn output_reader(
    t: &Target,
    command: &[String],
    on_device: bool,
    e: &'static dyn Ecosystem,
) -> &'static dyn Ecosystem {
    match (eco::runs_xcode(command), on_device && t.ecosystem == "xcode" && t.kind == "app") {
        (true, _) => &eco::XcodeTool,
        (false, true) => &eco::XcodeDevice,
        (false, false) if eco::runs_cargo(command) => &eco::CargoTool,
        (false, false) => e,
    }
}

pub(super) async fn lifecycle(d: D, launch: Launch) {
    let e = eco::get(&launch.t.ecosystem);
    let Some(builds) = build_phases(&d, &launch, e).await else {
        return;
    };
    let Launch {
        id,
        t,
        env,
        port,
        udid,
        device,
        head,
        queued,
        args,
        limit,
        log,
    } = launch;
    let log_path = d.log_path(&id);
    // Built (if it builds) while it waits for its device: before the run phase, and before the kill
    // limit starts.
    if let Some(rx) = queued
        && !await_device(&d, &id, &t, &log, rx, builds).await
    {
        return;
    }
    let to = device.clone().or_else(|| udid.clone());
    let args = match with_udid(args, to.as_deref()) {
        Ok(a) => a,
        Err(x) => {
            emit_line(&d, &id, &log, Level::Error, format!("collie: {x:#}"));
            save_problems(&d, &id, &t, builds, false).await;
            return finish(&d, &id, None);
        }
    };
    let (rt, re, rl, on_device) = (t.clone(), env.clone(), log_path.clone(), device.is_some());
    let Ok(mut cmd) = tokio::task::spawn_blocking(move || {
        e.run(
            &rt,
            &Ctx {
                simulator: udid,
                device,
                head,
                env: re,
                args: vec![],
                log: rl,
            },
        )
    })
    .await
    else {
        save_problems(&d, &id, &t, builds, false).await;
        return finish(&d, &id, None);
    };
    let command = eco::command_of(&t, &args);
    let reader = output_reader(&t, &command, on_device, e);
    if t.kind == "exec" && eco::runs_cargo(&command) {
        cmd.envs(eco::cargo_progress_env(&env));
    }
    cmd.args(args);
    if let Some(u) = to {
        cmd.env("COLLIE_UDID", u);
    }
    // Started with the run phase only: a cold build may legitimately take long.
    let (ended, ended_rx) = oneshot::channel();
    let guard =
        limit.map(|limit| tokio::spawn(time_out(Arc::clone(&d), id.clone(), limit, ended_rx)));
    let ran =
        exec(Sink { d: &d, id: &id, log: &log, e: reader }, cmd, &env, port, St::Running).await;
    let status = ran.map(|(s, _)| s);
    // Awaited, not aborted: a guard that has fired finishes its kill (a TERM-ignoring group member
    // can outlive the leader).
    let _: Result<(), ()> = ended.send(());
    if let Some(g) = guard {
        drop(g.await);
    }
    // Only now, with the guard told and done: an exec that moved while it waited for its slot.
    if status.is_none() && moved(&d, &id) {
        return;
    }
    if t.kind == "exec" {
        set_steps(&d, &id, ran);
    }
    let timed_out = d.lock().procs.iter().any(|p| p.id == id && p.ending == Some(St::TimedOut));
    if timed_out && let Some(limit) = limit {
        let line = format!(
            "collie: killed: its run phase outlived its kill limit of {} ms (`--timeout`); a \
             simulator it ran on is replaced",
            limit.as_millis()
        );
        emit_line(&d, &id, &log, Level::Error, line);
    }
    // Its group is gone: a stop while the results are read mustn't kill whatever reuses the pid.
    // Gone from `procs` (stopped, taken over, rerun) or timed out, its tests didn't all run.
    let partial = match d.lock().procs.iter_mut().find(|p| p.id == id) {
        Some(p) => {
            p.pid = None;
            p.scope == Scope::SomeTests || p.ending == Some(St::TimedOut)
        }
        None => true,
    };
    // Before `finish`, whose history line must carry the final totals and counts.
    save_problems(&d, &id, &t, builds, false).await;
    if matches!(t.kind.as_str(), "test" | "exec" | "task") {
        save_results(&d, &id, e, t, Ctx { env, log: log_path, ..Default::default() }, partial)
            .await;
    }
    finish(&d, &id, status);
}

/// The kill limit of a run phase: `timeout_ms` from `run`/`exec`, 0 for none; without one, a test's
/// default.
pub(super) fn run_limit(kind: &str, timeout_ms: Option<u64>) -> Option<Duration> {
    // ponytail: 30 min for any test target; a per-target setting in collie.toml if a suite needs
    // more
    const TEST_LIMIT_MS: u64 = 30 * 60 * 1000;
    match timeout_ms.or_else(|| (kind == "test").then_some(TEST_LIMIT_MS)) {
        Some(0) | None => None,
        Some(ms) => Some(Duration::from_millis(ms)),
    }
}

/// After `limit`, flags process `id` timed out and kills its group, unless `ended` comes first (the
/// run phase ended). `finish` turns the flag into the `timed-out` state.
async fn time_out(d: D, id: String, limit: Duration, mut ended: oneshot::Receiver<()>) {
    tokio::select! {
        () = sleep(limit) => {}
        _ = &mut ended => return,
    }
    // The run phase may not have spawned yet (a limit of a few ms): wait for it.
    let pid = loop {
        {
            let mut st = d.lock();
            match st.procs.iter_mut().find(|p| p.id == id) {
                Some(p) if p.state == St::Running && p.pid.is_some() => {
                    p.ending = Some(St::TimedOut);
                    break p.pid;
                }
                Some(p) if !p.ended() => {}
                _ => return,
            }
        }
        tokio::select! {
            () = sleep(Duration::from_millis(20)) => {}
            _ = &mut ended => return,
        }
    };
    if let Some(pid) = pid {
        kill_group(pid).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builds::Slots;
    use crate::daemon::leases::{Ask, Leases};
    use crate::daemon::results::only_args;
    use crate::daemon::run::{carry, sim_fits};
    use crate::daemon::testkit::*;
    use crate::daemon::{Coded, Daemon};
    use crate::eco::{Resource, Sim};
    use serde_json::Value;
    use std::collections::HashSet;
    use tokio::sync::{broadcast, mpsc};

    #[test]
    fn unlaunched_failure_keeps_the_simulator_but_an_app_exit_retires_it() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut ls = Leases { retire: Some(tx), ..Default::default() };
        let mut sim_lease = |udid: &str| {
            let id = ls.reserve();
            let sim = Sim {
                udid: udid.into(),
                name: format!("collie {id}"),
                device: "iPhone 18 Pro".into(),
                runtime: "iOS 27.0".into(),
                slim: None,
                platform: "ios".into(),
            };
            ls.grant(Lease {
                id,
                holder: "w1:p1".into(),
                simulator: Some(sim),
                run: true,
                ..Default::default()
            })
        };
        let (failed, exited) = (sim_lease("FAILED"), sim_lease("EXITED"));
        let mut building = my_app("APP-1", vec![failed.id], &failed, false);
        building.state = St::Building;
        let running = my_app("APP-2", vec![exited.id], &exited, true);
        let d: D = Arc::new(Daemon {
            st: Mutex::new(State {
                procs: vec![building, running],
                leases: ls,
                stopping: false,
                writing: HashSet::new(),
                pruned_at: 0,
                slots: Slots::default(),
            }),
            tx: broadcast::channel(1).0,
            dir: scratch(),
            logs: scratch(),
            built: 0,
            wake: tokio::sync::Notify::default(),
        });
        finish(&d, "APP-1", Some(ExitStatus::from_raw(1 << 8)));
        finish(&d, "APP-2", Some(ExitStatus::from_raw(0)));
        assert_eq!(rx.try_recv().unwrap(), "EXITED");
        assert!(rx.try_recv().is_err(), "the build failure's device stays");
        let mut st = d.lock();
        assert_eq!(st.procs[0].state, St::Crashed);
        let carried = carry(
            &mut st,
            |p| p.id == "APP-1" && p.holder == "w1:p1",
            sim_fits(&kind("iPhone 18 Pro"), None),
        );
        drop(st);
        assert_eq!(carried.map(|l| l.id), Some(failed.id));
    }

    #[test]
    fn a_timed_out_run_retires_its_simulator_while_a_failed_test_run_keeps_it() {
        assert_eq!(json!(St::TimedOut), "timed-out");
        let ms = |ms| Some(Duration::from_millis(ms));
        assert_eq!(run_limit("test", None), ms(30 * 60 * 1000), "tests default to 30 min");
        assert_eq!(run_limit("test", Some(0)), None, "0 turns it off");
        assert_eq!(run_limit("bin", None), None, "other kinds have none");
        assert_eq!(run_limit("exec", Some(500)), ms(500));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut ls = Leases { retire: Some(tx), ..Default::default() };
        let mut sim_lease = |udid: &str| {
            let id = ls.reserve();
            let sim = Sim {
                udid: udid.into(),
                name: format!("collie {id}"),
                device: "iPhone 18 Pro".into(),
                runtime: "iOS 27.0".into(),
                slim: None,
                platform: "ios".into(),
            };
            ls.grant(Lease {
                id,
                holder: "w1:p1".into(),
                simulator: Some(sim),
                run: true,
                ..Default::default()
            })
        };
        let (failed, hung) = (sim_lease("FAILED"), sim_lease("HUNG"));
        let test = |id: &str, l: &Lease, timed_out: bool| {
            let mut p = my_app(id, vec![l.id], l, false);
            (p.t.kind, p.ending) = ("test".into(), timed_out.then_some(St::TimedOut));
            assert!(!p.ended(), "being killed is not ended yet");
            p
        };
        let procs = vec![test("T-1", &failed, false), test("T-2", &hung, true)];
        let d: D = Arc::new(Daemon {
            st: Mutex::new(State {
                procs,
                leases: ls,
                stopping: false,
                writing: HashSet::new(),
                pruned_at: 0,
                slots: Slots::default(),
            }),
            tx: broadcast::channel(1).0,
            dir: scratch(),
            logs: scratch(),
            built: 0,
            wake: tokio::sync::Notify::default(),
        });
        finish(&d, "T-1", Some(ExitStatus::from_raw(65 << 8)));
        finish(&d, "T-2", Some(ExitStatus::from_raw(15)));
        assert_eq!(rx.try_recv().unwrap(), "HUNG");
        assert!(rx.try_recv().is_err(), "the failed run's device stays for the next run");
        let st = d.lock();
        let v = json!(st.procs[1]);
        assert_eq!(
            (&v["state"], &v["signal"], v["ended_at"].is_u64()),
            (&json!("timed-out"), &json!(15), true),
            "finish keeps the state"
        );
        assert!(st.procs[1].ended() && st.procs[1].leases.is_empty());
        assert_eq!((st.procs[0].state, &st.procs[0].leases), (St::Crashed, &vec![failed.id]));
    }

    #[tokio::test]
    async fn a_run_collie_ends_is_stopped_not_crashed() {
        let d: D = Arc::new(Daemon {
            st: Mutex::new(state(Leases::default())),
            tx: broadcast::channel(16).0,
            dir: scratch(),
            logs: scratch(),
            built: 0,
            wake: tokio::sync::Notify::default(),
        });
        d.lock().procs.push(my_app("APP-1", vec![], &Lease::default(), true));
        stop_where(&d, |p| p.id == "APP-1").await;
        let runs = crate::daemon::history::read_history(&d.dir);
        assert_eq!(
            (&runs[0]["state"], &runs[0]["code"], &runs[0]["signal"]),
            (&json!("stopped"), &Value::Null, &json!(15)),
            "{runs:?}"
        );
    }

    #[test]
    fn a_mirror_whose_twin_was_stopped_ends_stopped() {
        let mut mirror = my_app("APP-2", vec![], &Lease::default(), true);
        mirror.ending = Some(St::Stopped);
        let mut st = state(Leases::default());
        st.procs.push(mirror);
        let d: D = Arc::new(Daemon {
            st: Mutex::new(st),
            tx: broadcast::channel(16).0,
            dir: scratch(),
            logs: scratch(),
            built: 0,
            wake: tokio::sync::Notify::default(),
        });
        finish(&d, "APP-2", Some(ExitStatus::from_raw(15)));
        let locked = d.lock();
        assert!(locked.procs[0].ended() && locked.procs[0].state == St::Stopped);
        drop(locked);
    }

    #[test]
    fn restart_stops_only_groups_whose_leader_is_unchanged() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/tmp/groups");
        drop(std::fs::remove_dir_all(&dir));
        std::fs::create_dir_all(&dir).unwrap();
        let ls = Leases {
            snapshot: Some(dir.join("leases.json")),
            groups: vec![(10, "A".into()), (20, "B".into()), (30, "C".into())],
            ..Default::default()
        };
        ls.save();
        let loaded = Leases::load(&dir, mpsc::unbounded_channel().0);
        // 10 still runs, 20's pid now belongs to a later process, 30 is gone.
        let now = |g: u32| {
            [(10, "A"), (20, "B2")]
                .iter()
                .find(|(p, _)| *p == g)
                .map(|(_, s)| s.to_string())
        };
        assert_eq!(survivors(&loaded.groups, now), [10]);
        let me = std::process::id();
        assert_eq!(
            survivors(&[(me, started(me).unwrap())], started),
            [me],
            "ps reads a live process's start time"
        );
        assert_eq!(
            survivors(&[(me, "Thu Jan  1 00:00:00 1970".into())], started),
            Vec::<u32>::new()
        );
    }

    #[test]
    fn a_failed_device_build_releases_the_device_to_the_waiter() {
        let mut ls = Leases::default();
        let id = ls.reserve();
        let l = ls.grant(Lease {
            id,
            holder: "w1:p1".into(),
            device: Some(phone()),
            run: true,
            ..Default::default()
        });
        let (_, mut rx) = ls.enqueue(
            Ask {
                holder: "w1:p2",
                device: Some(phone()),
                ..Default::default()
            },
            None,
            0,
        );
        let mut building = my_app("APP-1", vec![l.id], &l, false);
        building.state = St::Building;
        let d: D = Arc::new(Daemon {
            st: Mutex::new(State {
                procs: vec![building],
                leases: ls,
                stopping: false,
                writing: HashSet::new(),
                pruned_at: 0,
                slots: Slots::default(),
            }),
            tx: broadcast::channel(1).0,
            dir: scratch(),
            logs: scratch(),
            built: 0,
            wake: tokio::sync::Notify::default(),
        });
        finish(&d, "APP-1", Some(ExitStatus::from_raw(1 << 8)));
        assert_eq!(
            rx.try_recv().unwrap().holder,
            "w1:p2",
            "unlike a simulator, it doesn't stay with the ended process"
        );
    }

    #[tokio::test]
    async fn a_device_run_is_not_launched_at_spawn() {
        let mut ls = Leases::default();
        let id = ls.reserve();
        let l = ls.grant(Lease {
            id,
            holder: "w1:p1".into(),
            device: Some(phone()),
            run: true,
            ..Default::default()
        });
        let mut port_only = my_app("NODE-1", vec![], &l, false);
        port_only.device = None;
        let procs = vec![my_app("APP-1", vec![l.id], &l, false), port_only];
        let d: D = Arc::new(Daemon {
            st: Mutex::new(State {
                procs,
                leases: ls,
                stopping: false,
                writing: HashSet::new(),
                pruned_at: 0,
                slots: Slots::default(),
            }),
            tx: broadcast::channel(16).0,
            dir: scratch(),
            logs: scratch(),
            built: 0,
            wake: tokio::sync::Notify::default(),
        });
        let tmp = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/tmp");
        std::fs::create_dir_all(&tmp).unwrap();
        let log = Mutex::new(LogFile::open(&tmp.join("device-launched.log")).unwrap());
        let t0 = now_ms();
        for proc_id in ["APP-1", "NODE-1"] {
            exec(
                Sink {
                    d: &d,
                    id: proc_id,
                    log: &log,
                    e: &eco::Xcode,
                },
                std::process::Command::new("true"),
                &HashMap::new(),
                None,
                St::Running,
            )
            .await;
        }
        let stages: Vec<Stage> = d.lock().procs.iter().map(|p| p.stage).collect();
        assert_eq!(stages, [Stage::Built, Stage::Launched]);
        assert!(
            d.lock().procs.iter().all(|p| p.output_at.is_some_and(|t| t >= t0)),
            "a silent phase's start counts as output"
        );
    }

    #[tokio::test]
    async fn a_lock_wait_blocks_until_newer_output_and_the_end_is_stamped() {
        let mut ls = Leases::default();
        let id = ls.reserve();
        let l = ls.grant(Lease {
            id,
            holder: "w1:p1".into(),
            run: true,
            ..Default::default()
        });
        let mut p = my_app("TASK-1", vec![], &l, false);
        p.device = None;
        let d: D = Arc::new(Daemon {
            st: Mutex::new(State {
                procs: vec![p],
                leases: ls,
                stopping: false,
                writing: HashSet::new(),
                pruned_at: 0,
                slots: Slots::default(),
            }),
            tx: broadcast::channel(64).0,
            dir: scratch(),
            logs: scratch(),
            built: 0,
            wake: tokio::sync::Notify::default(),
        });
        let tmp = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/tmp");
        std::fs::create_dir_all(&tmp).unwrap();
        let log = Mutex::new(LogFile::open(&tmp.join("lock-wait.log")).unwrap());
        let sh = |script: &str| {
            let mut c = std::process::Command::new("sh");
            c.args(["-c", script]);
            c
        };
        let blocked = |daemon: &D| daemon.lock().procs[0].blocked;
        let lock = "echo '    Blocking waiting for file lock on build directory' >&2";
        exec(
            Sink {
                d: &d,
                id: "TASK-1",
                log: &log,
                e: &eco::Task,
            },
            sh(lock),
            &HashMap::new(),
            None,
            St::Running,
        )
        .await;
        assert!(blocked(&d));
        exec(
            Sink {
                d: &d,
                id: "TASK-1",
                log: &log,
                e: &eco::Task,
            },
            sh(&format!("{lock}; echo '   Compiling beta v0.1.0' >&2")),
            &HashMap::new(),
            None,
            St::Running,
        )
        .await;
        assert!(!blocked(&d), "a newer line clears it");
        exec(
            Sink {
                d: &d,
                id: "TASK-1",
                log: &log,
                e: &eco::Task,
            },
            sh(lock),
            &HashMap::new(),
            None,
            St::Running,
        )
        .await;
        assert_eq!(d.lock().procs[0].ended_at, None);
        finish(&d, "TASK-1", Some(ExitStatus::from_raw(0)));
        let v = json!(d.lock().procs[0]);
        assert!(v["ended_at"].as_u64().is_some_and(|t| t <= now_ms()), "{v}");
        assert_eq!(
            (&v["blocked"], &v["state"], &v["code"], &v["signal"]),
            (&json!(false), &json!("exited"), &json!(0), &Value::Null)
        );
        // Killed by SIGKILL (a raw wait status of 9): no exit code, the signal instead.
        finish(&d, "TASK-1", Some(ExitStatus::from_raw(9)));
        let killed = json!(d.lock().procs[0]);
        assert_eq!(
            (&killed["state"], &killed["code"], &killed["signal"]),
            (&json!("crashed"), &Value::Null, &json!(9))
        );
    }

    /// An ecosystem made of the trait alone, never registered in `ECOSYSTEMS`: what the daemon
    /// needs from one.
    struct Toy;

    impl Ecosystem for Toy {
        fn id(&self) -> &'static str {
            "toy"
        }
        fn detect(&self, dir: &Path) -> Result<Vec<Target>> {
            Ok(vec![Target {
                name: "suite".into(),
                ecosystem: "toy".into(),
                dir: dir.into(),
                kind: "test".into(),
                package: None,
                needs_port: false,
                port: None,
                cargo_target_dir: None,
                offload: None,
            }])
        }
        fn needs(&self, _: &Target) -> Vec<Resource> {
            vec![]
        }
        fn build(&self, _: &Target, _: &Ctx) -> Option<std::process::Command> {
            None
        }
        fn run(&self, _: &Target, _: &Ctx) -> std::process::Command {
            let mut c = std::process::Command::new("sh");
            c.args(["-c", "echo 'pass a'; echo 'fail b'; echo 'pass c'"]);
            c
        }
        fn classify(&self, _: Source, line: &str) -> (Level, String) {
            (Level::Info, line.into())
        }
        fn outcome(&self, line: &str) -> Option<&'static str> {
            [("pass ", "passed"), ("fail ", "failed")]
                .iter()
                .find(|(p, _)| line.starts_with(p))
                .map(|(_, o)| *o)
        }
        fn select(&self, _: &Target, ids: &[String], mut args: Vec<String>) -> Result<Vec<String>> {
            args.extend(ids.iter().map(|id| format!("--only={id}")));
            Ok(args)
        }
    }

    /// `Toy` without its optional methods: the defaults.
    struct Bare;

    impl Ecosystem for Bare {
        fn id(&self) -> &'static str {
            "bare"
        }
        fn detect(&self, dir: &Path) -> Result<Vec<Target>> {
            Toy.detect(dir)
        }
        fn needs(&self, t: &Target) -> Vec<Resource> {
            Toy.needs(t)
        }
        fn build(&self, t: &Target, ctx: &Ctx) -> Option<std::process::Command> {
            Toy.build(t, ctx)
        }
        fn run(&self, t: &Target, ctx: &Ctx) -> std::process::Command {
            Toy.run(t, ctx)
        }
        fn classify(&self, src: Source, line: &str) -> (Level, String) {
            Toy.classify(src, line)
        }
    }

    #[tokio::test]
    async fn an_ecosystem_needs_only_the_trait_for_counts_only_and_args() {
        let t = Toy.detect(Path::new("/w")).unwrap().remove(0);
        let strings = |v: &[&str]| v.iter().map(ToString::to_string).collect::<Vec<_>>();
        assert_eq!(
            only_args(&Toy, &t, &strings(&["a", "c"]), strings(&["-v"])).unwrap(),
            ["-v", "--only=a", "--only=c"],
            "its own select"
        );
        assert_eq!(
            only_args(&Toy, &t, &[], strings(&["-v"])).unwrap(),
            ["-v"],
            "none: the whole run"
        );
        let refused = only_args(&Bare, &t, &strings(&["a"]), vec![]).unwrap_err();
        assert_eq!(
            refused.downcast_ref::<Coded>().unwrap().0,
            "bad_request",
            "the default select refuses"
        );
        assert!(
            Bare.check_args(&t, &strings(&["-v"])).is_ok(),
            "the default check_args takes any args"
        );
        // Its outcome lines reach the live counts.
        for (kind, want) in [
            ("test", Some((2, 1, 0))),
            ("exec", Some((2, 1, 0))),
            ("app", None),
        ] {
            let mut ls = Leases::default();
            let id = ls.reserve();
            let l = ls.grant(Lease {
                id,
                holder: "w1:p1".into(),
                run: true,
                ..Default::default()
            });
            let mut p = my_app("TOY-1", vec![], &l, false);
            (p.kind, p.device) = (kind.into(), None);
            let d: D = Arc::new(Daemon {
                st: Mutex::new(State {
                    procs: vec![p],
                    leases: ls,
                    stopping: false,
                    writing: HashSet::new(),
                    pruned_at: 0,
                    slots: Slots::default(),
                }),
                tx: broadcast::channel(64).0,
                dir: scratch(),
                logs: scratch(),
                built: 0,
                wake: tokio::sync::Notify::default(),
            });
            let log = Mutex::new(LogFile::open(&scratch().join("toy.log")).unwrap());
            exec(
                Sink { d: &d, id: "TOY-1", log: &log, e: &Toy },
                Toy.run(&t, &Ctx::default()),
                &HashMap::new(),
                None,
                St::Running,
            )
            .await;
            let tests = d.lock().procs[0].tests.clone();
            let count = |counts: &Value, k: &str| counts[k].as_u64().unwrap();
            assert_eq!(
                tests.map(|got| (
                    count(&got, "passed"),
                    count(&got, "failed"),
                    count(&got, "skipped")
                )),
                want,
                "{kind}"
            );
        }
    }
}

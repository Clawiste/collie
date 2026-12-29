use super::exec::{exec, finish, resume};
use super::handover::{Carried, Limit, Terms};
use super::leases::Lease;
use super::output::{Sink, emit_line};
use super::prepare::prepare;
use super::problems::save_problems;
use super::remote::moved;
use super::results::save_results;
use super::run::with_udid;
use super::run_leases::adopt;
use super::stop::kill_group;
use super::{Scope, Shared, St, Stage, now_ms, unix_ms};
use crate::eco::{self, Ctx, Ecosystem, Level, Profile, Target};
use crate::logs::LogFile;
use std::collections::HashMap;
use std::process::{Command, ExitStatus};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::task;
use tokio::time::sleep;

/// Gives process `id` the Xcode step count of its build `ran` (`exec`'s), when that succeeded.
fn set_steps(daemon: &Shared, id: &str, ran: Option<(ExitStatus, Option<u64>)>) {
    if let Some((exit, Some(n))) = ran
        && exit.success()
        && let Some(proc) = daemon.lock().procs.iter_mut().find(|proc| proc.id == id)
    {
        proc.steps = Some(n);
    }
}

/// What `lifecycle` builds and runs: process `id` of `spec`, on simulator `udid` or `device`,
/// once `queued` hands it its lease.
pub(super) struct Launch {
    pub(super) id: String,
    pub(super) spec: Target,
    pub(super) env: HashMap<String, String>,
    pub(super) port: Option<u16>,
    pub(super) udid: Option<String>,
    pub(super) device: Option<String>,
    pub(super) head: bool,
    pub(super) queued: Option<oneshot::Receiver<Lease>>,
    pub(super) args: Vec<String>,
    pub(super) limit: Option<Duration>,
    pub(super) log: Mutex<LogFile>,
    pub(super) profile: Profile,
}

/// The prepare and build phases of `launch`: whether it built anything, or None once it ended
/// (failed, moved to the remote, or a `build` target or a build-only run built).
async fn build_phases(
    daemon: &Shared,
    launch: &Launch,
    ecosystem: &'static dyn Ecosystem,
) -> Option<bool> {
    let Launch {
        id,
        spec: target,
        env,
        port,
        udid,
        device,
        head,
        args,
        log,
        profile,
        ..
    } = launch;
    // Before build(), which may read the generated project (xcodebuild -showBuildSettings). Not for
    // exec: the agent's command is its own.
    if target.kind != "exec"
        && let Err(status) = prepare(daemon, id, log, ecosystem, &target.dir, env).await
    {
        // Moved to the remote while its prepare waited for a slot: the mirror ends it.
        if moved(daemon, id) {
            return None;
        }
        save_problems(daemon, id, target, true, true).await;
        finish(daemon, id, status);
        return None;
    }
    // build() and run() may shell out (xcodebuild -showBuildSettings takes seconds).
    let (bt, bu, bd, bh) = (target.clone(), udid.clone(), device.clone(), *head);
    let (be, build_args, bp) = (env.clone(), args.clone(), profile.clone());
    let bl = daemon.log_path(id);
    let Ok(build) = task::spawn_blocking(move || {
        ecosystem.build(
            &bt,
            &Ctx {
                simulator: bu,
                device: bd,
                head: bh,
                env: be,
                args: build_args,
                log: bl,
                profile: bp,
            },
        )
    })
    .await
    else {
        finish(daemon, id, None);
        return None;
    };
    let builds = build.is_some();
    let build_only = daemon
        .lock()
        .procs
        .iter()
        .any(|proc| proc.id == *id && proc.scope == Scope::BuildOnly);
    if build_only && !builds {
        let line = format!("collie: {} has no build step: nothing to build", target.name);
        emit_line(daemon, id, log, Level::Error, line);
        finish(daemon, id, None);
        return None;
    }
    if let Some(cmd) = build {
        let ran = exec(Sink { daemon, id, log, ecosystem }, cmd, env, *port, St::Building).await;
        let status = ran.map(|(exit, _)| exit);
        if status.is_none() && moved(daemon, id) {
            return None;
        }
        if !status.is_some_and(|exit| exit.success()) {
            save_problems(daemon, id, target, true, true).await;
            finish(daemon, id, status);
            return None;
        }
        set_steps(daemon, id, ran);
        if target.kind == "build" || build_only {
            if let Some(proc) = daemon.lock().procs.iter_mut().find(|proc| proc.id == *id) {
                (proc.stage, proc.pid) = (proc.stage.max(Stage::Built), None);
            }
            save_problems(daemon, id, target, true, false).await;
            finish(daemon, id, status);
            return None;
        }
    }
    Some(builds)
}

/// Waits, built, for the device `rx` grants a run that queued for it: false once it ended without
/// it.
async fn await_device(
    daemon: &Shared,
    id: &str,
    target: &Target,
    log: &Mutex<LogFile>,
    rx: oneshot::Receiver<Lease>,
    builds: bool,
) -> bool {
    if let Some(proc) = daemon.lock().procs.iter_mut().find(|proc| proc.id == id) {
        // The build's group is gone: a stop while queued (hours, maybe) mustn't kill whatever
        // reuses the pid.
        (proc.state, proc.pid) = (St::Queued, None);
    }
    daemon.changed();
    let Ok(lease) = rx.await else {
        save_problems(daemon, id, target, builds, false).await;
        finish(daemon, id, None);
        return false;
    };
    let adopted = adopt(&mut daemon.lock(), id, &lease);
    daemon.changed();
    if !adopted {
        if daemon.lock().procs.iter().any(|proc| proc.id == id) {
            let line =
                "collie: its dibs on the device expired while it built; run it again".to_owned();
            emit_line(daemon, id, log, Level::Error, line);
        }
        save_problems(daemon, id, target, builds, false).await;
        finish(daemon, id, None);
        return false;
    }
    true
}

/// Whose classifier reads a run phase's output: the tool `command` runs (xcodebuild, cargo), the
/// device log of an app on a physical device, or else the target's own `ecosystem`.
fn output_reader(
    target: &Target,
    command: &[String],
    on_device: bool,
    ecosystem: &'static dyn Ecosystem,
) -> &'static dyn Ecosystem {
    match (
        eco::runs_xcode(command),
        on_device && target.ecosystem == "xcode" && target.kind == "app",
    ) {
        (true, _) => &eco::XcodeTool,
        (false, true) => &eco::XcodeDevice,
        (false, false) if eco::runs_cargo(command) => &eco::CargoTool,
        (false, false) => ecosystem,
    }
}

/// Adds the run phase's `args` to `cmd`, cargo's progress env for an exec whose `command` runs
/// cargo, and `COLLIE_UDID` for a destination `to`.
fn add_run_args(
    cmd: &mut Command,
    target: &Target,
    command: &[String],
    env: &HashMap<String, String>,
    args: Vec<String>,
    to: Option<String>,
) {
    if target.kind == "exec" && eco::runs_cargo(command) {
        _ = cmd.envs(eco::cargo_progress_env(env));
    }
    _ = cmd.args(args);
    if let Some(dest) = to {
        _ = cmd.env("COLLIE_UDID", dest);
    }
}

/// After process `id`'s run phase: notes a kill by its kill `limit` in its log and drops its pid.
/// Whether its tests didn't all run.
fn close_run(daemon: &Shared, id: &str, log: &Mutex<LogFile>, limit: Option<Limit>) -> bool {
    let timed_out = daemon
        .lock()
        .procs
        .iter()
        .any(|proc| proc.id == id && proc.ending == Some(St::TimedOut));
    if timed_out && let Some(bound) = limit {
        let line = format!(
            "collie: killed: its run phase outlived its kill limit of {} ms (`--timeout`); a \
            simulator it ran on is replaced",
            bound.ms
        );
        emit_line(daemon, id, log, Level::Error, line);
    }
    // Its group is gone: a stop while the results are read mustn't kill whatever reuses the pid.
    // Gone from `procs` (stopped, taken over, rerun) or timed out, its tests didn't all run.
    match daemon.lock().procs.iter_mut().find(|proc| proc.id == id) {
        Some(proc) => {
            proc.pid = None;
            proc.scope == Scope::SomeTests || proc.ending == Some(St::TimedOut)
        }
        None => true,
    }
}

pub(super) async fn lifecycle(daemon: Shared, ecosystem: &'static dyn Ecosystem, launch: Launch) {
    let Some(builds) = build_phases(&daemon, &launch, ecosystem).await else {
        return;
    };
    let Launch {
        id,
        spec: target,
        env,
        port,
        udid,
        device,
        head,
        queued,
        args,
        limit,
        log,
        profile,
    } = launch;
    let log_path = daemon.log_path(&id);
    // Built (if it builds) while it waits for its device: before the run phase, and before the kill
    // limit starts.
    if let Some(rx) = queued
        && !await_device(&daemon, &id, &target, &log, rx, builds).await
    {
        return;
    }
    let to = device.clone().or_else(|| udid.clone());
    let run_args = match with_udid(args, to.as_deref()) {
        Ok(substituted) => substituted,
        Err(x) => {
            emit_line(&daemon, &id, &log, Level::Error, format!("collie: {x:#}"));
            save_problems(&daemon, &id, &target, builds, false).await;
            return finish(&daemon, &id, None);
        }
    };
    let (rt, re, rl, on_device) = (target.clone(), env.clone(), log_path.clone(), device.is_some());
    let Ok(mut cmd) = task::spawn_blocking(move || {
        ecosystem.run(
            &rt,
            &Ctx {
                simulator: udid,
                device,
                head,
                env: re,
                args: vec![],
                log: rl,
                profile,
            },
        )
    })
    .await
    else {
        save_problems(&daemon, &id, &target, builds, false).await;
        return finish(&daemon, &id, None);
    };
    let command = eco::command_of(&target, &run_args);
    let reader = output_reader(&target, &command, on_device, ecosystem);
    add_run_args(&mut cmd, &target, &command, &env, run_args, to);
    // Started with the run phase only: a cold build may legitimately take long.
    let terms = Terms {
        builds,
        command,
        limit: limit.map(|bound| {
            let ms = unix_ms(bound);
            Limit { ms, ends_at: now_ms().saturating_add(ms) }
        }),
    };
    let sink = Sink {
        daemon: &daemon,
        id: &id,
        log: &log,
        ecosystem: reader,
    };
    let ran = exec(sink, cmd, &env, port, St::Running);
    let Some((status, partial)) = run_phase(sink, &target, terms, ran).await else {
        return;
    };
    if matches!(target.kind.as_str(), "test" | "exec" | "task") {
        save_results(
            &daemon,
            &id,
            ecosystem,
            target,
            Ctx { env, log: log_path, ..Default::default() },
            partial,
        )
        .await;
    }
    finish(&daemon, &id, status);
}

pub(super) fn adopt_run(daemon: &Shared, run: Carried) {
    let Carried { id, terms, frozen } = run;
    let found = daemon
        .lock()
        .procs
        .iter()
        .find(|proc| proc.id == id)
        .map(|proc| (proc.spec.clone(), proc.device.is_some()));
    let Some((target, on_device)) = found else {
        return;
    };
    let owned = Arc::clone(daemon);
    drop(tokio::spawn(async move {
        let log = Mutex::new(LogFile::open(&owned.log_path(&id)).unwrap_or_else(|err| {
            elog!("collie: {id} runs on, but its output is dropped: no log: {err:#}");
            LogFile::nowhere()
        }));
        let ecosystem = eco::get(&target.ecosystem).unwrap_or(&eco::Task);
        let sink = Sink {
            daemon: &owned,
            id: &id,
            log: &log,
            ecosystem: output_reader(&target, &terms.command, on_device, ecosystem),
        };
        let ran = run_phase(sink, &target, terms, resume(sink, frozen)).await;
        finish(&owned, &id, ran.and_then(|(status, _)| status));
    }));
}

async fn run_phase(
    sink: Sink<'_>,
    target: &Target,
    terms: Terms,
    ran: impl Future<Output = Option<(ExitStatus, Option<u64>)>>,
) -> Option<(Option<ExitStatus>, bool)> {
    let Sink { daemon, id, log, .. } = sink;
    let (builds, limit) = (terms.builds, terms.limit);
    daemon.lock().swap.begin(id, terms);
    let (ended, ended_rx) = oneshot::channel();
    let guard = limit
        .map(|bound| tokio::spawn(time_out(Arc::clone(daemon), id.to_owned(), bound, ended_rx)));
    let phase = ran.await;
    let status = phase.map(|(exit, _)| exit);
    // Awaited, not aborted: a guard that has fired finishes its kill (a TERM-ignoring group member
    // can outlive the leader).
    ended.send(()).unwrap_or_default();
    if let Some(handle) = guard {
        drop(handle.await);
    }
    // Only now, with the guard told and done: an exec that moved while it waited for its slot.
    if status.is_none() && moved(daemon, id) {
        daemon.lock().swap.end(id);
        return None;
    }
    if target.kind == "exec" {
        set_steps(daemon, id, phase);
    }
    let partial = close_run(daemon, id, log, limit);
    // Before `finish`, whose history line must carry the final totals and counts.
    save_problems(daemon, id, target, builds, false).await;
    Some((status, partial))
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
async fn time_out(daemon: Shared, id: String, limit: Limit, mut ended: oneshot::Receiver<()>) {
    tokio::select! {
        () = sleep(Duration::from_millis(limit.ends_at.saturating_sub(now_ms()))) => {}
        _ = &mut ended => return,
    }
    // The run phase may not have spawned yet (a limit of a few ms): wait for it. Once an update has
    // closed this daemon, the limit is the next one's to enforce.
    let pid = loop {
        {
            let mut st = daemon.lock();
            let closed = st.swap.closed();
            match st.procs.iter_mut().find(|proc| proc.id == id) {
                Some(proc) if !closed && proc.state == St::Running && proc.pid.is_some() => {
                    proc.ending = Some(St::TimedOut);
                    break proc.pid;
                }
                Some(proc) if !proc.ended() => {}
                _ => return,
            }
        }
        tokio::select! {
            () = sleep(Duration::from_millis(20)) => {}
            _ = &mut ended => return,
        }
    };
    if let Some(group_pid) = pid {
        kill_group(group_pid).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_tests_have_a_kill_limit_by_default() {
        let ms = |ms| Some(Duration::from_millis(ms));
        assert_eq!(run_limit("test", None), ms(30 * 60 * 1000), "tests default to 30 min");
        assert_eq!(run_limit("test", Some(0)), None, "0 turns it off");
        assert_eq!(run_limit("bin", None), None, "other kinds have none");
        assert_eq!(run_limit("exec", Some(500)), ms(500));
    }
}

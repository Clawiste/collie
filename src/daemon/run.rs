use super::exec::finish;
use super::herdr::agent_name;
use super::leases::Lease;
use super::leases::PORTS;
use super::lifecycle::{Launch, lifecycle, run_limit};
use super::prepare::prepare_up_front;
use super::profiles::run_profile;
use super::remote::{offload_plan, start_remote};
use super::remote_mirror::mirror;
use super::results::only_args;
use super::run_leases::{Claimed, DeviceClaim, carry, claim_device, sim_fits, sim_source};
use super::sim_devices::{SimSpec, new_sim};
use super::sims::{check_slim, destination, slim_for, stored};
use super::stop::stop_where;
use super::{
    Proc, Scope, Shared, St, Stage, State, coded, common_dir, detect, git, now_ms, who, worktree,
};
use crate::eco::{self, Level, Platform, Resource, Sim, SimKind, Source, Target};
use crate::logs::{LogFile, Record};
use crate::tui::ago;
use anyhow::{Result, bail, ensure};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::result;
use std::sync::{Arc, Mutex};
use tokio::task;

const UDID_NEEDS_DEVICE: &str = "{udid} needs --sim or --physical";

/// `args` with `{udid}` replaced by the leased destination's UDID; `bad_request` when one uses it
/// and there is none.
pub(super) fn with_udid(args: Vec<String>, udid: Option<&str>) -> Result<Vec<String>> {
    match udid {
        Some(dest) => Ok(args.into_iter().map(|arg| arg.replace("{udid}", dest)).collect()),
        None if args.iter().any(|arg| arg.contains("{udid}")) => {
            bail!(coded("bad_request", UDID_NEEDS_DEVICE))
        }
        None => Ok(args),
    }
}

/// `run`'s `simulator`/`physical`, a destination for a command: for exec and tasks only, one of the
/// two, and `device`/`runtime` (the simulator kind) only with `simulator`. Xcode targets choose
/// theirs with `sim set`.
fn check_dest(target: &Target, params: &Value) -> Result<()> {
    let (sim, phys) = (params["simulator"] == true, params["physical"].is_string());
    let command = target.ecosystem == "task";
    if (sim || phys) && !command {
        bail!(coded(
            "bad_request",
            format!(
                "{}: --sim and --physical are for exec and tasks; an Xcode target's destination \
                is `collie sims set`",
                target.name
            )
        ));
    }
    if sim && phys {
        bail!(coded("bad_request", "--sim and --physical: pick one"));
    }
    if command && !sim && (params["device"].is_string() || params["runtime"].is_string()) {
        bail!(coded("bad_request", "--device and --runtime pick the simulator kind for --sim"));
    }
    if phys && !params["slim"].is_null() {
        bail!(coded(
            "bad_request",
            "simslim is simulator-only: --slim and --stock don't go with --physical"
        ));
    }
    Ok(())
}

/// Starts the target named `name` among those detected in `cwd`; with `build_only`, its build
/// alone, refusing `run`'s params for a destination or the run phase.
pub(super) async fn run(
    daemon: &Shared,
    cwd: &Path,
    name: &str,
    holder: &str,
    params: &Value,
    build_only: bool,
) -> Result<Value> {
    let set = |value: &Value| {
        !(value.is_null() || *value == false || value.as_array().is_some_and(Vec::is_empty))
    };
    let run_phase = [
        "device",
        "runtime",
        "simulator",
        "physical",
        "slim",
        "args",
        "only",
        "timeout_ms",
    ];
    if build_only && let Some(key) = run_phase.into_iter().find(|key| set(&params[*key])) {
        bail!(coded(
            "bad_request",
            format!("{name}: a build has no destination or run phase, so no `{key}`")
        ));
    }
    if params["forwarded"] != true && !cwd.is_dir() {
        bail!(coded(
            "not_found",
            format!("{} no longer exists, so {name} can't run there", cwd.display())
        ));
    }
    let mut detected = detect(cwd).await?.into_iter().find(|target| target.name == name);
    // A fresh worktree of a generated project (Tuist, XcodeGen) has no schemes until its
    // `[prepare]` runs.
    if detected.is_none() && prepare_up_front(daemon, cwd, params).await? {
        detected = detect(cwd).await?.into_iter().find(|found| found.name == name);
    }
    let target = detected
        .ok_or_else(|| coded("not_found", format!("no target {name} in {}", cwd.display())))?;
    run_target(daemon, target, holder, params, build_only).await
}

/// A run of `spec` that `run_target` starts as process `id`, for `holder` with `run`'s `params`.
struct Start<'run> {
    daemon: &'run Shared,
    spec: &'run Target,
    holder: &'run str,
    params: &'run Value,
    id: &'run str,
    agent: Option<String>,
    scope: Scope,
    profile: Option<&'run str>,
}

impl Start<'_> {
    /// A run of the same target and dir, a build-only one when this is: a build-only run neither
    /// stops nor is refused by a full one.
    fn same(&self, proc: &Proc) -> bool {
        proc.spec.dir == self.spec.dir
            && proc.spec.name == self.spec.name
            && (proc.scope == Scope::BuildOnly) == (self.scope == Scope::BuildOnly)
    }

    /// Err while the daemon stops, or while another holder's process of the target runs (unless
    /// `take`).
    fn refuse(&self, st: &State) -> Result<()> {
        ensure!(!st.stopping, coded("stopping", "the daemon is stopping"));
        if let (Some(proc), false) = (
            st.procs
                .iter()
                .find(|proc| self.same(proc) && proc.holder != self.holder && !proc.ended()),
            self.params["take"] == true,
        ) {
            bail!(coded(
                "held",
                format!(
                    "{} is held by {}; pass --take to take it over",
                    self.spec.name,
                    who(&proc.holder, proc.agent.as_deref())
                )
            ));
        }
        Ok(())
    }

    /// The device platform of the target's ecosystem.
    fn platform(&self) -> Result<&'static dyn Platform> {
        eco::get(&self.spec.ecosystem)?.platform().ok_or_else(|| {
            coded(
                "bad_request",
                format!("{}: {} targets have no devices", self.spec.name, self.spec.ecosystem),
            )
        })
    }
}

/// `start`'s process as it starts: building, holding nothing yet.
async fn base_proc(start: &Start<'_>, since: u64, forward: Option<Value>) -> Proc {
    let target = start.spec;
    let bdir = target.dir.clone();
    let (branch, worktree, repo) = task::spawn_blocking(move || {
        (git(&bdir, &["branch", "--show-current"]), worktree(&bdir), common_dir(&bdir))
    })
    .await
    .unwrap_or_else(|_| (None, target.dir.clone(), None));
    Proc {
        id: start.id.to_owned(),
        target: target.name.clone(),
        kind: target.kind.clone(),
        dir: target.dir.clone(),
        state: St::Building,
        code: None,
        signal: None,
        pid: None,
        holder: start.holder.into(),
        agent: start.agent.clone(),
        terminal: start.params["terminal"].as_str().map(String::from),
        leases: vec![],
        port: None,
        simulator: None,
        device: None,
        since,
        ended_at: None,
        stage: Stage::Unbuilt,
        blocked: false,
        tests: None,
        scope: start.scope,
        profile: start.profile.map(String::from),
        progress: None,
        steps: None,
        branch,
        worktree,
        repo,
        output_at: None,
        problems: None,
        usage: None,
        awaits_slot: false,
        remote: None,
        not_copied_back: None,
        ending: None,
        forward,
        spec: target.clone(),
    }
}

/// Starts `start` on remote `rname`: synced and started there before replying, so a failure before
/// the remote process exists runs it here instead, as if it never left: same id and log, with the
/// reason in it. Ok(Ok) with the process; Ok(Err) with that reason when it runs here.
async fn start_offloaded(
    start: &Start<'_>,
    base: &mut Proc,
    rname: &str,
) -> Result<result::Result<Value, String>> {
    let (daemon, id, params, name) = (start.daemon, start.id, start.params, &start.spec.name);
    let mut log = LogFile::open(&daemon.log_path(id))?;
    let claimed = {
        let mut st = daemon.lock();
        start.refuse(&st).map(|()| {
            st.procs.push(Proc {
                state: St::Queued,
                remote: Some(json!({"name": rname, "id": null})),
                ..base.clone()
            });
        })
    };
    if let Err(err) = claimed {
        drop(fs::remove_file(daemon.log_path(id)));
        return Err(err);
    }
    daemon.changed();
    drop(stop_where(daemon, |other| start.same(other) && other.id != id).await);
    let why = if params["offload"] == "always" {
        "--remote".to_owned()
    } else {
        daemon.lock().slots.why_away()
    };
    _ = log.append(&Record {
        ts: now_ms(),
        source: Source::Build,
        level: Level::Info,
        line: format!("collie: runs on {rname} ({why})"),
    });
    daemon.feed.logged();
    match start_remote(daemon, id).await {
        Ok(rid) => {
            let proc_json = daemon.lock().procs.iter().find(|pr| pr.id == id).map(|pr| json!(pr));
            drop(tokio::spawn(mirror(
                Arc::clone(daemon),
                id.to_owned(),
                Some(rid),
                Mutex::new(log),
            )));
            proc_json
                .map(Ok)
                .ok_or_else(|| coded("stopped", format!("{name} was stopped while starting")))
        }
        Err(x) => {
            let had = {
                let mut st = daemon.lock();
                let had = st.procs.iter().any(|pr| pr.id == id);
                st.procs.retain(|pr| pr.id != id);
                had
            };
            daemon.changed();
            // Stopped meanwhile (`stop_where` recorded it), or `--remote`, which runs there or not
            // at all.
            if !had || params["offload"] == "always" {
                if had {
                    drop(fs::remove_file(daemon.log_path(id)));
                }
                return Err(x);
            }
            base.forward = None;
            Ok(Err(format!("collie: couldn't run on {rname}: {x:#}; runs here")))
        }
    }
}

/// Where `start` runs: a simulator kind (with whether it shows and its template) for a target that
/// needs one or `--sim`, a physical device for `--physical`, else neither.
async fn run_destination(
    start: &Start<'_>,
    needs: &[Resource],
    dev: Option<String>,
) -> Result<(Option<SimKind>, Option<Sim>, bool, Option<Sim>)> {
    let (params, device, runtime) =
        (start.params, start.params["device"].as_str(), start.params["runtime"].as_str());
    Ok(
        match (
            needs.contains(&Resource::Simulator),
            params["simulator"] == true,
            params["physical"].as_str(),
        ) {
            (true, ..) => {
                destination(start.daemon, start.platform()?, start.spec, device, runtime, dev)
                    .await?
            }
            (false, true, _) => {
                let (pf, dv, (device_owned, runtime_owned)) =
                    (start.platform()?, dev, (device.map(String::from), runtime.map(String::from)));
                let kind = task::spawn_blocking(move || {
                    pf.resolve(
                        &pf.runtimes(dv.as_deref())?,
                        &Value::Null,
                        device_owned.as_deref(),
                        runtime_owned.as_deref(),
                    )
                });
                (Some(kind.await??), None, false, None)
            }
            (false, false, Some(wanted)) => {
                let pf = start.platform()?;
                let list = task::spawn_blocking(move || pf.physical_devices()).await??;
                (None, Some(pf.find_physical(&list, wanted, false)?.sim()), false, None)
            }
            (false, false, None) => (None, None, false, None),
        },
    )
}

/// Checks what `start` asks of its destination, simulator `kind` or physical device `phone`:
/// `{udid}` in `args` needs one, and slimming a simulator. Gives the slimming its simulator gets
/// (`slim_for`, over the stored `choice`), with simslim checked.
async fn check_udid_and_slim(
    start: &Start<'_>,
    kind: Option<&SimKind>,
    phone: Option<&Sim>,
    choice: &Value,
    args: &[String],
) -> Result<Option<Vec<String>>> {
    if kind.is_none() && phone.is_none() {
        drop(with_udid(args.to_vec(), None)?);
    }
    let params = start.params;
    let slim = slim_for(&params["slim"], &choice["slim"], phone.is_some())?;
    if !params["slim"].is_null() && kind.is_none() && phone.is_none() {
        bail!(coded(
            "bad_request",
            "--slim and --stock are for a simulator: an iOS target's, or --sim's"
        ));
    }
    if let Some(except) = slim.clone() {
        let pf = start.platform()?;
        task::spawn_blocking(move || check_slim(pf, &except)).await??;
    }
    Ok(slim)
}

/// The held check, the carry and a placeholder process, under one lock, so a second run of this
/// target arriving while this one creates its device sees it: another holder gets `held`; the same
/// holder restarts it. A physical device is leased here too, needing no I/O: `busy` then leaves
/// nothing behind, like `held`. Gives the carried lease (or the physical device's) and, when the
/// run queues for the device, its waiter.
fn claim_run(
    start: &Start<'_>,
    base: &Proc,
    kind: Option<&SimKind>,
    phone: Option<&Sim>,
    slim: Option<&[String]>,
) -> Result<Claimed> {
    let mut st = start.daemon.lock();
    start.refuse(&st)?;
    let kept = match (kind, phone) {
        (Some(wanted), _) => Ok((
            carry(&mut st, sim_source(start.spec, start.holder), sim_fits(wanted, slim)),
            None,
        )),
        (None, Some(dev)) => claim_device(
            &mut st,
            |proc| start.same(proc),
            DeviceClaim {
                holder: start.holder,
                agent: start.agent.clone(),
                take: start.params["take"] == true,
                dev,
                name: &start.spec.name,
            },
            (start.params["queue"] == true).then_some(start.id),
        ),
        (None, None) => Ok((None, None)),
    };
    let claimed = kept.inspect(|(held, queued)| {
        st.procs.push(Proc {
            leases: held.iter().map(|lease| lease.id).collect(),
            simulator: held.as_ref().and_then(|lease| lease.simulator.clone()),
            // A queued run shows the device it waits for.
            device: held
                .as_ref()
                .and_then(|lease| lease.device.clone())
                .or_else(|| phone.cloned().filter(|_| queued.is_some())),
            ..base.clone()
        });
    });
    drop(st);
    claimed
}

/// A new simulator for `start` (`new_sim`), with how that went in its log; one that failed to slim
/// is retired.
async fn new_run_sim(
    start: &Start<'_>,
    pf: &'static dyn Platform,
    spec: SimSpec,
    log: &mut LogFile,
) -> Result<Lease> {
    let daemon = start.daemon;
    let started = now_ms();
    let (lease, note, slimmed) =
        new_sim(daemon, pf, start.holder, start.agent.clone(), spec, true).await?;
    if let Some((level, line)) = note {
        _ = log.append(&Record {
            ts: now_ms(),
            source: Source::Build,
            level,
            line,
        });
    }
    if let Some(except) = lease.simulator.as_ref().and_then(|sim| sim.slim.as_ref()) {
        let but = if except.is_empty() {
            String::new()
        } else {
            format!(" except {}", except.join(","))
        };
        let line = format!(
            "collie: simulator created and slimmed{but} in {}",
            ago(now_ms().saturating_sub(started))
        );
        _ = log.append(&Record {
            ts: now_ms(),
            source: Source::Build,
            level: Level::Info,
            line,
        });
    }
    daemon.feed.logged();
    if let Err(err) = slimmed {
        _ = log.append(&Record {
            ts: now_ms(),
            source: Source::Build,
            level: Level::Error,
            line: format!("collie: {err:#}"),
        });
        daemon.feed.logged();
        // Possibly half slimmed: retired now, never carried as stock.
        drop(daemon.lock().leases.release(lease.id, now_ms()));
        daemon.changed();
        return Err(err);
    }
    Ok(lease)
}

/// A run lease on a free port for each port in `needs`, onto `granted`.
fn lease_ports(start: &Start<'_>, needs: &[Resource], granted: &mut Vec<Lease>) -> Result<()> {
    for need in needs {
        if let Resource::Port { preferred } = need {
            let mut st = start.daemon.lock();
            let port = st
                .leases
                .pick(PORTS, *preferred, false)
                .ok_or_else(|| coded("unavailable", "no free port in 3000-3999"))?;
            let lid = st.leases.reserve();
            granted.push(st.leases.grant(Lease {
                id: lid,
                holder: start.holder.into(),
                agent: start.agent.clone(),
                port: Some(port),
                run: true,
                acquired_at: now_ms(),
                ..Default::default()
            }));
        }
    }
    Ok(())
}

/// A started process, its port, simulator and device.
type Settled = (Value, Option<u16>, Option<Sim>, Option<Sim>);

/// Records on process `start.id` what `granted` gave it (all but the carried `kept_id`, which it
/// holds already), with `waits_for` as its device when no lease has one: the process, its port,
/// simulator and device. Err once the process is gone (stopped, taken over or restarted while
/// leasing) or `got` failed.
fn settle(
    start: &Start<'_>,
    granted: &[Lease],
    kept_id: Option<u64>,
    waits_for: Option<Sim>,
    got: Result<()>,
) -> Result<Settled> {
    let (daemon, id, name) = (start.daemon, start.id, &start.spec.name);
    let ids: Vec<u64> = granted.iter().map(|lease| lease.id).collect();
    let mut st = daemon.lock();
    let Some(proc) = st.procs.iter_mut().find(|proc| proc.id == id) else {
        // Stopped, taken over or restarted while leasing: release what this run took, except a
        // carried lease a newer run of the same holder has carried on.
        let held: Vec<u64> = st.procs.iter().flat_map(|proc| proc.leases.clone()).collect();
        drop(
            st.leases
                .remove(|lease| ids.contains(&lease.id) && !held.contains(&lease.id), now_ms()),
        );
        drop(st);
        daemon.changed();
        return Err(got.err().unwrap_or_else(|| {
            coded("stopped", format!("{name} was stopped or restarted while starting"))
        }));
    };
    // Appends only what this run granted: the carried lease is already in `proc.leases` unless a
    // newer run of the same holder carried it away meanwhile, and then it must stay away.
    proc.leases
        .extend(ids.iter().filter(|granted_id| Some(**granted_id) != kept_id));
    let mine: Vec<&Lease> =
        granted.iter().filter(|lease| proc.leases.contains(&lease.id)).collect();
    let (port, simulator) = (
        mine.iter().find_map(|lease| lease.port),
        mine.iter().find_map(|lease| lease.simulator.clone()),
    );
    let device = mine.iter().find_map(|lease| lease.device.clone()).or(waits_for);
    (proc.port, proc.simulator, proc.device) = (port, simulator.clone(), device.clone());
    if let Err(err) = got {
        // Ends like a failed build: the device stays with the ended process for the holder's next
        // run (A1).
        drop(st);
        finish(daemon, id, None);
        return Err(err);
    }
    let proc_json = json!(proc);
    drop(st);
    daemon.changed();
    Ok((proc_json, port, simulator, device))
}

/// Process `id`'s new log, starting with its profile's record and the offload `warn`.
fn open_log(
    daemon: &Shared,
    id: &str,
    profile: Option<String>,
    warn: Option<String>,
) -> Result<LogFile> {
    let mut log = LogFile::open(&daemon.log_path(id))?;
    let head = profile.map(|line| (Level::Info, line)).into_iter();
    for (level, line) in head.chain(warn.map(|line| (Level::Warn, line))) {
        _ = log.append(&Record {
            ts: now_ms(),
            source: Source::Build,
            level,
            line,
        });
    }
    daemon.feed.logged();
    Ok(log)
}

/// What a run builds and runs: its build alone with `build_only`, else only the tests `only` names
/// when it names any.
const fn run_scope(build_only: bool, only: &[String]) -> Scope {
    match (build_only, only.is_empty()) {
        (true, _) => Scope::BuildOnly,
        (false, true) => Scope::Full,
        (false, false) => Scope::SomeTests,
    }
}

/// Starts a process for `target` with `run`'s params: `take`, `env`, `device`, `runtime`,
/// `profile`, and `args` and `timeout_ms` for the run phase; with `build_only`, its build alone.
pub(super) async fn run_target(
    daemon: &Shared,
    target: Target,
    holder: &str,
    params: &Value,
    build_only: bool,
) -> Result<Value> {
    let env: HashMap<String, String> =
        serde_json::from_value(params["env"].clone()).unwrap_or_default();
    let args: Vec<String> = serde_json::from_value(params["args"].clone()).unwrap_or_default();
    let limit = run_limit(&target.kind, params["timeout_ms"].as_u64());
    let ecosystem = eco::get(&target.ecosystem)?;
    ecosystem.check_args(&target, &args)?;
    let only: Vec<String> = serde_json::from_value(params["only"].clone()).unwrap_or_default();
    let run_args = only_args(ecosystem, &target, &only, args)?;
    check_dest(&target, params)?;
    let scope = run_scope(build_only, &only);
    let needs = if build_only { vec![] } else { ecosystem.needs(&target) };
    // Before any lease is taken, so a kind that isn't installed fails without side effects.
    let dev = eco::caller_developer_dir(&target.dir, &env);
    // Stored only for a target that runs on a simulator; an exec's or task's `--sim` has the run's
    // flags alone.
    let choice = if needs.contains(&Resource::Simulator) {
        let (path, st) = (daemon.dir.join("sims.json"), target.clone());
        task::spawn_blocking(move || stored(&path, &st).1).await?
    } else {
        Value::Null
    };
    let profile = run_profile(&target, params, &choice, build_only)?;
    let (forward, offload, mut warn) =
        offload_plan(daemon, &target, holder, params, &choice, build_only).await?;
    let now = now_ms();
    let id = format!("{}-{now}", target.name.replace('/', "_"));
    let agent = agent_name(holder).await;
    let start = Start {
        daemon,
        spec: &target,
        holder,
        params,
        id: &id,
        agent,
        scope,
        profile: profile.as_ref().map(|(name, ..)| name.as_str()),
    };
    let mut base = base_proc(&start, now, forward).await;
    if let Some(rname) = offload {
        match start_offloaded(&start, &mut base, &rname).await? {
            Ok(offloaded) => return Ok(offloaded),
            Err(why) => warn = Some(why),
        }
    }
    let (kind, phone, head, template) = run_destination(&start, &needs, dev.clone()).await?;
    let slim =
        check_udid_and_slim(&start, kind.as_ref(), phone.as_ref(), &choice, &run_args).await?;
    let profile_line = profile.as_ref().map(|(_, _, line)| line.clone());
    let mut log = open_log(daemon, &id, profile_line, warn)?;
    let claim = claim_run(&start, &base, kind.as_ref(), phone.as_ref(), slim.as_deref());
    let (kept, queued) = match claim {
        Ok(claimed) => claimed,
        Err(err) => {
            // Rejected before the process exists: its log would be an empty orphan.
            drop(fs::remove_file(daemon.log_path(&id)));
            return Err(err);
        }
    };
    daemon.changed();
    drop(stop_where(daemon, |other| start.same(other) && other.id != id).await);

    let kept_id = kept.as_ref().map(|lease| lease.id);
    let mut granted: Vec<Lease> = kept.into_iter().collect();
    let got: Result<()> = async {
        if let (Some(sim_kind), true) = (kind, granted.is_empty()) {
            let spec = SimSpec {
                kind: sim_kind,
                dev,
                template,
                slim: slim.clone(),
            };
            granted.push(new_run_sim(&start, start.platform()?, spec, &mut log).await?);
        }
        lease_ports(&start, &needs, &mut granted)
    }
    .await;

    let (started, port, simulator, device) =
        settle(&start, &granted, kept_id, queued.as_ref().and(phone), got)?;
    drop(tokio::spawn(lifecycle(
        Arc::clone(daemon),
        ecosystem,
        Launch {
            id,
            spec: target,
            env,
            port,
            udid: simulator.map(|sim| sim.udid),
            device: device.map(|sim| sim.udid),
            head,
            queued,
            args: run_args,
            limit,
            log: Mutex::new(log),
            profile: profile.map(|(_, applied, _)| applied).unwrap_or_default(),
        },
    )));
    Ok(started)
}

/// `exec`: runs `params["args"]` in `cwd` as an exec target, named `params["name"]` or after its
/// first two words.
pub(super) async fn run_exec(
    daemon: &Shared,
    cwd: &Path,
    holder: &str,
    params: &Value,
) -> Result<Value> {
    let args: Vec<String> = serde_json::from_value(params["args"].clone()).unwrap_or_default();
    if args.is_empty() {
        bail!(coded(
            "bad_request",
            "exec needs a command: collie exec -- <cmd> [args\u{2026}]"
        ));
    }
    let name = params["name"]
        .as_str()
        .map_or_else(|| args.iter().take(2).cloned().collect::<Vec<_>>().join(" "), Into::into);
    let target = Target {
        name,
        ecosystem: "task".into(),
        dir: cwd.to_path_buf(),
        kind: "exec".into(),
        package: None,
        needs_port: false,
        port: None,
        cargo_target_dir: None,
        offload: None,
        profile: None,
    };
    run_target(daemon, target, holder, params, false).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::feed::{Feed, Reader};
    use crate::daemon::leases::Leases;
    use crate::daemon::testkit::*;
    use crate::daemon::{Coded, Daemon};
    use std::time::Duration;
    use tokio::sync::{Notify, broadcast};
    use tokio::time;

    #[tokio::test]
    async fn a_reader_already_following_a_run_gets_the_reason_it_fell_back_here() {
        let daemon = Arc::new(Daemon {
            st: Mutex::new(state(Leases::default())),
            tx: broadcast::channel(16).0,
            dir: scratch(),
            logs: scratch(),
            built: 0,
            wake: Notify::default(),
            feed: Feed::new(),
        });
        let hello = json!({"logs": ["test-1"], "log_group_ms": 0_i32});
        let mut reader = Reader::open(&daemon, &hello).unwrap();
        assert_eq!(reader.next(&daemon).await["reset"], true);
        let why = "collie: couldn't run on mini: no Xcode; runs here";
        drop(open_log(&daemon, "test-1", None, Some(why.into())).unwrap());
        let message = time::timeout(Duration::from_secs(10), reader.next(&daemon))
            .await
            .expect("the line wakes the reader");
        assert_eq!(message["records"][0]["line"], why, "{message}");
    }

    #[test]
    fn udid_fills_the_destination_args_and_needs_a_lease() {
        let strings = |words: &[&str]| words.iter().map(ToString::to_string).collect::<Vec<_>>();
        let args = strings(&["test", "-destination", "id={udid}", "{udid}"]);
        assert_eq!(
            with_udid(args.clone(), Some("U1")).unwrap(),
            strings(&["test", "-destination", "id=U1", "U1"])
        );
        assert_eq!(
            with_udid(args, None).unwrap_err().downcast_ref::<Coded>().unwrap().0,
            "bad_request"
        );
        assert_eq!(with_udid(strings(&["true"]), None).unwrap(), strings(&["true"]));
    }

    #[test]
    fn a_destination_is_for_commands_one_at_a_time() {
        let target_of = |ecosystem: &str, kind: &str| Target {
            name: "t".into(),
            ecosystem: ecosystem.into(),
            dir: "/w".into(),
            kind: kind.into(),
            package: None,
            needs_port: false,
            port: None,
            cargo_target_dir: None,
            offload: None,
            profile: None,
        };
        let code = |target: &Target, params: Value| {
            check_dest(target, &params)
                .err()
                .map(|err| err.downcast_ref::<Coded>().unwrap().0.clone())
        };
        assert_eq!(
            code(&target_of("cargo", "test"), json!({"simulator": true})),
            Some("bad_request".into())
        );
        assert_eq!(
            code(
                &target_of("task", "exec"),
                json!({"simulator": true, "physical": "Test iPhone"})
            ),
            Some("bad_request".into())
        );
        assert_eq!(
            code(&target_of("task", "exec"), json!({"device": "iPhone 18 Pro"})),
            Some("bad_request".into())
        );
        assert_eq!(
            code(
                &target_of("task", "exec"),
                json!({"simulator": true, "device": "iPhone 18 Pro"})
            ),
            None
        );
        assert_eq!(code(&target_of("task", "task"), json!({"physical": "Test iPhone"})), None);
        assert_eq!(
            code(&target_of("xcode", "app"), json!({"device": "iPhone 18 Pro"})),
            None,
            "an Xcode target's own --device"
        );
    }
}

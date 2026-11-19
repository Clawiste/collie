use super::exec::{
    Launch, PREPARE, finish, lifecycle, prepare_due, prepared, run_limit, stop_where,
};
use super::herdr::agent_name;
use super::leases::PORTS;
use super::leases::{Ask, Lease, TTL_MS};
use super::remote::{mirror, offload_plan, start_remote};
use super::results::only_args;
use super::sims::{SimSpec, check_slim, destination, new_sim, slim_for, stored};
use super::slots::slot_holders;
use super::{
    Coded, D, Proc, Scope, St, Stage, State, coded, detect, git, now_ms, port_open, quiet, who,
    worktree,
};
use crate::eco::{self, Level, Platform, Resource, Sim, SimKind, Source, Target};
use crate::logs::{self, Filter, LogFile, Record};
use anyhow::{Context as _, Result, bail, ensure};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;
use tokio::time::sleep;

/// Takes the lease `fits` picks (a simulator still of the wanted kind, or the chosen physical
/// device) out of a process `from` picks (the holder's own for this target), so stopping that
/// process for a restart keeps it, and a simulator stays booted with the app's data. Renews it:
/// each run gets a fresh TTL.
pub(super) fn carry(
    st: &mut State,
    from: impl Fn(&Proc) -> bool,
    fits: impl Fn(&Lease) -> bool,
) -> Option<Lease> {
    let State { procs, leases, .. } = st;
    procs.iter_mut().filter(|p| from(p)).find_map(|p| {
        let id = leases.held.iter().find(|l| p.leases.contains(&l.id) && fits(l))?.id;
        p.leases.retain(|l| *l != id);
        leases.renew(id, now_ms())
    })
}

/// `carry`'s `from` for a simulator run of `t` by `holder`: the holder's own process of `t`, and
/// for a test also its ended test processes in `t`'s dir (any test target), so a worktree's test
/// runs share one booted device in turn. Never another test target's running process.
fn sim_source<'a>(t: &'a Target, holder: &'a str) -> impl Fn(&Proc) -> bool + 'a {
    move |p| {
        p.holder == holder
            && p.t.dir == t.dir
            && (p.t.name == t.name || t.kind == "test" && p.t.kind == "test" && p.ended())
    }
}

/// `carry`'s pick for a simulator run: the device must still be of the wanted kind and slim
/// setting. A slim device whose runtime doesn't keep it across a reboot (before iOS 18.5) never
/// fits: it may have rebooted stock since.
// ponytail: so re-runs there slim a new device each time (about a minute); verify on carry if that
// bites.
pub(super) fn sim_fits<'a>(
    kind: &'a SimKind,
    slim: Option<&'a [String]>,
) -> impl Fn(&Lease) -> bool + 'a {
    move |l| {
        l.simulator.as_ref().is_some_and(|s| {
            let persists =
                || eco::platform(&s.platform).is_some_and(|pf| pf.slim_persists(&s.runtime));
            s.device == kind.device_name
                && s.runtime == kind.runtime_name
                && s.slim.as_deref() == slim
                && (slim.is_none() || persists())
        })
    }
}

/// A run of target `name` by `holder` on physical device `dev`; with `take`, taking the target over
/// from anyone.
struct DeviceClaim<'a> {
    holder: &'a str,
    agent: Option<String>,
    take: bool,
    dev: &'a Sim,
    name: &'a str,
}

/// The lease a run of `name` takes on physical device `dev`: carried from `holder`'s own process
/// for this target (with `take`, from anyone's), else `holder`'s free-standing lease on it (from
/// `dibs acquire device`), else a new one. Code `busy` while any other lease has the device; a run
/// doesn't queue for it.
fn lease_device(
    st: &mut State,
    same: impl Fn(&Proc) -> bool,
    claim: DeviceClaim<'_>,
) -> Result<Lease> {
    let DeviceClaim { holder, agent, take, dev, name } = claim;
    let on = |l: &Lease| l.device.as_ref().is_some_and(|s| s.udid == dev.udid);
    if let Some(l) = carry(st, |p| same(p) && (take || p.holder == holder), on) {
        // A take-over hands the device over with the target, so no waiter gets it while the old
        // process stops.
        let Some(x) = st.leases.held.iter_mut().find(|x| x.id == l.id && x.holder != holder) else {
            return Ok(l);
        };
        (x.holder, x.agent) = (holder.into(), agent);
        let x = x.clone();
        st.leases.save();
        return Ok(x);
    }
    let State { procs, leases, .. } = st;
    let free_standing =
        |l: &Lease| l.holder == holder && !procs.iter().any(|p| p.leases.contains(&l.id));
    if let Some(i) = leases.held.iter().position(|l| on(l) && free_standing(l)) {
        // Now the process's: released when it ends, and dropped by a daemon restart like any run
        // lease.
        let l = &mut leases.held[i];
        (l.run, l.expires_at) = (true, now_ms() + TTL_MS);
        let l = l.clone();
        leases.save();
        return Ok(l);
    }
    if let Some(l) = leases.device_lease(&dev.udid) {
        bail!(coded(
            "busy",
            format!(
                "{}: dibs held by {}; the CLI's `collie run`/`exec` queue for it (unless \
                 --no-queue), or run on a simulator this once with `collie run \"{name}\" \
                 --runtime <version>`",
                dev.name,
                who(&l.holder, l.agent.as_deref())
            )
        ));
    }
    let id = leases.reserve();
    Ok(leases.grant(Lease {
        id,
        holder: holder.into(),
        agent,
        device: Some(dev.clone()),
        run: true,
        acquired_at: now_ms(),
        ..Default::default()
    }))
}

type Claimed = (Option<Lease>, Option<oneshot::Receiver<Lease>>);

/// `lease_device`; or, when that is `busy` and the run may queue (`queue`: its process id; the
/// CLI's runs, never the pane's), a waiter for the device tagged with the process, which
/// `lifecycle` awaits before the run phase.
fn claim_device(
    st: &mut State,
    same: impl Fn(&Proc) -> bool,
    claim: DeviceClaim<'_>,
    queue: Option<&str>,
) -> Result<Claimed> {
    let (holder, agent, dev) = (claim.holder, claim.agent.clone(), claim.dev);
    match lease_device(st, same, claim) {
        Err(e) if queue.is_some() && e.downcast_ref::<Coded>().is_some_and(|c| c.0 == "busy") => {
            let (_, rx) = st.leases.enqueue(
                Ask {
                    holder,
                    agent,
                    device: Some(dev.clone()),
                    ..Default::default()
                },
                queue.map(String::from),
                now_ms(),
            );
            Ok((None, Some(rx)))
        }
        r => r.map(|l| (Some(l), None)),
    }
}

/// Makes the lease a queued process `id` was handed its run lease (released with it, dropped by a
/// daemon restart), renewed. False when the process is gone (the lease is released) or the lease is
/// (it expired while the build ran).
pub(super) fn adopt(st: &mut State, id: &str, l: &Lease) -> bool {
    let State { procs, leases, .. } = st;
    let Some(p) = procs.iter_mut().find(|p| p.id == id) else {
        leases.release(l.id, now_ms());
        return false;
    };
    let Some(x) = leases.held.iter_mut().find(|x| x.id == l.id) else {
        return false;
    };
    (x.run, x.expires_at, x.process) = (true, now_ms() + TTL_MS, None);
    p.leases.push(l.id);
    p.device.clone_from(&l.device);
    leases.save();
    true
}

const UDID_NEEDS_DEVICE: &str = "{udid} needs --sim or --physical";

/// `args` with `{udid}` replaced by the leased destination's UDID; `bad_request` when one uses it
/// and there is none.
pub(super) fn with_udid(args: Vec<String>, udid: Option<&str>) -> Result<Vec<String>> {
    match udid {
        Some(u) => Ok(args.into_iter().map(|a| a.replace("{udid}", u)).collect()),
        None if args.iter().any(|a| a.contains("{udid}")) => {
            bail!(coded("bad_request", UDID_NEEDS_DEVICE))
        }
        None => Ok(args),
    }
}

/// `run`'s `simulator`/`physical`, a destination for a command: for exec and tasks only, one of the
/// two, and `device`/`runtime` (the simulator kind) only with `simulator`. Xcode targets choose
/// theirs with `sim set`.
fn check_dest(t: &Target, p: &Value) -> Result<()> {
    let (sim, phys) = (p["simulator"] == true, p["physical"].is_string());
    let command = t.ecosystem == "task";
    if (sim || phys) && !command {
        bail!(coded(
            "bad_request",
            format!(
                "{}: --sim and --physical are for exec and tasks; an Xcode target's destination \
                 is `collie sims set`",
                t.name
            )
        ));
    }
    if sim && phys {
        bail!(coded("bad_request", "--sim and --physical: pick one"));
    }
    if command && !sim && (p["device"].is_string() || p["runtime"].is_string()) {
        bail!(coded("bad_request", "--device and --runtime pick the simulator kind for --sim"));
    }
    if phys && !p["slim"].is_null() {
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
    d: &D,
    cwd: &Path,
    name: &str,
    holder: &str,
    p: &Value,
    build_only: bool,
) -> Result<Value> {
    let set = |v: &Value| !(v.is_null() || *v == false || v.as_array().is_some_and(Vec::is_empty));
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
    if build_only && let Some(k) = run_phase.into_iter().find(|k| set(&p[*k])) {
        bail!(coded(
            "bad_request",
            format!("{name}: a build has no destination or run phase, so no `{k}`")
        ));
    }
    let mut t = detect(cwd).await?.into_iter().find(|t| t.name == name);
    // A fresh worktree of a generated project (Tuist, XcodeGen) has no schemes until its
    // `[prepare]` runs.
    if t.is_none() && prepare_up_front(d, cwd, p).await? {
        t = detect(cwd).await?.into_iter().find(|found| found.name == name);
    }
    let t =
        t.ok_or_else(|| coded("not_found", format!("no target {name} in {}", cwd.display())))?;
    run_target(d, t, holder, p, build_only).await
}

/// Runs the `[prepare]` covering `cwd` when due, outside any process (there is no target to log
/// under yet), with `p`'s env. False when none is due; error `prepare_failed` with its output's
/// tail when it fails.
async fn prepare_up_front(d: &D, cwd: &Path, p: &Value) -> Result<bool> {
    let _g = PREPARE.lock().await;
    let Some((root, prep)) = prepare_due(&d.dir, cwd)? else {
        return Ok(false);
    };
    let env: HashMap<String, String> = serde_json::from_value(p["env"].clone()).unwrap_or_default();
    let mut cmd = tokio::process::Command::new("sh");
    cmd.args(["-c", &prep.cmd]).current_dir(&root).envs(env).stdin(Stdio::null());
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
    prepared(&d.dir, &root);
    Ok(true)
}

/// A run of `t` that `run_target` starts as process `id`, for `holder` with `run`'s params `p`.
struct Start<'a> {
    d: &'a D,
    t: &'a Target,
    holder: &'a str,
    p: &'a Value,
    id: &'a str,
    agent: Option<String>,
    scope: Scope,
}

impl Start<'_> {
    /// A run of the same target and dir, a build-only one when this is: a build-only run neither
    /// stops nor is refused by a full one.
    fn same(&self, p: &Proc) -> bool {
        p.t.dir == self.t.dir
            && p.t.name == self.t.name
            && (p.scope == Scope::BuildOnly) == (self.scope == Scope::BuildOnly)
    }

    /// Err while the daemon stops, or while another holder's process of the target runs (unless
    /// `take`).
    fn refuse(&self, st: &State) -> Result<()> {
        ensure!(!st.stopping, coded("stopping", "the daemon is stopping"));
        if let (Some(p), false) = (
            st.procs.iter().find(|p| self.same(p) && p.holder != self.holder && !p.ended()),
            self.p["take"] == true,
        ) {
            bail!(coded(
                "held",
                format!(
                    "{} is held by {}; pass --take to take it over",
                    self.t.name,
                    who(&p.holder, p.agent.as_deref())
                )
            ));
        }
        Ok(())
    }

    /// The device platform of the target's ecosystem.
    fn platform(&self) -> Result<&'static dyn Platform> {
        eco::get(&self.t.ecosystem).platform().ok_or_else(|| {
            coded(
                "bad_request",
                format!("{}: {} targets have no devices", self.t.name, self.t.ecosystem),
            )
        })
    }
}

/// `s`'s process as it starts: building, holding nothing yet.
async fn base_proc(s: &Start<'_>, since: u64, forward: Option<Value>) -> Proc {
    let t = s.t;
    let bdir = t.dir.clone();
    let (branch, worktree) = tokio::task::spawn_blocking(move || {
        (git(&bdir, &["branch", "--show-current"]), worktree(&bdir))
    })
    .await
    .unwrap_or_else(|_| (None, t.dir.clone()));
    Proc {
        id: s.id.to_owned(),
        target: t.name.clone(),
        kind: t.kind.clone(),
        dir: t.dir.clone(),
        state: St::Building,
        code: None,
        signal: None,
        pid: None,
        holder: s.holder.into(),
        agent: s.agent.clone(),
        leases: vec![],
        port: None,
        simulator: None,
        device: None,
        since,
        ended_at: None,
        stage: Stage::Unbuilt,
        blocked: false,
        tests: None,
        scope: s.scope,
        progress: None,
        steps: None,
        branch,
        worktree,
        output_at: None,
        problems: None,
        usage: None,
        awaits_slot: false,
        remote: None,
        ending: None,
        forward,
        t: t.clone(),
    }
}

/// Starts `s` on remote `rname`: synced and started there before replying, so a failure before the
/// remote process exists runs it here instead, as if it never left: same id and log, with the
/// reason in it. Ok(Ok) with the process; Ok(Err) with that reason when it runs here.
async fn start_offloaded(
    s: &Start<'_>,
    base: &mut Proc,
    rname: &str,
) -> Result<std::result::Result<Value, String>> {
    let (d, id, p, name) = (s.d, s.id, s.p, &s.t.name);
    let mut log = LogFile::open(&d.log_path(id))?;
    let claimed = {
        let mut st = d.lock();
        s.refuse(&st).map(|()| {
            st.procs.push(Proc {
                state: St::Queued,
                remote: Some(json!({"name": rname, "id": null})),
                ..base.clone()
            });
        })
    };
    if let Err(e) = claimed {
        drop(std::fs::remove_file(d.log_path(id)));
        return Err(e);
    }
    d.changed();
    stop_where(d, |other| s.same(other) && other.id != id).await;
    let why = if p["offload"] == "always" {
        "--remote"
    } else {
        "local build slots full"
    };
    log.append(&Record {
        ts: now_ms(),
        source: Source::Build,
        level: Level::Info,
        line: format!("collie: runs on {rname} ({why})"),
    });
    match start_remote(d, id).await {
        Ok(rid) => {
            let v = d.lock().procs.iter().find(|pr| pr.id == id).map(|pr| json!(pr));
            tokio::spawn(mirror(Arc::clone(d), id.to_owned(), Some(rid), Mutex::new(log)));
            v.map(Ok)
                .ok_or_else(|| coded("stopped", format!("{name} was stopped while starting")))
        }
        Err(x) => {
            let had = {
                let mut st = d.lock();
                let had = st.procs.iter().any(|pr| pr.id == id);
                st.procs.retain(|pr| pr.id != id);
                had
            };
            d.changed();
            // Stopped meanwhile (`stop_where` recorded it), or `--remote`, which runs there or not
            // at all.
            if !had || p["offload"] == "always" {
                if had {
                    drop(std::fs::remove_file(d.log_path(id)));
                }
                return Err(x);
            }
            base.forward = None;
            Ok(Err(format!("collie: couldn't run on {rname}: {x:#}; runs here")))
        }
    }
}

/// Where `s` runs: a simulator kind (with whether it shows and its template) for a target that
/// needs one or `--sim`, a physical device for `--physical`, else neither.
async fn run_destination(
    s: &Start<'_>,
    needs: &[Resource],
    dev: Option<String>,
) -> Result<(Option<SimKind>, Option<Sim>, bool, Option<Sim>)> {
    let (p, device, runtime) = (s.p, s.p["device"].as_str(), s.p["runtime"].as_str());
    Ok(
        match (
            needs.contains(&Resource::Simulator),
            p["simulator"] == true,
            p["physical"].as_str(),
        ) {
            (true, ..) => destination(s.d, s.platform()?, s.t, device, runtime, dev).await?,
            (false, true, _) => {
                let (pf, dv, (device, runtime)) =
                    (s.platform()?, dev, (device.map(String::from), runtime.map(String::from)));
                let kind = tokio::task::spawn_blocking(move || {
                    pf.resolve(
                        &pf.runtimes(dv.as_deref())?,
                        &Value::Null,
                        device.as_deref(),
                        runtime.as_deref(),
                    )
                });
                (Some(kind.await??), None, false, None)
            }
            (false, false, Some(q)) => {
                let pf = s.platform()?;
                let list = tokio::task::spawn_blocking(move || pf.physical_devices()).await??;
                (None, Some(pf.find_physical(&list, q, false)?.sim()), false, None)
            }
            (false, false, None) => (None, None, false, None),
        },
    )
}

/// Checks what `s` asks of its destination, simulator `kind` or physical device `phone`: `{udid}`
/// in `args` needs one, and slimming a simulator. Gives the slimming its simulator gets
/// (`slim_for`, over the stored `choice`), with simslim checked.
async fn check_udid_and_slim(
    s: &Start<'_>,
    kind: Option<&SimKind>,
    phone: Option<&Sim>,
    choice: &Value,
    args: &[String],
) -> Result<Option<Vec<String>>> {
    if kind.is_none() && phone.is_none() {
        with_udid(args.to_vec(), None)?;
    }
    let p = s.p;
    let slim = slim_for(&p["slim"], &choice["slim"], phone.is_some())?;
    if !p["slim"].is_null() && kind.is_none() && phone.is_none() {
        bail!(coded(
            "bad_request",
            "--slim and --stock are for a simulator: an iOS target's, or --sim's"
        ));
    }
    if let Some(except) = slim.clone() {
        let pf = s.platform()?;
        tokio::task::spawn_blocking(move || check_slim(pf, &except)).await??;
    }
    Ok(slim)
}

/// The held check, the carry and a placeholder process, under one lock, so a second run of this
/// target arriving while this one creates its device sees it: another holder gets `held`; the same
/// holder restarts it. A physical device is leased here too, needing no I/O: `busy` then leaves
/// nothing behind, like `held`. Gives the carried lease (or the physical device's) and, when the
/// run queues for the device, its waiter.
fn claim_run(
    s: &Start<'_>,
    base: &Proc,
    kind: Option<&SimKind>,
    phone: Option<&Sim>,
    slim: Option<&[String]>,
) -> Result<Claimed> {
    let mut st = s.d.lock();
    s.refuse(&st)?;
    let kept = match (kind, phone) {
        (Some(k), _) => Ok((carry(&mut st, sim_source(s.t, s.holder), sim_fits(k, slim)), None)),
        (None, Some(dev)) => claim_device(
            &mut st,
            |p| s.same(p),
            DeviceClaim {
                holder: s.holder,
                agent: s.agent.clone(),
                take: s.p["take"] == true,
                dev,
                name: &s.t.name,
            },
            (s.p["queue"] == true).then_some(s.id),
        ),
        (None, None) => Ok((None, None)),
    };
    let claimed = kept.inspect(|(kept, queued)| {
        st.procs.push(Proc {
            leases: kept.iter().map(|l| l.id).collect(),
            simulator: kept.as_ref().and_then(|l| l.simulator.clone()),
            // A queued run shows the device it waits for.
            device: kept
                .as_ref()
                .and_then(|l| l.device.clone())
                .or_else(|| phone.cloned().filter(|_| queued.is_some())),
            ..base.clone()
        });
    });
    drop(st);
    claimed
}

/// A new simulator for `s` (`new_sim`), with how that went in its log; one that failed to slim is
/// retired.
async fn new_run_sim(
    s: &Start<'_>,
    pf: &'static dyn Platform,
    spec: SimSpec,
    log: &mut LogFile,
) -> Result<Lease> {
    let d = s.d;
    let started = now_ms();
    let (l, note, slimmed) = new_sim(d, pf, s.holder, s.agent.clone(), spec, true).await?;
    if let Some((level, line)) = note {
        log.append(&Record {
            ts: now_ms(),
            source: Source::Build,
            level,
            line,
        });
    }
    if let Some(except) = l.simulator.as_ref().and_then(|sim| sim.slim.as_ref()) {
        let but = if except.is_empty() {
            String::new()
        } else {
            format!(" except {}", except.join(","))
        };
        let line = format!(
            "collie: simulator created and slimmed{but} in {}",
            crate::tui::ago(now_ms() - started)
        );
        log.append(&Record {
            ts: now_ms(),
            source: Source::Build,
            level: Level::Info,
            line,
        });
    }
    if let Err(e) = slimmed {
        log.append(&Record {
            ts: now_ms(),
            source: Source::Build,
            level: Level::Error,
            line: format!("collie: {e:#}"),
        });
        // Possibly half slimmed: retired now, never carried as stock.
        d.lock().leases.release(l.id, now_ms());
        d.changed();
        return Err(e);
    }
    Ok(l)
}

/// A run lease on a free port for each port in `needs`, onto `granted`.
fn lease_ports(s: &Start<'_>, needs: &[Resource], granted: &mut Vec<Lease>) -> Result<()> {
    for need in needs {
        if let Resource::Port { preferred } = need {
            let mut st = s.d.lock();
            let port = st
                .leases
                .pick(PORTS, *preferred, false)
                .ok_or_else(|| coded("unavailable", "no free port in 3000-3999"))?;
            let lid = st.leases.reserve();
            granted.push(st.leases.grant(Lease {
                id: lid,
                holder: s.holder.into(),
                agent: s.agent.clone(),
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

/// Records on process `s.id` what `granted` gave it (all but the carried `kept_id`, which it holds
/// already), with `waits_for` as its device when no lease has one: the process, its port, simulator
/// and device. Err once the process is gone (stopped, taken over or restarted while leasing) or
/// `got` failed.
fn settle(
    s: &Start<'_>,
    granted: &[Lease],
    kept_id: Option<u64>,
    waits_for: Option<Sim>,
    got: Result<()>,
) -> Result<Settled> {
    let (d, id, name) = (s.d, s.id, &s.t.name);
    let ids: Vec<u64> = granted.iter().map(|l| l.id).collect();
    let mut st = d.lock();
    let Some(p) = st.procs.iter_mut().find(|p| p.id == id) else {
        // Stopped, taken over or restarted while leasing: release what this run took, except a
        // carried lease a newer run of the same holder has carried on.
        let held: Vec<u64> = st.procs.iter().flat_map(|p| p.leases.clone()).collect();
        st.leases.remove(|l| ids.contains(&l.id) && !held.contains(&l.id), now_ms());
        drop(st);
        d.changed();
        return Err(got.err().unwrap_or_else(|| {
            coded("stopped", format!("{name} was stopped or restarted while starting"))
        }));
    };
    // Appends only what this run granted: the carried lease is already in `p.leases` unless a newer
    // run of the same holder carried it away meanwhile, and then it must stay away.
    p.leases.extend(ids.iter().filter(|granted_id| Some(**granted_id) != kept_id));
    let mine: Vec<&Lease> = granted.iter().filter(|l| p.leases.contains(&l.id)).collect();
    let (port, simulator) =
        (mine.iter().find_map(|l| l.port), mine.iter().find_map(|l| l.simulator.clone()));
    let device = mine.iter().find_map(|l| l.device.clone()).or(waits_for);
    (p.port, p.simulator, p.device) = (port, simulator.clone(), device.clone());
    if let Err(e) = got {
        // Ends like a failed build: the device stays with the ended process for the holder's next
        // run (A1).
        drop(st);
        finish(d, id, None);
        return Err(e);
    }
    let v = json!(p);
    drop(st);
    d.changed();
    Ok((v, port, simulator, device))
}

/// Starts a process for `t` with `run`'s params: `take`, `env`, `device`, `runtime`, and `args` and
/// `timeout_ms` for the run phase; with `build_only`, its build alone.
pub(super) async fn run_target(
    d: &D,
    t: Target,
    holder: &str,
    p: &Value,
    build_only: bool,
) -> Result<Value> {
    let env: HashMap<String, String> = serde_json::from_value(p["env"].clone()).unwrap_or_default();
    let args: Vec<String> = serde_json::from_value(p["args"].clone()).unwrap_or_default();
    let limit = run_limit(&t.kind, p["timeout_ms"].as_u64());
    let e = eco::get(&t.ecosystem);
    e.check_args(&t, &args)?;
    let only: Vec<String> = serde_json::from_value(p["only"].clone()).unwrap_or_default();
    let args = only_args(e, &t, &only, args)?;
    check_dest(&t, p)?;
    let scope = match (build_only, only.is_empty()) {
        (true, _) => Scope::BuildOnly,
        (false, true) => Scope::Full,
        (false, false) => Scope::SomeTests,
    };
    let needs = if build_only { vec![] } else { e.needs(&t) };
    // Before any lease is taken, so a kind that isn't installed fails without side effects.
    let dev = eco::caller_developer_dir(&t.dir, &env);
    // Stored only for a target that runs on a simulator; an exec's or task's `--sim` has the run's
    // flags alone.
    let choice = if needs.contains(&Resource::Simulator) {
        let (path, st) = (d.dir.join("sims.json"), t.clone());
        tokio::task::spawn_blocking(move || stored(&path, &st).1).await?
    } else {
        Value::Null
    };
    let (forward, offload, mut warn) = offload_plan(d, &t, holder, p, &choice, build_only)?;
    let now = now_ms();
    let id = format!("{}-{now}", t.name.replace('/', "_"));
    let agent = agent_name(holder).await;
    let start = Start {
        d,
        t: &t,
        holder,
        p,
        id: &id,
        agent,
        scope,
    };
    let mut base = base_proc(&start, now, forward).await;
    if let Some(rname) = offload {
        match start_offloaded(&start, &mut base, &rname).await? {
            Ok(offloaded) => return Ok(offloaded),
            Err(why) => warn = Some(why),
        }
    }
    let (kind, phone, head, template) = run_destination(&start, &needs, dev.clone()).await?;
    let slim = check_udid_and_slim(&start, kind.as_ref(), phone.as_ref(), &choice, &args).await?;
    let mut log = LogFile::open(&d.log_path(&id))?;
    if let Some(line) = warn {
        log.append(&Record {
            ts: now_ms(),
            source: Source::Build,
            level: Level::Warn,
            line,
        });
    }
    let claim = claim_run(&start, &base, kind.as_ref(), phone.as_ref(), slim.as_deref());
    let (kept, queued) = match claim {
        Ok(claimed) => claimed,
        Err(err) => {
            // Rejected before the process exists: its log would be an empty orphan.
            drop(std::fs::remove_file(d.log_path(&id)));
            return Err(err);
        }
    };
    d.changed();
    stop_where(d, |other| start.same(other) && other.id != id).await;

    let kept_id = kept.as_ref().map(|l| l.id);
    let mut granted: Vec<Lease> = kept.into_iter().collect();
    let got: Result<()> = async {
        if let (Some(k), true) = (kind, granted.is_empty()) {
            let spec = SimSpec {
                kind: k,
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
    tokio::spawn(lifecycle(
        Arc::clone(d),
        Launch {
            id,
            t,
            env,
            port,
            udid: simulator.map(|s| s.udid),
            device: device.map(|s| s.udid),
            head,
            queued,
            args,
            limit,
            log: Mutex::new(log),
        },
    ));
    Ok(started)
}

/// `wait`'s error once its deadline passed: what `id` is still doing, and what it waits for when
/// queued.
fn timeout_error(d: &D, id: &str, p: &Proc) -> anyhow::Error {
    let last = logs::tail(&d.log_path(id), 1, &Filter::default())
        .ok()
        .and_then(|(r, _)| r.into_iter().next());
    let last = last.map_or_else(
        || "—".to_owned(),
        |r| r.line.lines().next().unwrap_or_default().chars().take(160).collect(),
    );
    let state = json!(p.state);
    let elapsed = crate::tui::ago(now_ms().saturating_sub(p.since));
    let silent = now_ms().saturating_sub(p.output_at.unwrap_or(p.since));
    let still_quiet = if quiet(state.as_str().unwrap_or_default(), &p.kind, silent) {
        format!(", no output for {}", crate::tui::ago(silent))
    } else {
        String::new()
    };
    if let Some(r) = &p.remote {
        let on = r["name"].as_str().unwrap_or("remote");
        return coded(
            "timeout",
            format!(
                "{id} still {} on {on} ({elapsed} elapsed{still_quiet}, last: {last}); it keeps \
                 running: wait again",
                state.as_str().unwrap_or_default()
            ),
        );
    }
    if p.awaits_slot {
        let st = d.lock();
        let why = format!(
            "{} of {} build slots busy: {}",
            st.slots.running.len(),
            st.slots.cap,
            slot_holders(&st).join(", ")
        );
        drop(st);
        return coded(
            "timeout",
            format!(
                "{id} still queued for a build slot ({why}; {elapsed} elapsed); it keeps \
                 running: wait again"
            ),
        );
    }
    if let (St::Queued, Some(dev)) = (p.state, &p.device) {
        let behind = d
            .lock()
            .leases
            .device_lease(&dev.udid)
            .map_or_else(|| "—".to_owned(), |l| who(&l.holder, l.agent.as_deref()));
        return coded(
            "timeout",
            format!(
                "{id} still queued for {} behind {behind} ({elapsed} elapsed); it keeps running: \
                 wait again",
                dev.name
            ),
        );
    }
    coded(
        "timeout",
        format!(
            "{id} still {} ({elapsed} elapsed{still_quiet}, last: {last}); it keeps running: wait \
             again",
            state.as_str().unwrap_or_default()
        ),
    )
}

pub(super) async fn wait(d: &D, id: &str, until: &str, timeout: Option<u64>) -> Result<Value> {
    let deadline = timeout.map(|ms| Instant::now() + Duration::from_millis(ms));
    // ponytail: 100ms poll inside the daemon; drive it from the broadcast channel if latency
    // matters
    loop {
        let p = d.lock().procs.iter().find(|p| p.id == id).cloned();
        let p = p.ok_or_else(|| coded("stopped", format!("{id} was stopped")))?;
        let done = match until {
            "built" => p.stage >= Stage::Built,
            "running" => p.state == St::Running,
            "launched" => p.stage == Stage::Launched,
            "exited" => p.ended(),
            // Not `timed-out`: collie killed it, so it is no crash of its own.
            "crashed" => p.state == St::Crashed,
            "port-open" => p.state == St::Running && p.port.is_some_and(port_open),
            other => bail!(coded("bad_request", format!("unknown condition {other}"))),
        };
        if done {
            return Ok(json!(p));
        }
        if p.ended() {
            bail!(coded(
                "ended",
                format!(
                    "{id} is {} (code {}, signal {}), will never be {until}",
                    json!(p.state),
                    json!(p.code),
                    json!(p.signal)
                )
            ));
        }
        if until == "port-open" && p.port.is_none() {
            bail!(coded("no_port", format!("{id} holds no dibs on a port")));
        }
        if deadline.is_some_and(|dl| Instant::now() >= dl) {
            return Err(timeout_error(d, id, &p));
        }
        sleep(Duration::from_millis(100)).await;
    }
}

/// `exec`: runs `p["args"]` in `cwd` as an exec target, named `p["name"]` or after its first two
/// words.
pub(super) async fn run_exec(d: &D, cwd: &Path, holder: &str, p: &Value) -> Result<Value> {
    let args: Vec<String> = serde_json::from_value(p["args"].clone()).unwrap_or_default();
    if args.is_empty() {
        bail!(coded("bad_request", "exec needs a command: collie exec -- <cmd> [args…]"));
    }
    let name = p["name"]
        .as_str()
        .map_or_else(|| args.iter().take(2).cloned().collect::<Vec<_>>().join(" "), Into::into);
    let t = Target {
        name,
        ecosystem: "task".into(),
        dir: cwd.to_path_buf(),
        kind: "exec".into(),
        package: None,
        needs_port: false,
        port: None,
        cargo_target_dir: None,
        offload: None,
    };
    run_target(d, t, holder, p, false).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builds::Slots;
    use crate::daemon::Daemon;
    use crate::daemon::leases::Leases;
    use crate::daemon::testkit::*;
    use std::collections::HashSet;
    use tokio::sync::{broadcast, mpsc};

    #[test]
    fn restart_carries_the_simulator_and_release_retires_it() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut ls = Leases { retire: Some(tx), ..Default::default() };
        let port = ls.acquire(Ask { holder: "w1:p1", ..Default::default() }, false, 0).unwrap();
        let id = ls.reserve();
        let sim = Sim {
            udid: "U1".into(),
            name: format!("collie {id}"),
            device: "iPhone 18 Pro".into(),
            runtime: "iOS 27.0".into(),
            slim: None,
            platform: "ios".into(),
        };
        let s = ls.grant(Lease {
            id,
            holder: "w1:p1".into(),
            simulator: Some(sim),
            run: true,
            ..Default::default()
        });
        assert!(s.run, "marked at grant, with no window before it");
        let v = json!(s);
        assert_eq!(
            (&v["resource"], &v["simulator"]["name"], v.get("port")),
            (&json!("simulator"), &json!(format!("collie {id}")), None)
        );

        let p = my_app("APP-1", vec![port.id, s.id], &s, true);
        let mut st = State {
            procs: vec![p],
            leases: ls,
            stopping: false,
            writing: HashSet::new(),
            pruned_at: 0,
            slots: Slots::default(),
        };
        let mine = |h: &'static str| move |pr: &Proc| pr.target == "MyApp" && pr.holder == h;
        assert!(
            carry(&mut st, mine("w1:p2"), sim_fits(&kind("iPhone 18 Pro"), None)).is_none(),
            "another holder gets a fresh device"
        );
        assert!(
            carry(&mut st, mine("w1:p1"), sim_fits(&kind("iPhone 17 Pro"), None)).is_none(),
            "a changed kind gets a fresh device"
        );
        let carried =
            carry(&mut st, mine("w1:p1"), sim_fits(&kind("iPhone 18 Pro"), None)).unwrap();
        assert_eq!(carried.id, s.id);
        assert!(carried.expires_at > TTL_MS, "the restart gets a fresh TTL");
        assert_eq!(
            st.leases.held.iter().find(|l| l.id == s.id).unwrap().expires_at,
            carried.expires_at
        );
        // what stop_where releases for the restart
        let ids = st.procs[0].leases.clone();
        assert_eq!(
            st.leases
                .remove(|l| ids.contains(&l.id), 0)
                .iter()
                .map(|l| l.id)
                .collect::<Vec<_>>(),
            [port.id]
        );
        rx.try_recv().unwrap_err();
        st.leases.release(s.id, 0);
        assert_eq!(rx.try_recv().unwrap(), "U1");
    }

    #[test]
    fn a_test_run_carries_the_simulator_of_the_holders_ended_test_run() {
        let mut ls = Leases {
            retire: Some(mpsc::unbounded_channel().0),
            ..Default::default()
        };
        let mut lease = |udid: &str| {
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
        let (running, ended) = (lease("RUNNING"), lease("ENDED"));
        let test = |id: &str, name: &str, l: &Lease, state: St| {
            let mut p = my_app(id, vec![l.id], l, false);
            (p.target, p.t.name, p.t.kind, p.state) =
                (name.into(), name.into(), "test".into(), state);
            p
        };
        let procs = vec![
            test("F-1", "ListCoreTests", &running, St::Running),
            test("D-1", "SyncCoreTests", &ended, St::Exited),
        ];
        let t = procs[0].t.clone();
        let mut st = State {
            procs,
            leases: ls,
            stopping: false,
            writing: HashSet::new(),
            pruned_at: 0,
            slots: Slots::default(),
        };
        let k = kind("iPhone 18 Pro");
        let fits = || sim_fits(&k, None);
        let search = Target {
            name: "SearchCoreTests".into(),
            ..t.clone()
        };
        assert!(
            carry(&mut st, sim_source(&search, "w1:p2"), fits()).is_none(),
            "another holder's"
        );
        let app = Target {
            name: "MyApp".into(),
            kind: "app".into(),
            ..t
        };
        assert!(
            carry(&mut st, sim_source(&app, "w1:p1"), fits()).is_none(),
            "an app run doesn't take a test's device"
        );
        let elsewhere = Target { dir: "/other".into(), ..search.clone() };
        assert!(
            carry(&mut st, sim_source(&elsewhere, "w1:p1"), fits()).is_none(),
            "another worktree's"
        );
        let carried = carry(&mut st, sim_source(&search, "w1:p1"), fits()).unwrap();
        assert_eq!(
            carried.id, ended.id,
            "the ended SyncCoreTests run's, never the running ListCoreTests run's"
        );
        assert!(st.procs[1].leases.is_empty() && st.procs[0].leases == [running.id]);
    }

    #[test]
    fn a_queued_run_waits_its_turn_with_dibs_waiters_and_adopts_its_lease() {
        let mut ls = Leases::default();
        let held = ls
            .acquire(
                Ask {
                    holder: "w1:p1",
                    device: Some(phone()),
                    ..Default::default()
                },
                false,
                0,
            )
            .unwrap();
        let mut st = state(ls);
        let claim = |state: &mut State, holder: &str, queue: Option<&str>| {
            claim_device(
                state,
                |_| false,
                DeviceClaim {
                    holder,
                    agent: None,
                    take: false,
                    dev: &phone(),
                    name: "x",
                },
                queue,
            )
        };
        let (lease, rx_a) = claim(&mut st, "claude:a", Some("a-1")).unwrap();
        assert!(lease.is_none());
        let (_, mut rx_dibs) = st.leases.enqueue(
            Ask {
                holder: "w1:p3",
                device: Some(phone()),
                ..Default::default()
            },
            None,
            0,
        );
        let (_, rx_b) = claim(&mut st, "claude:b", Some("b-1")).unwrap();
        assert_eq!(
            st.leases.queue.iter().map(|w| w.process.as_deref()).collect::<Vec<_>>(),
            [Some("a-1"), None, Some("b-1")]
        );
        let e = claim(&mut st, "w1:p9", None).unwrap_err();
        assert_eq!(
            e.downcast_ref::<Coded>().unwrap().0,
            "busy",
            "without `queue` (the pane's runs)"
        );
        // FIFO across run and dibs waiters; the run's lease becomes its run lease.
        st.leases.release(held.id, 0);
        let got = rx_a.unwrap().try_recv().unwrap();
        assert!(!got.run);
        st.procs.push(my_app("a-1", vec![], &held, false));
        assert!(adopt(&mut st, "a-1", &got));
        assert!(
            st.leases.held.iter().any(|l| l.id == got.id && l.run)
                && st.procs[0].leases == [got.id]
        );
        st.leases.release(got.id, 0);
        let dibs = rx_dibs.try_recv().unwrap();
        st.leases.release(dibs.id, 0);
        // A process gone by the time its turn comes releases the lease.
        let late = rx_b.unwrap().try_recv().unwrap();
        assert!(!adopt(&mut st, "b-1", &late));
        assert!(st.leases.device_lease(&phone().udid).is_none());
    }

    #[tokio::test]
    async fn a_device_handed_to_a_run_still_building_goes_back_when_it_ends() {
        let mut ls = Leases::default();
        let held = ls
            .acquire(
                Ask {
                    holder: "w1:p1",
                    device: Some(phone()),
                    ..Default::default()
                },
                false,
                0,
            )
            .unwrap();
        let mut st = state(ls);
        let mut rxs = vec![];
        for id in ["a-1", "b-1"] {
            rxs.push(
                claim_device(
                    &mut st,
                    |_| false,
                    DeviceClaim {
                        holder: "claude:a",
                        agent: None,
                        take: false,
                        dev: &phone(),
                        name: "x",
                    },
                    Some(id),
                )
                .unwrap()
                .1,
            );
            let mut p = my_app(id, vec![], &held, false);
            p.state = St::Building;
            st.procs.push(p);
        }
        // Released during a-1's build: handed to it, though it doesn't take it (`adopt`) until its
        // run phase.
        st.leases.release(held.id, 0);
        assert_eq!(
            st.leases.device_lease(&phone().udid).and_then(|l| l.process.clone()).as_deref(),
            Some("a-1")
        );
        let d: D = Arc::new(Daemon {
            st: Mutex::new(st),
            tx: broadcast::channel(16).0,
            dir: scratch(),
            logs: scratch(),
            built: 0,
            wake: tokio::sync::Notify::default(),
        });
        finish(&d, "a-1", None); // its build failed
        assert_eq!(
            d.lock()
                .leases
                .device_lease(&phone().udid)
                .and_then(|l| l.process.clone())
                .as_deref(),
            Some("b-1"),
            "back, to the next in line"
        );
        stop_where(&d, |p| p.id == "b-1").await; // stopped mid-build
        assert!(d.lock().leases.device_lease(&phone().udid).is_none());
        // A lease gone by the run phase (its TTL ran out) fails the run instead of using the device
        // anyway.
        let mut locked = d.lock();
        locked.procs.push(my_app("c-1", vec![], &held, false));
        assert!(!adopt(&mut locked, "c-1", &held));
        drop(locked);
        drop(rxs);
    }

    #[tokio::test]
    async fn a_queued_run_that_ends_or_is_stopped_leaves_the_queue() {
        let mut ls = Leases::default();
        let held = ls
            .acquire(
                Ask {
                    holder: "w1:p1",
                    device: Some(phone()),
                    ..Default::default()
                },
                false,
                0,
            )
            .unwrap();
        let mut st = state(ls);
        let mut rxs = vec![];
        for id in ["a-1", "b-1"] {
            rxs.push(
                claim_device(
                    &mut st,
                    |_| false,
                    DeviceClaim {
                        holder: "claude:a",
                        agent: None,
                        take: false,
                        dev: &phone(),
                        name: "x",
                    },
                    Some(id),
                )
                .unwrap()
                .1,
            );
            let mut p = my_app(id, vec![], &held, false);
            p.state = St::Queued;
            st.procs.push(p);
        }
        let d: D = Arc::new(Daemon {
            st: Mutex::new(st),
            tx: broadcast::channel(16).0,
            dir: scratch(),
            logs: scratch(),
            built: 0,
            wake: tokio::sync::Notify::default(),
        });
        finish(&d, "a-1", None); // its build failed
        stop_where(&d, |p| p.id == "b-1").await;
        assert!(d.lock().leases.queue.is_empty());
        d.lock().leases.release(held.id, 0);
        assert!(d.lock().leases.device_lease(&phone().udid).is_none(), "no ghost process got it");
        drop(rxs);
    }

    #[test]
    fn udid_fills_the_destination_args_and_needs_a_lease() {
        let s = |v: &[&str]| v.iter().map(ToString::to_string).collect::<Vec<_>>();
        let args = s(&["test", "-destination", "id={udid}", "{udid}"]);
        assert_eq!(
            with_udid(args.clone(), Some("U1")).unwrap(),
            s(&["test", "-destination", "id=U1", "U1"])
        );
        assert_eq!(
            with_udid(args, None).unwrap_err().downcast_ref::<Coded>().unwrap().0,
            "bad_request"
        );
        assert_eq!(with_udid(s(&["true"]), None).unwrap(), s(&["true"]));
    }

    #[test]
    fn a_destination_is_for_commands_one_at_a_time() {
        let t = |ecosystem: &str, kind: &str| Target {
            name: "t".into(),
            ecosystem: ecosystem.into(),
            dir: "/w".into(),
            kind: kind.into(),
            package: None,
            needs_port: false,
            port: None,
            cargo_target_dir: None,
            offload: None,
        };
        let code = |target: &Target, p: Value| {
            check_dest(target, &p)
                .err()
                .map(|e| e.downcast_ref::<Coded>().unwrap().0.clone())
        };
        assert_eq!(
            code(&t("cargo", "test"), json!({"simulator": true})),
            Some("bad_request".into())
        );
        assert_eq!(
            code(&t("task", "exec"), json!({"simulator": true, "physical": "Test iPhone"})),
            Some("bad_request".into())
        );
        assert_eq!(
            code(&t("task", "exec"), json!({"device": "iPhone 18 Pro"})),
            Some("bad_request".into())
        );
        assert_eq!(
            code(&t("task", "exec"), json!({"simulator": true, "device": "iPhone 18 Pro"})),
            None
        );
        assert_eq!(code(&t("task", "task"), json!({"physical": "Test iPhone"})), None);
        assert_eq!(
            code(&t("xcode", "app"), json!({"device": "iPhone 18 Pro"})),
            None,
            "an Xcode target's own --device"
        );
    }

    #[test]
    fn restart_carries_the_device_and_another_holder_is_busy() {
        let mut ls = Leases::default();
        let id = ls.reserve();
        let l = ls.grant(Lease {
            id,
            holder: "w1:p1".into(),
            device: Some(phone()),
            run: true,
            ..Default::default()
        });
        let mut st = State {
            procs: vec![my_app("APP-1", vec![l.id], &l, true)],
            leases: ls,
            stopping: false,
            writing: HashSet::new(),
            pruned_at: 0,
            slots: Slots::default(),
        };
        let same = |p: &Proc| p.target == "MyApp";
        let code = |r: Result<Lease>| r.unwrap_err().downcast_ref::<Coded>().unwrap().0.clone();
        assert_eq!(
            code(lease_device(
                &mut st,
                same,
                DeviceClaim {
                    holder: "w1:p2",
                    agent: None,
                    take: false,
                    dev: &phone(),
                    name: "MyApp"
                }
            )),
            "busy"
        );
        assert_eq!(st.procs[0].leases, [l.id], "a refused run takes nothing");
        let carried = lease_device(
            &mut st,
            same,
            DeviceClaim {
                holder: "w1:p1",
                agent: None,
                take: false,
                dev: &phone(),
                name: "MyApp",
            },
        )
        .unwrap();
        assert_eq!(carried.id, l.id);
        assert!(carried.expires_at > TTL_MS, "the restart gets a fresh TTL");
        assert!(st.procs[0].leases.is_empty(), "stopping the old process leaves it alone");
        // A take-over: the device moves to the new holder with the target, under the same lease.
        st.procs[0].leases = vec![l.id];
        let taken = lease_device(
            &mut st,
            same,
            DeviceClaim {
                holder: "w1:p2",
                agent: Some("codex".into()),
                take: true,
                dev: &phone(),
                name: "MyApp",
            },
        )
        .unwrap();
        assert_eq!(
            (taken.id, taken.holder.as_str(), taken.agent.as_deref()),
            (l.id, "w1:p2", Some("codex"))
        );
        assert_eq!(st.leases.held[0].holder, "w1:p2");
        assert_eq!(st.procs[0].leases, Vec::<u64>::new());
    }

    #[test]
    fn run_adopts_the_holders_free_standing_device_lease() {
        let mut ls = Leases::default();
        let held = ls
            .acquire(
                Ask {
                    holder: "w1:p1",
                    device: Some(phone()),
                    ..Default::default()
                },
                false,
                0,
            )
            .unwrap();
        assert!(!held.run);
        let mut st = State {
            procs: vec![],
            leases: ls,
            stopping: false,
            writing: HashSet::new(),
            pruned_at: 0,
            slots: Slots::default(),
        };
        let same = |p: &Proc| p.target == "MyApp";
        let code = |r: Result<Lease>| r.unwrap_err().downcast_ref::<Coded>().unwrap().0.clone();
        assert_eq!(
            code(lease_device(
                &mut st,
                same,
                DeviceClaim {
                    holder: "w1:p2",
                    agent: None,
                    take: true,
                    dev: &phone(),
                    name: "MyApp"
                }
            )),
            "busy",
            "take doesn't take a free-standing lease"
        );
        let adopted = lease_device(
            &mut st,
            same,
            DeviceClaim {
                holder: "w1:p1",
                agent: None,
                take: false,
                dev: &phone(),
                name: "MyApp",
            },
        )
        .unwrap();
        assert_eq!(adopted.id, held.id);
        assert!(adopted.run && adopted.expires_at > TTL_MS, "now the process's, renewed");
        assert_eq!(st.leases.held.len(), 1);
        st.leases.release(held.id, 0);
        let fresh = lease_device(
            &mut st,
            same,
            DeviceClaim {
                holder: "w1:p2",
                agent: None,
                take: false,
                dev: &phone(),
                name: "MyApp",
            },
        )
        .unwrap();
        assert_eq!((fresh.holder.as_str(), fresh.run), ("w1:p2", true));
    }

    #[tokio::test]
    async fn wait_until_built_or_launched_goes_by_the_stage() {
        let d: D = Arc::new(Daemon {
            st: Mutex::new(state(Leases::default())),
            tx: broadcast::channel(16).0,
            dir: scratch(),
            logs: scratch(),
            built: 0,
            wake: tokio::sync::Notify::default(),
        });
        for (id, stage) in [
            ("u", Stage::Unbuilt),
            ("b", Stage::Built),
            ("l", Stage::Launched),
        ] {
            let mut p = my_app(id, vec![], &Lease::default(), false);
            p.stage = stage;
            d.lock().procs.push(p);
        }
        let mut reached = vec![];
        for until in ["built", "launched"] {
            for id in ["u", "b", "l"] {
                reached.push(wait(&d, id, until, Some(0)).await.is_ok());
            }
        }
        assert_eq!(reached, [false, true, true, false, false, true]);
    }
}

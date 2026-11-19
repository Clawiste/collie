use super::exec::finish;
use super::herdr::agent_name;
use super::leases::Lease;
use super::leases::PORTS;
use super::lifecycle::{Launch, lifecycle, run_limit};
use super::prepare::prepare_up_front;
use super::remote::{offload_plan, start_remote};
use super::remote_mirror::mirror;
use super::results::only_args;
use super::run_leases::{Claimed, DeviceClaim, carry, claim_device, sim_fits, sim_source};
use super::sim_devices::{SimSpec, new_sim};
use super::sims::{check_slim, destination, slim_for, stored};
use super::stop::stop_where;
use super::{D, Proc, Scope, St, Stage, State, coded, detect, git, now_ms, who, worktree};
use crate::eco::{self, Level, Platform, Resource, Sim, SimKind, Source, Target};
use crate::logs::{LogFile, Record};
use anyhow::{Result, bail, ensure};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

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

/// A run of `t` that `run_target` starts as process `id`, for `holder` with `run`'s params `p`.
struct Start<'run> {
    d: &'run D,
    t: &'run Target,
    holder: &'run str,
    p: &'run Value,
    id: &'run str,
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
        eco::get(&self.t.ecosystem)?.platform().ok_or_else(|| {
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
    drop(stop_where(d, |other| s.same(other) && other.id != id).await);
    let why = if p["offload"] == "always" {
        "--remote"
    } else {
        "local build slots full"
    };
    _ = log.append(&Record {
        ts: now_ms(),
        source: Source::Build,
        level: Level::Info,
        line: format!("collie: runs on {rname} ({why})"),
    });
    match start_remote(d, id).await {
        Ok(rid) => {
            let v = d.lock().procs.iter().find(|pr| pr.id == id).map(|pr| json!(pr));
            drop(tokio::spawn(mirror(Arc::clone(d), id.to_owned(), Some(rid), Mutex::new(log))));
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
        drop(with_udid(args.to_vec(), None)?);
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
        _ = log.append(&Record {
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
            crate::tui::ago(now_ms().saturating_sub(started))
        );
        _ = log.append(&Record {
            ts: now_ms(),
            source: Source::Build,
            level: Level::Info,
            line,
        });
    }
    if let Err(e) = slimmed {
        _ = log.append(&Record {
            ts: now_ms(),
            source: Source::Build,
            level: Level::Error,
            line: format!("collie: {e:#}"),
        });
        // Possibly half slimmed: retired now, never carried as stock.
        drop(d.lock().leases.release(l.id, now_ms()));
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
        drop(st.leases.remove(|l| ids.contains(&l.id) && !held.contains(&l.id), now_ms()));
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
    let e = eco::get(&t.ecosystem)?;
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
        _ = log.append(&Record {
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
    drop(stop_where(d, |other| start.same(other) && other.id != id).await);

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
    drop(tokio::spawn(lifecycle(
        Arc::clone(d),
        e,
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
    )));
    Ok(started)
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
    use crate::daemon::Coded;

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
}

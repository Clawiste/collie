//! A project cockpit for a human and their coding agents: the daemon that shares processes, logs,
//! tests and dibs on ports, simulators and devices, its CLI, and the pane.

mod builds;
mod daemon;
mod eco;
mod logs;
mod tui;

use anyhow::{Context as _, Result, bail};
use clap::{Parser, Subcommand};
use daemon::{Coded, coded};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[derive(Parser)]
#[command(
    name = "collie",
    version,
    about = "Run, watch and stop project processes shared by a human and coding agents"
)]
struct Cli {
    /// Machine-readable output; streams are NDJSON
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Start the daemon if it is not running (idempotent)
    Daemon {
        #[arg(long)]
        foreground: bool,
        #[command(subcommand)]
        action: Option<DaemonCmd>,
    },
    /// Targets in the current directory's repo, with ecosystem and declared needs
    Targets,
    /// Call dibs on what the target needs, build it (if it has a build step) and launch it
    Run {
        target: String,
        /// Take the target over from another holder, stopping their process
        #[arg(long)]
        take: bool,
        /// Simulator device type (id or name) for this run only; the stored choice is unchanged
        #[arg(long)]
        device: Option<String>,
        /// Simulator runtime (id, name or version, e.g. 26.5) for this run only
        #[arg(long)]
        runtime: Option<String>,
        /// Kill limit, milliseconds: STOPS the process (state `timed-out`) if its run phase (not
        /// the build) runs longer; 0 = none. Default: none, 30 min for test targets. Unlike `wait
        /// --timeout`, which only stops waiting
        #[arg(long)]
        timeout: Option<u64>,
        /// Run only this test or group (an id from `collie tests`; a group's ends in `::` or `/`);
        /// repeatable. Cargo and Xcode test targets only
        #[arg(long)]
        only: Vec<String>,
        /// Tasks only: lease a fresh simulator (booted) for this run; its UDID replaces `{udid}` in
        /// the args and is `$COLLIE_UDID`
        #[arg(long, conflicts_with = "physical")]
        sim: bool,
        /// Tasks only: lease this physical device (UDID or name), as --sim does a simulator
        #[arg(long)]
        physical: Option<String>,
        /// Fail with `busy` instead of queueing while someone else holds the physical device
        #[arg(long)]
        no_queue: bool,
        /// Slim this run's simulator with simslim (a new one takes about a minute more): `--slim`
        /// everything, `--slim=icloud,web` all but those categories; over the target's stored
        /// setting (`sims set --slim`)
        #[arg(
            long,
            num_args = 0..=1,
            require_equals = true,
            default_missing_value = "on",
            conflicts_with = "stock"
        )]
        slim: Option<String>,
        /// This run on a stock simulator, over the target's stored setting
        #[arg(long)]
        stock: bool,
        /// Run here even when the build slots are full and the `[remote]` Mac is free
        #[arg(long, conflicts_with = "remote")]
        local: bool,
        /// Run on the `[remote]` Mac even when a slot here is free; fails when it can't
        #[arg(long)]
        remote: bool,
        /// Only build it, for no device (an Xcode scheme for the generic simulator, so no signing):
        /// no dibs, no run phase; ends `exited` once built, `crashed` when it has no build step
        #[arg(
            long,
            conflicts_with_all = [
                "device", "runtime", "sim", "physical", "slim", "stock", "only", "timeout",
                "no_queue", "args"
            ]
        )]
        build_only: bool,
        /// Wait until it serves its port, launches its app, or (tests, builds, tasks) ends, for at
        /// most MS (default 540000) from the start, then print a verdict. Exits 0 when ok, ready or
        /// launched, 1 when not, 124 when it still runs
        #[arg(long, value_name = "MS", num_args = 0..=1, require_equals = true,
            default_missing_value = "540000")]
        wait: Option<u64>,
        /// Appended to the run phase's command (not the build's); refused for iOS apps
        #[arg(last = true)]
        args: Vec<String>,
    },
    /// Run a one-off command in this directory with your env, as a process like any target's
    Exec {
        /// Process name for stop, wait and logs (default: the command's first two words)
        #[arg(long)]
        name: Option<String>,
        /// Take the name over from another holder, stopping their process
        #[arg(long)]
        take: bool,
        /// Kill limit, milliseconds: STOPS the command (state `timed-out`) if it runs longer;
        /// default none. Unlike `wait --timeout`, which only stops waiting
        #[arg(long)]
        timeout: Option<u64>,
        /// Lease a fresh simulator (booted) for the command; its UDID replaces `{udid}` in it and
        /// is `$COLLIE_UDID`. A rerun of the same --name gets the same simulator back until `collie
        /// stop <name>`
        #[arg(long, conflicts_with = "physical")]
        sim: bool,
        /// Simulator device type for --sim (id or name)
        #[arg(long)]
        device: Option<String>,
        /// Simulator runtime for --sim (id, name or version, e.g. 27.0)
        #[arg(long)]
        runtime: Option<String>,
        /// Lease this physical device (UDID or name) for the command, as --sim does a simulator
        #[arg(long)]
        physical: Option<String>,
        /// Fail with `busy` instead of queueing while someone else holds the physical device
        #[arg(long)]
        no_queue: bool,
        /// Slim --sim's simulator with simslim (about a minute more): `--slim` everything,
        /// `--slim=icloud,web` all but those categories
        #[arg(
            long,
            num_args = 0..=1,
            require_equals = true,
            default_missing_value = "on",
            conflicts_with = "stock"
        )]
        slim: Option<String>,
        /// --sim's simulator stock (the default for exec)
        #[arg(long)]
        stock: bool,
        /// Run here even when the build slots are full and the `[remote]` Mac is free
        #[arg(long, conflicts_with = "remote")]
        local: bool,
        /// Run on the `[remote]` Mac even when a slot here is free, whatever the name; fails when
        /// it can't
        #[arg(long)]
        remote: bool,
        /// Wait until it ends, for at most MS (default 540000) from the start, then print a
        /// verdict. Exits 0 when it succeeded, 1 when not, 124 when it still runs
        #[arg(long, value_name = "MS", num_args = 0..=1, require_equals = true,
            default_missing_value = "540000")]
        wait: Option<u64>,
        #[arg(last = true, required = true)]
        cmd: Vec<String>,
    },
    /// Installed iOS runtimes and the device types each supports, and physical iOS devices
    Sims {
        #[command(subcommand)]
        cmd: Option<SimsCmd>,
    },
    #[command(about = "Stop each <target>, or every process held by this caller")]
    Stop { targets: Vec<String> },
    /// This worktree's processes, your dibs and the build slots (`--json`: everything)
    Status {
        /// Every worktree's processes, and every holder's dibs
        #[arg(long)]
        all: bool,
    },
    #[command(
        about = "Log records of a target's latest process, else of its last ended run here (or of \
                 --run, or of a run id as target); without --since, the last 200"
    )]
    Logs {
        /// Only records after this cursor (from --mark or a previous call; ends with a new
        /// cursor), or of the last `30s`, `10m`, `2h`, `1d`
        #[arg(long)]
        since: Option<String>,
        /// An earlier run's id, from `collie history`, instead of the latest
        #[arg(long, conflicts_with = "follow")]
        run: Option<String>,
        #[arg(long)]
        follow: bool,
        /// Minimum level
        #[arg(long, value_parser = ["error", "warn", "info", "debug"])]
        level: Option<String>,
        #[arg(long, value_parser = ["build", "stdout", "stderr"])]
        source: Option<String>,
        /// Print a cursor for --since and nothing else
        #[arg(long)]
        mark: bool,
        /// Every record of the run, not just the last 200
        #[arg(long, conflicts_with_all = ["since", "follow", "mark"])]
        all: bool,
        /// Only records this regex matches anywhere in (Rust syntax, case-sensitive; `(?i)`
        /// ignores case), searching the whole run
        #[arg(long, value_name = "RE")]
        grep: Option<String>,
        /// The last N records that pass the filters, not 200
        #[arg(long, value_name = "N", conflicts_with_all = ["all", "mark"])]
        tail: Option<u64>,
        target: Option<String>,
    },
    #[command(
        about = "Ended runs, newest first, of this worktree (every worktree with --all), of \
                 <target> when given. Their logs are kept for 7 days, but a target's newest run \
                 in a dir that still exists stays: read one with `logs --run <id>`"
    )]
    History {
        target: Option<String>,
        #[arg(long)]
        all: bool,
        #[arg(long, default_value_t = 20)]
        limit: u64,
    },
    /// This worktree's problems: build warnings, errors and lint from its targets' runs, and
    /// TODO/FIXME/HACK comments. Display only: the exit code never depends on them
    Problems {
        /// Only those this branch added (on lines added since it left the default branch)
        #[arg(long)]
        new: bool,
        /// Scan the TODOs again
        #[arg(long)]
        rescan: bool,
    },
    #[command(
        about = "Per-test results of <target>'s ended test runs (the target in the dir nearest \
                 above cwd), each test's newest; or of one run (--run). Cargo and Xcode test \
                 targets only"
    )]
    Tests {
        target: Option<String>,
        /// A run's id (from `history`)
        #[arg(long)]
        run: Option<String>,
    },
    /// Block until each target's latest process, one after another, reaches a state
    Wait {
        /// `exited`: any end (exited, crashed, timed-out, stopped); `crashed`: a nonzero exit or
        /// signal, not `timed-out` or `stopped`
        #[arg(
            long,
            default_value = "exited",
            value_parser = ["built", "running", "launched", "exited", "crashed", "port-open"]
        )]
        until: String,
        /// Give up waiting after this many milliseconds for them all (code `timeout`); the process
        /// keeps running. Never kills it
        #[arg(long)]
        timeout: Option<u64>,
        targets: Vec<String>,
    },
    /// Call dibs on a port, simulator or device
    #[command(name = "dibs")]
    Lease {
        #[command(subcommand)]
        cmd: LeaseCmd,
    },
    /// The pane UI
    Tui,
    /// Print instructions for coding agents (Markdown)
    Skill,
}

#[derive(Subcommand)]
enum DaemonCmd {
    /// Stop the daemon and every process it runs
    Stop,
}

#[derive(Subcommand)]
enum SimsCmd {
    #[command(
        about = "Store the simulator kind or physical device <target> runs on, for every worktree \
                 of this repo"
    )]
    Set {
        target: String,
        /// Device type, id or name
        #[arg(long)]
        device: Option<String>,
        /// Runtime, id, name or version
        #[arg(long)]
        runtime: Option<String>,
        /// Back to the default (newest runtime, its first iPhone, headless)
        #[arg(long)]
        reset: bool,
        /// Open the device in `DeviceHub` when it runs (default off: headless)
        #[arg(long, value_parser = ["on", "off"])]
        head: Option<String>,
        /// Run on this physical device (UDID or name) instead; --device or --runtime switches back
        /// to the simulator
        #[arg(long)]
        physical: Option<String>,
        /// Slim its simulators with simslim by default: `on`, `off` (stock, the default), or the
        /// categories to keep (`icloud,web,store`; see `simslim profiles`)
        #[arg(long)]
        slim: Option<String>,
    },
    #[command(
        about = "Save your simulator of <target> (stopping its process) as the template every new \
                 simulator of the same kind for <target> is cloned from, in every worktree of this \
                 repo; replaces an older one"
    )]
    Template {
        target: String,
        /// Delete the template instead
        #[arg(long)]
        rm: bool,
    },
}

#[derive(Subcommand)]
enum LeaseCmd {
    /// A port, a fresh simulator device (deleted on release), a physical device, a throwaway
    /// database container (postgres, redis; deleted on release) whose `service.url` the result
    /// gives, or a build slot for a process collie doesn't run (a CI job; agents never need one)
    Acquire {
        #[arg(value_parser = ["port", "simulator", "device", "postgres", "redis", "build"])]
        resource: String,
        /// For `build` (required): the process holding the slot; its tree counts toward the limits,
        /// and its exit releases the dibs
        #[arg(long)]
        pid: Option<u32>,
        /// For `build`: queue ahead of every build without a priority
        #[arg(long, value_parser = ["ci"])]
        priority: Option<String>,
        /// For `build`: how the dibs show in status and the pane
        #[arg(long)]
        name: Option<String>,
        /// Docker image for postgres or redis (default postgres:17, redis:7)
        #[arg(long)]
        image: Option<String>,
        #[arg(long)]
        preferred: Option<u16>,
        /// Queue until the resource (with --preferred: exactly that port) is free
        #[arg(long)]
        wait: bool,
        /// Milliseconds to wait: for --wait, for the grant; for postgres/redis, for a pull and then
        /// readiness (default 120000)
        #[arg(long)]
        timeout: Option<u64>,
        /// Simulator device type, id or name; for `device`, the physical device's UDID or name
        #[arg(long)]
        device: Option<String>,
        /// Simulator runtime, id, name or version
        #[arg(long)]
        runtime: Option<String>,
    },
    Release {
        #[arg(required_unless_present = "pid")]
        id: Option<u64>,
        /// The build dibs this process holds, instead of an id
        #[arg(long, conflicts_with = "id")]
        pid: Option<u32>,
    },
    /// Extend its TTL (2h) from now
    Renew {
        id: u64,
    },
    List,
}

// From libc, which std has no stable wrapper for.
unsafe extern "C" {
    fn signal(sig: i32, handler: usize) -> usize;
    #[cfg(target_os = "macos")]
    fn setsockopt(fd: i32, level: i32, name: i32, value: *const i32, len: u32) -> i32;
}

/// `run`/`exec --wait`'s exit code when the process still runs at the deadline.
const STILL_RUNNING_EXIT: i32 = 124;

/// How many holders `stale-warned.json` keeps, the latest.
const STALE_WARNED_HOLDERS: usize = 50;

fn main() {
    let cli = Cli::parse();
    // Rust ignores SIGPIPE, so a print to a closed pipe (`collie logs | head -1`) would panic; by
    // default it ends the process quietly, as the shell expects. Not the daemon's: a write to a
    // client that has gone must stay an error. Nor the pane's, which shows a daemon gone as one.
    if !matches!(cli.cmd, Cmd::Daemon { .. } | Cmd::Tui) {
        const SIGPIPE: i32 = 13;
        const SIG_DFL: usize = 0;
        // SAFETY: a plain syscall restoring a default disposition, before any thread starts.
        unsafe {
            signal(SIGPIPE, SIG_DFL);
        }
    }
    let res = run(&cli);
    if let Err(e) = &res {
        let code = e.downcast_ref::<Coded>().map_or("error", |c| &c.0);
        if cli.json {
            eprintln!("{}", json!({"error": {"code": code, "message": format!("{e:#}")}}));
        } else {
            eprintln!("error: {e:#}");
        }
    }
    // After the result, so `--json` stderr still starts with the error object; the pane shows it
    // itself.
    let stale = STALE.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
    if let Some((w, built)) = stale.filter(|_| !matches!(cli.cmd, Cmd::Tui)) {
        let path = daemon::state_dir().join("stale-warned.json");
        let mut holders = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .filter(|seen| seen["built"] == built)
            .and_then(|mut seen| seen["holders"].as_array_mut().map(std::mem::take))
            .unwrap_or_default();
        let me = holder();
        if !holders.iter().any(|h| h == me.as_str()) {
            holders.push(me.into());
            let keep = holders.len().saturating_sub(STALE_WARNED_HOLDERS);
            let seen = json!({"built": built, "holders": holders.split_off(keep)});
            let tmp = path.with_extension(format!("json.{}", std::process::id()));
            if std::fs::write(&tmp, seen.to_string())
                .and_then(|()| std::fs::rename(&tmp, &path))
                .is_err()
            {
                drop(std::fs::remove_file(&tmp));
            }
            if cli.json {
                eprintln!("{}", json!({"warning": w}));
            } else {
                eprintln!("warning: {w}");
            }
        }
    }
    let waits = matches!(cli.cmd, Cmd::Run { wait: Some(_), .. } | Cmd::Exec { wait: Some(_), .. });
    let code = match &res {
        Ok(code) => *code,
        Err(e) if waits && e.downcast_ref::<Coded>().is_some_and(|c| c.0 == "timeout") => {
            STILL_RUNNING_EXIT
        }
        Err(_) => 1,
    };
    if code != 0 {
        std::process::exit(code);
    }
}

/// The command's exit code, when it has no error.
fn run(cli: &Cli) -> Result<i32> {
    let started = Instant::now();
    let out = |v: Value| print(cli.json, &v);
    match &cli.cmd {
        Cmd::Daemon { action: Some(DaemonCmd::Stop), .. } => {
            // A `cwd` spares `send_with` reading the current dir (unused by `daemon.stop`), which
            // fails in a deleted one and would pass for "not running".
            match request_with("daemon.stop", json!({"cwd": "/"}), false) {
                Ok(stopped) => {
                    daemon::wait_gone();
                    out(stopped);
                }
                Err(e) if e.is::<std::io::Error>() => out(json!({"stopped": [], "running": false})),
                Err(e) => return Err(e),
            }
        }
        Cmd::Daemon { foreground, .. } => {
            daemon::start(*foreground)?;
            if !foreground {
                out(json!({"running": true, "socket": daemon::socket_path()}));
            }
        }
        Cmd::Targets => out(request("targets", json!({}))?),
        Cmd::Run { .. } | Cmd::Exec { .. } => return cmd_start(cli.json, &cli.cmd, started),
        Cmd::Sims { cmd } => cmd_sims(cli.json, cmd.as_ref())?,
        Cmd::Stop { targets } => {
            let (mut stopped, mut failed) = (vec![], vec![]);
            for t in targets.iter().map(Some).chain(targets.is_empty().then_some(None)) {
                match request("stop", json!({"target": t})) {
                    Ok(v) => stopped.extend(v["stopped"].as_array().cloned().unwrap_or_default()),
                    Err(e) => failed.push(e),
                }
            }
            if failed.is_empty() || !stopped.is_empty() {
                out(json!({"stopped": stopped}));
            }
            if failed.len() > 1 {
                let code = failed[0].downcast_ref::<Coded>().map_or("error", |c| &c.0).to_owned();
                let all: Vec<_> = failed.iter().map(|e| format!("{e:#}")).collect();
                bail!(coded(&code, all.join("; ")));
            }
            if let Some(e) = failed.pop() {
                return Err(e);
            }
        }
        Cmd::Status { all } => cmd_status(cli.json, *all)?,
        Cmd::History { target, all, limit } => {
            cmd_history(cli.json, json!({"target": target, "here": !all, "limit": limit}), *all)?;
        }
        Cmd::Problems { new, rescan } => {
            cmd_problems(cli.json, json!({"new": new, "rescan": rescan}))?;
        }
        Cmd::Tests { target, run } => {
            cmd_tests(cli.json, json!({"target": target, "process": run}))?;
        }
        Cmd::Logs {
            since,
            run,
            follow,
            level,
            source,
            mark,
            all,
            grep,
            tail,
            target,
        } => {
            let p = json!({"since": since, "process": run, "follow": follow, "level": level,
                "source": source, "mark": mark, "all": all, "grep": grep, "tail": tail,
                "target": target});
            cmd_logs(cli.json, p, *follow, *mark)?;
        }
        Cmd::Wait { until, timeout, targets } => {
            let deadline = timeout.map(|ms| started + Duration::from_millis(ms));
            for t in targets.iter().map(Some).chain(targets.is_empty().then_some(None)) {
                let left = deadline.map(|dl| {
                    let left = dl.saturating_duration_since(Instant::now()).as_millis();
                    u64::try_from(left).unwrap_or(u64::MAX)
                });
                cmd_wait(cli.json, json!({"until": until, "timeout_ms": left, "target": t}))?;
            }
        }
        Cmd::Lease { cmd } => out(cmd_lease(cmd)?),
        Cmd::Tui => tui::run()?,
        Cmd::Skill => print!("{}", include_str!("skill.md")),
    }
    Ok(0)
}

/// `collie run` and `collie exec`, the CLI started at `started`: prints the process, or with
/// `--wait` its verdict (`cmd_verdict`); gives the exit code.
fn cmd_start(json: bool, cmd: &Cmd, started: Instant) -> Result<i32> {
    let env: HashMap<_, _> = std::env::vars().collect();
    let (method, p, wait) = match cmd {
        Cmd::Run {
            target,
            take,
            device,
            runtime,
            timeout,
            only,
            sim,
            physical,
            no_queue,
            slim,
            stock,
            local,
            remote,
            build_only,
            wait,
            args,
        } => {
            let p = json!({"target": target, "take": take, "env": env, "device": device,
                "runtime": runtime, "args": args, "timeout_ms": timeout, "only": only,
                "simulator": sim, "physical": physical, "queue": !no_queue,
                "slim": slim_param(slim.as_deref(), *stock),
                "offload": offload_param(*local, *remote)});
            (if *build_only { "build" } else { "run" }, p, wait)
        }
        Cmd::Exec {
            name,
            take,
            timeout,
            sim,
            device,
            runtime,
            physical,
            no_queue,
            slim,
            stock,
            local,
            remote,
            wait,
            cmd,
        } => {
            let p = json!({"name": name, "take": take, "env": env, "args": cmd,
                "timeout_ms": timeout, "simulator": sim, "device": device, "runtime": runtime,
                "physical": physical, "queue": !no_queue,
                "slim": slim_param(slim.as_deref(), *stock),
                "offload": offload_param(*local, *remote)});
            ("exec", p, wait)
        }
        _ => bail!("not a command that starts a process"),
    };
    let v = request(method, p)?;
    wait.map_or_else(
        || {
            print(json, &v);
            Ok(0)
        },
        |ms| cmd_verdict(json, &v, started + Duration::from_millis(ms)),
    )
}

/// `collie sims`: stores a target's simulator or template, or lists runtimes, devices and
/// templates.
fn cmd_sims(json: bool, cmd: Option<&SimsCmd>) -> Result<()> {
    let out = |v: Value| print(json, &v);
    match cmd {
        Some(SimsCmd::Set {
            target,
            device,
            runtime,
            reset,
            head,
            physical,
            slim,
        }) => {
            let head = head.as_ref().map(|h| h == "on");
            let p = json!({"target": target, "device": device, "runtime": runtime, "reset": reset,
                "head": head, "physical": physical, "slim": slim});
            out(request("sim.set", p)?);
        }
        Some(SimsCmd::Template { target, rm }) => {
            // The env picks the Xcode (DEVELOPER_DIR) the clone uses, as for `run`.
            let env: HashMap<_, _> = std::env::vars().collect();
            out(request("sim.template", json!({"target": target, "rm": rm, "env": env}))?);
        }
        None => {
            let v = request("sims", json!({}))?;
            if json {
                println!("{v}");
                return Ok(());
            }
            for rt in v["runtimes"].as_array().into_iter().flatten() {
                let devices: Vec<_> = rt["devices"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|d| d["name"].as_str())
                    .collect();
                println!("{}: {}", rt["name"].as_str().unwrap_or_default(), devices.join(", "));
            }
            let s = |field: &Value| field.as_str().unwrap_or_default().to_owned();
            for d in v["physical"].as_array().into_iter().flatten() {
                let off = if d["developer_mode"] == false {
                    " · Developer Mode off"
                } else {
                    ""
                };
                println!(
                    "physical: {} · {} · {} · {}{off}  {}",
                    s(&d["name"]),
                    s(&d["model"]),
                    s(&d["os"]),
                    s(&d["state"]),
                    s(&d["udid"])
                );
            }
            if let Some(e) = v["physical_error"].as_str() {
                println!("physical: {e}");
            }
            for t in v["templates"].as_array().into_iter().flatten() {
                println!(
                    "template: {} · {} · {}  {}  ({})",
                    s(&t["target"]),
                    s(&t["device"]),
                    s(&t["runtime"]),
                    s(&t["udid"]),
                    s(&t["repo"])
                );
            }
        }
    }
    Ok(())
}

/// `collie status`: the daemon's whole snapshot with `json`; else this worktree's processes (every
/// worktree's, each under its own, with `all`), the caller's dibs (everyone's with `all`) and the
/// build slots.
fn cmd_status(json: bool, all: bool) -> Result<()> {
    let v = request("status", json!({}))?;
    if json {
        print(json, &v);
        return Ok(());
    }
    let (now, me, here) = (daemon::now_ms(), holder(), daemon::worktree(&std::env::current_dir()?));
    let procs: Vec<&Value> = v["processes"].as_array().into_iter().flatten().collect();
    let tree = |p: &Value| PathBuf::from(p["worktree"].as_str().unwrap_or_default());
    if all {
        let mut trees: Vec<PathBuf> = vec![];
        for t in procs.iter().map(|p| tree(p)) {
            if !trees.contains(&t) {
                trees.push(t);
            }
        }
        for t in &trees {
            println!("{}", t.display());
            for p in procs.iter().filter(|p| tree(p) == *t) {
                println!("  {}", status_line(&v, p, t, &me, now));
            }
        }
    } else {
        let mine: Vec<_> = procs.iter().filter(|p| tree(p) == here).collect();
        match (mine.is_empty(), procs.len()) {
            (true, 0) => println!("nothing runs in {}", here.display()),
            (true, n) => println!(
                "nothing runs in {}; collie status --all lists {n} elsewhere",
                here.display()
            ),
            _ => {}
        }
        for p in mine {
            println!("{}", status_line(&v, p, &here, &me, now));
        }
    }
    if let Some(dibs) = dibs_line(&v, &me, all) {
        println!("{dibs}");
    }
    let b = &v["builds"];
    let ids = |k: &str| b[k].as_array().cloned().unwrap_or_default();
    let (running, queued) = (ids("running"), ids("queued"));
    let names: Vec<String> = running
        .iter()
        .filter_map(Value::as_str)
        .map(|id| {
            let dib: Option<u64> = id.strip_prefix("dibs:").and_then(|n| n.parse().ok());
            let mut leases = v["leases"].as_array().into_iter().flatten();
            let lease = leases.find(|l| dib.is_some() && l["id"].as_u64() == dib);
            let named = procs.iter().find(|p| p["id"] == id).map(|p| &p["target"]);
            named
                .or_else(|| lease.map(|l| &l["name"]))
                .and_then(Value::as_str)
                .unwrap_or(id)
                .to_owned()
        })
        .collect();
    let names = if names.is_empty() {
        String::new()
    } else {
        format!(" ({})", names.join(", "))
    };
    let queued = if queued.is_empty() {
        String::new()
    } else {
        format!(" · {} queued", queued.len())
    };
    let slowed = if b["slowed"] == true { " · slowed" } else { "" };
    println!("builds: {}/{} busy{names}{queued}{slowed}", running.len(), b["cap"]);
    Ok(())
}

/// `status`'s line of the dibs in status `v` no process holds: `me`'s (everyone's with `all`), and
/// how many others hold; None when there are none.
fn dibs_line(v: &Value, me: &str, all: bool) -> Option<String> {
    let free: Vec<&Value> = v["leases"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|l| l["run"] != true)
        .collect();
    let (mine, others): (Vec<&Value>, Vec<&Value>) =
        free.iter().copied().partition(|l| l["holder"] == me);
    let shown = if all { &free } else { &mine };
    let dibs: Vec<String> = shown
        .iter()
        .map(|l| {
            let s = |k: &str| l[k].as_str().unwrap_or_default();
            let name = l["simulator"]["device"].as_str().or_else(|| l["device"]["name"].as_str());
            let what = match (s("resource"), l["port"].as_u64()) {
                ("port", Some(port)) => format!("port {port}"),
                (r, Some(port)) => format!("{r} :{port}"),
                (r, None) => format!("{r} {}", name.unwrap_or_else(|| s("name"))),
            };
            let by = if s("holder") == me {
                String::new()
            } else {
                format!(" held by {}", daemon::who(s("holder"), l["agent"].as_str()))
            };
            format!("#{} {}{by}", l["id"], what.trim_end())
        })
        .collect();
    let more = if all || others.is_empty() {
        String::new()
    } else {
        format!(" (+{} others: --all)", others.len())
    };
    match (dibs.is_empty(), more.is_empty()) {
        (true, true) => None,
        (true, false) => Some(format!("dibs: none of yours{more}")),
        (false, _) => Some(format!("dibs: {}{more}", dibs.join(" · "))),
    }
}

/// Process `p` of status `v` as one line: its target, dir (in worktree `wt`), state and age, then
/// what applies of its build slot or queue, port, device, host, progress, tests, quiet time, build
/// only, and its holder when that isn't `me`.
fn status_line(v: &Value, p: &Value, wt: &Path, me: &str, now: u64) -> String {
    let s = |k: &str| p[k].as_str().unwrap_or_default();
    let dir = Path::new(s("dir"));
    let rel = match dir.strip_prefix(wt) {
        Ok(r) if r.as_os_str().is_empty() => String::new(),
        Ok(r) => format!(" ({})", r.display()),
        Err(_) => format!(" ({})", dir.display()),
    };
    let since = p["since"].as_u64().unwrap_or(now);
    let head = p["ended_at"].as_u64().map_or_else(
        || format!("{}{rel} · {} {}", s("target"), s("state"), tui::ago(now.saturating_sub(since))),
        |end| {
            let code = p["code"].as_i64().map(|c| format!(" ({c})"));
            let code = code.or_else(|| p["signal"].as_i64().map(|sig| format!(" (sig {sig})")));
            let state = format!("{}{}", s("state"), code.unwrap_or_default());
            let ago = tui::ago(now.saturating_sub(end));
            format!("{}{rel} · {state} · ended {ago} ago", s("target"))
        },
    );
    let mut parts = vec![head];
    let b = &v["builds"];
    let at = |k: &str| b[k].as_array()?.iter().position(|x| x == s("id"));
    let (queued, dev) = (s("state") == "queued", &p["device"]);
    if let Some(i) = at("running") {
        parts.push(format!("slot {}/{}", i + 1, b["cap"]));
    } else if let Some(i) = at("queued") {
        parts.push(format!("queued for a build slot (#{})", i + 1));
    } else if let (true, Some(udid)) = (queued, dev["udid"].as_str()) {
        let mut leases = v["leases"].as_array().into_iter().flatten();
        let behind = leases.find(|l| l["device"]["udid"] == udid).map_or_else(
            || "—".to_owned(),
            |l| daemon::who(l["holder"].as_str().unwrap_or_default(), l["agent"].as_str()),
        );
        parts.push(format!(
            "queued for {} behind {behind}",
            dev["name"].as_str().unwrap_or_default()
        ));
    }
    if let Some(port) = p["port"].as_u64() {
        parts.push(format!(":{port}"));
    }
    let on = p["simulator"]["device"]
        .as_str()
        .or_else(|| dev["name"].as_str().filter(|_| !queued));
    parts.extend(on.map(String::from));
    parts.extend(p["remote"]["name"].as_str().map(|host| format!("@{host}")));
    parts.extend(tui::progress_text(&p["progress"], true));
    if let (Some(passed), Some(failed)) =
        (p["tests"]["passed"].as_u64(), p["tests"]["failed"].as_u64())
    {
        parts.push(format!("tests {passed} passed, {failed} failed"));
    }
    let silent = now.saturating_sub(p["output_at"].as_u64().unwrap_or(since));
    if daemon::quiet(s("state"), s("kind"), silent) {
        parts.push(format!("quiet {}", tui::ago(silent)));
    }
    if s("scope") == "build-only" {
        parts.push("build only".into());
    }
    if s("holder") != me {
        parts.push(format!("held by {}", daemon::who(s("holder"), p["agent"].as_str())));
    }
    parts.join(" · ")
}

/// `collie history` with the request's params `p`; `all` adds each run's dir.
fn cmd_history(json: bool, p: Value, all: bool) -> Result<()> {
    let v = request("history", p)?;
    if json {
        print(json, &v);
        return Ok(());
    }
    let now = daemon::now_ms();
    for r in v["runs"].as_array().into_iter().flatten() {
        let s = |k: &str| r[k].as_str().unwrap_or_default().to_owned();
        let code = r["code"]
            .as_i64()
            .map(|c| format!("({c})"))
            .or_else(|| r["signal"].as_i64().map(|sig| format!("(sig {sig})")))
            .unwrap_or_default();
        let (since, end) =
            (r["since"].as_u64().unwrap_or_default(), r["ended_at"].as_u64().unwrap_or(now));
        let took = tui::ago(end.saturating_sub(since));
        let dir = if all { format!("  {}", s("dir")) } else { String::new() };
        println!(
            "{}  {}{code}  ended {} ago  took {took}{dir}",
            s("id"),
            s("state"),
            tui::ago(now.saturating_sub(end))
        );
    }
    Ok(())
}

fn cmd_problems(json: bool, p: Value) -> Result<()> {
    let v = request("problems", p)?;
    if json {
        print(json, &v);
        return Ok(());
    }
    // In the compiler's shape, so it greps and opens in editors.
    for i in v["items"].as_array().into_iter().flatten() {
        let s = |k: &str| i[k].as_str().unwrap_or_default().to_owned();
        let col = i["col"].as_u64().map_or(String::new(), |c| format!(":{c}"));
        let kind = if s("kind") == "todo" { s("tag") } else { s("kind") };
        let from: Vec<String> = i["sources"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|source| source["target"].as_str().map(String::from))
            .collect();
        let from = if from.is_empty() {
            String::new()
        } else {
            format!("  [{}]", from.join(", "))
        };
        let new = if i["new"] == true { " (new)" } else { "" };
        let at = if s("path").is_empty() {
            String::new()
        } else {
            format!("{}:{}{col}: ", s("path"), i["line"])
        };
        println!("{at}{kind}: {}{from}{new}", s("message"));
    }
    Ok(())
}

fn cmd_tests(json: bool, p: Value) -> Result<()> {
    let v = request("tests", p)?;
    if json {
        print(json, &v);
        return Ok(());
    }
    for t in v["tests"].as_array().into_iter().flatten() {
        let mark = match t["status"].as_str() {
            Some("passed") => "✓",
            Some("skipped") => "⊘",
            _ => "✗",
        };
        let took = t["duration_ms"].as_u64().map_or(String::new(), |ms| format!("  {ms}ms"));
        println!("{mark} {}{took}", t["id"].as_str().unwrap_or_default());
        let f = &t["failure"];
        if f.is_object() {
            let line = f["line"].as_u64().map_or(String::new(), |l| format!(":{l}"));
            let at = f["file"].as_str().map_or(String::new(), |file| format!("{file}{line}  "));
            println!("    {at}{}", f["message"].as_str().unwrap_or_default().replace('\n', " "));
        }
    }
    Ok(())
}

/// `collie logs` with the request's params `p`, `since` as typed: streams with `follow`, prints
/// only the cursor with `mark`.
fn cmd_logs(json: bool, mut p: Value, follow: bool, mark: bool) -> Result<()> {
    let after = p["since"].as_str().and_then(|s| {
        let (n, unit) = s.split_at_checked(s.len().checked_sub(1)?)?;
        let unit_ms = match unit {
            "s" => 1000,
            "m" => 60_000,
            "h" => 3_600_000,
            "d" => 86_400_000,
            _ => return None,
        };
        Some(daemon::now_ms().saturating_sub(n.parse::<u64>().ok()?.saturating_mul(unit_ms)))
    });
    if let Some(ms) = after {
        (p["since"], p["after"]) = (Value::Null, ms.into());
    }
    let since_cursor = p["since"].is_string();
    if since_cursor && p["process"].is_string() {
        bail!(coded(
            "bad_request",
            "a cursor names its run already: drop --run, or pass --since a duration (10m)"
        ));
    }
    if since_cursor && p["tail"].is_u64() {
        bail!(coded(
            "bad_request",
            "a cursor reads every record after it: drop --tail, or pass --since a duration (10m)"
        ));
    }
    if follow {
        for frame in send("logs", p)? {
            print_record(json, &frame?["data"]);
        }
        return Ok(());
    }
    let target = p["target"].as_str().unwrap_or_default().to_owned();
    let v = request("logs", p)?;
    if let (Some(id), Some(state)) =
        (v["ended_run"]["id"].as_str(), v["ended_run"]["state"].as_str())
    {
        let ago = tui::ago(
            daemon::now_ms()
                .saturating_sub(v["ended_run"]["ended_at"].as_u64().unwrap_or_default()),
        );
        let note = if target == id {
            format!("{id} isn't running ({state}, ended {ago} ago)")
        } else {
            format!("{target} isn't running; showing its last run {id} ({state}, ended {ago} ago)")
        };
        if json {
            eprintln!("{}", json!({"warning": note}));
        } else {
            eprintln!("note: {note}");
        }
    }
    if let (Some(old), Some(latest)) =
        (v["stale"]["process"].as_str(), v["stale"]["latest"].as_str())
    {
        let w = format!(
            "cursor is for ended run {old}; latest is {latest} (collie logs --all --run {latest} \
             reads it)"
        );
        if json {
            eprintln!("{}", json!({"warning": w}));
        } else {
            eprintln!("warning: {w}");
        }
    }
    let cursor = v["cursor"].as_str().unwrap_or_default();
    if !mark {
        for r in v["records"].as_array().into_iter().flatten() {
            print_record(json, r);
        }
    }
    match (json, mark) {
        (true, _) => println!("{}", json!({"cursor": cursor})),
        (false, true) => println!("{cursor}"),
        (false, false) if since_cursor => println!("cursor: {cursor}"),
        (false, false) => {}
    }
    Ok(())
}

fn cmd_wait(json: bool, p: Value) -> Result<()> {
    match request("wait", p) {
        Ok(v) => print(json, &v),
        // Also on stdout, where agents read the result; the error still goes to stderr and exits 1.
        Err(e) => {
            if let Some(c) = e.downcast_ref::<Coded>().filter(|c| c.0 == "timeout") {
                if json {
                    println!("{}", json!({"still": c.1}));
                } else {
                    println!("{}", c.1);
                }
            }
            return Err(e);
        }
    }
    Ok(())
}

/// `run`/`exec --wait`: waits until `deadline` for process `started` (as `run` or `exec` returned
/// it) to open its port, launch its app, or else end, and prints a verdict (the final process with
/// `json`). The exit code: 0 when ok, ready or launched, else 1, also for a server or app that
/// ends before it is ready or launched; a deadline passed is `wait`'s `timeout` error.
fn cmd_verdict(json: bool, started: &Value, deadline: Instant) -> Result<i32> {
    let s = |k: &str| started[k].as_str().unwrap_or_default().to_owned();
    let (id, name) = (s("id"), s("target"));
    let quoted = if name.contains(' ') {
        format!("\"{name}\"")
    } else {
        name.clone()
    };
    let ends = daemon::ends_by_itself(&s("kind")) || started["scope"] == "build-only";
    let until = if ends {
        "exited"
    } else if started["port"].is_u64() {
        "port-open"
    } else if started["simulator"].is_object() || started["device"].is_object() {
        "launched"
    } else {
        "exited"
    };
    let left = u64::try_from(deadline.saturating_duration_since(Instant::now()).as_millis());
    let wait = |cond: &str, ms: Option<u64>| {
        request("wait", json!({"target": id, "until": cond, "timeout_ms": ms}))
    };
    let (p, early) = match wait(until, Some(left.unwrap_or(u64::MAX))) {
        Ok(p) => (p, false),
        Err(e) => match e.downcast_ref::<Coded>() {
            Some(c) if c.0 == "ended" => (wait("exited", None)?, true),
            Some(c) if matches!(c.0.as_str(), "stopped" | "not_found") && !json => {
                let since = started["since"].as_u64().unwrap_or_default();
                println!("{name}: stopped · {}", tui::ago(daemon::now_ms().saturating_sub(since)));
                return Ok(1);
            }
            Some(c) if c.0 == "timeout" => {
                if json {
                    println!("{}", json!({"still": c.1}));
                } else {
                    let flag = if until == "exited" {
                        String::new()
                    } else {
                        format!("--until {until} ")
                    };
                    println!("{}\ncontinue: collie wait --timeout 540000 {flag}{quoted}", c.1);
                }
                return Err(e);
            }
            _ => return Err(e),
        },
    };
    let state = p["state"].as_str().unwrap_or_default();
    let (head, ok) = match state {
        _ if early => {
            let why = p["code"].as_i64().map(|c| format!(" ({c})"));
            let why = why.or_else(|| p["signal"].as_i64().map(|sig| format!(" (signal {sig})")));
            let goal = if until == "port-open" { "was ready" } else { "launched" };
            (format!("{state}{} before it {goal}", why.unwrap_or_default()), false)
        }
        "exited" => ("ok".to_owned(), true),
        "crashed" => {
            let why = p["code"].as_i64().map(|c| format!(" (code {c})"));
            let why = why.or_else(|| p["signal"].as_i64().map(|sig| format!(" (signal {sig})")));
            (format!("failed{}", why.unwrap_or_default()), false)
        }
        "timed-out" | "stopped" => (state.to_owned(), false),
        _ if until == "port-open" => (format!("ready on :{}", p["port"]), true),
        _ => {
            let on = p["simulator"]["device"].as_str().or_else(|| p["device"]["name"].as_str());
            (format!("launched on {}", on.unwrap_or_default()), true)
        }
    };
    if json {
        print(json, &p);
        return Ok(i32::from(!ok));
    }
    let tests = match (p["tests"]["passed"].as_u64(), p["tests"]["failed"].as_u64()) {
        (Some(passed), Some(failed)) => format!(" · {passed} passed, {failed} failed"),
        _ => String::new(),
    };
    let errors = if matches!(state, "crashed" | "timed-out") {
        let logs = request("logs", json!({"process": id, "level": "error", "all": true}))?;
        logs["records"].as_array().cloned().unwrap_or_default()
    } else {
        vec![]
    };
    let count = match errors.len() {
        0 => String::new(),
        1 => " · 1 error".to_owned(),
        n => format!(" · {n} errors"),
    };
    let since = p["since"].as_u64().unwrap_or_default();
    let end = p["ended_at"].as_u64().unwrap_or_else(daemon::now_ms);
    println!("{name}: {head}{tests}{count} · {}", tui::ago(end.saturating_sub(since)));
    for r in errors.iter().take(5) {
        let line = r["line"].as_str().unwrap_or_default().lines().next().unwrap_or_default();
        println!("  {}", line.chars().take(200).collect::<String>());
    }
    if errors.len() > 5 {
        println!("  … {} more: collie logs --level error {quoted}", errors.len() - 5);
    }
    Ok(i32::from(!ok))
}

/// `collie dibs`: the daemon's response to the lease request.
fn cmd_lease(cmd: &LeaseCmd) -> Result<Value> {
    Ok(match cmd {
        LeaseCmd::Acquire {
            resource,
            pid,
            priority,
            name,
            image,
            preferred,
            wait,
            timeout,
            device,
            runtime,
        } => request(
            "lease.acquire",
            json!({"resource": resource, "pid": pid, "priority": priority, "name": name,
                "image": image, "preferred": preferred, "wait": wait, "timeout_ms": timeout,
                "device": device, "runtime": runtime}),
        )?,
        LeaseCmd::Release { id, pid } => request("lease.release", json!({"id": id, "pid": pid}))?,
        LeaseCmd::Renew { id } => request("lease.renew", json!({"id": id}))?,
        LeaseCmd::List => request("lease.list", json!({}))?,
    })
}

/// `run`'s `slim` from `--slim[=<categories to keep>]` and `--stock`: null for neither (the stored
/// setting applies).
fn slim_param(slim: Option<&str>, stock: bool) -> Value {
    match slim {
        _ if stock => false.into(),
        Some(keep) if keep.trim() == "off" => false.into(),
        Some(keep) => keep
            .split(',')
            .map(str::trim)
            .filter(|c| !c.is_empty() && *c != "on")
            .collect::<Vec<_>>()
            .into(),
        None => Value::Null,
    }
}

/// `run`'s `offload` from `--local` and `--remote`: null for neither (the daemon decides).
fn offload_param(local: bool, remote: bool) -> Value {
    match (local, remote) {
        (true, _) => "never".into(),
        (_, true) => "always".into(),
        _ => Value::Null,
    }
}

pub(crate) fn holder() -> String {
    holder_from(|k| std::env::var(k).ok(), std::os::unix::process::parent_id())
}

/// The herdr pane first: herdr's pane-close release looks holders up by pane id, so an override
/// mustn't hide it. Claude Code runs each Bash call in a fresh shell, so its session id, not the
/// parent shell, keeps one holder.
// ponytail: other agent harnesses that spawn a fresh shell per call fall back to `host:<ppid>`;
// they can set COLLIE_HOLDER. CLAUDE_CODE_SESSION_ID is observed, not a documented Claude Code
// contract: without it, holders fall back to `host:<ppid>` (per call).
fn holder_from(env: impl Fn(&str) -> Option<String>, ppid: u32) -> String {
    let set = |k| env(k).filter(|v: &String| !v.is_empty());
    env("HERDR_PANE_ID")
        .or_else(|| set("COLLIE_HOLDER"))
        .or_else(|| set("CLAUDE_CODE_SESSION_ID").map(|s| format!("claude:{s}")))
        .unwrap_or_else(|| format!("host:{ppid}"))
}

/// Set by the last response when the daemon that sent it runs an older build than this binary: what
/// to tell the user, and the daemon's build time.
pub(crate) static STALE: std::sync::Mutex<Option<(String, u64)>> = std::sync::Mutex::new(None);

/// The warning for a daemon built at `daemon` (Unix ms of its binary at its start; None: a build
/// from before daemons reported it) talking to this binary, built at `me`.
fn stale(daemon: Option<u64>, me: u64) -> Option<String> {
    let older = daemon.is_none_or(|d| d < me);
    older.then(|| {
        "the collie daemon runs an older build than this collie; restarting it (`collie daemon \
         stop`) stops every process it runs, so it's the user's call"
            .into()
    })
}

/// Sends one request carrying the caller's holder and cwd (unless `params` names one); yields its
/// response frames.
pub(crate) fn send(
    method: &str,
    params: Value,
) -> Result<impl Iterator<Item = Result<Value>> + use<>> {
    send_with(method, params, true)
}

/// `send`; without `start`, an error when no daemon runs instead of starting one.
pub(crate) fn send_with(
    method: &str,
    mut params: Value,
    start: bool,
) -> Result<impl Iterator<Item = Result<Value>> + use<>> {
    if params["cwd"].is_null() {
        params["cwd"] = std::env::current_dir()?.to_string_lossy().into();
    }
    params["holder"] = holder().into();
    let mut s = match UnixStream::connect(daemon::socket_path()) {
        Ok(s) => s,
        Err(e) if !start => return Err(e.into()),
        // Set in a GitHub Actions job: a daemon started here would be the job's child, which the
        // runner kills (and with it every process the daemon runs) when the job ends or is
        // cancelled.
        Err(_) if std::env::var_os("RUNNER_TRACKING_ID").is_some() => {
            return Err(coded(
                "unavailable",
                "no collie daemon is running, and a CI job doesn't start one: run it as a \
                 LaunchAgent (README, CI)",
            ));
        }
        Err(_) => {
            daemon::start(false)?;
            UnixStream::connect(daemon::socket_path())?
        }
    };
    // With SIGPIPE at its default (`main`), a write to a daemon that has gone would end the CLI
    // without a word; this keeps it an error.
    #[cfg(target_os = "macos")]
    {
        const SOL_SOCKET: i32 = 0xffff;
        const SO_NOSIGPIPE: i32 = 0x1022;
        let on = 1;
        let fd = std::os::fd::AsRawFd::as_raw_fd(&s);
        // SAFETY: `fd` is `s`'s open socket for the call, which only reads `on`'s 4 bytes.
        unsafe {
            setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &raw const on, 4);
        }
    }
    writeln!(s, "{}", json!({"id": 1, "method": method, "params": params}))?;
    let check = method != "daemon.stop";
    Ok(BufReader::new(s).lines().map(move |l| {
        let v: Value = serde_json::from_str(&l?)?;
        if check && v.get("id").is_some() {
            let built = v.get("built").and_then(Value::as_u64);
            *STALE.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
                stale(built, daemon::build_time()).map(|w| (w, built.unwrap_or_default()));
        }
        if let Some(e) = v.get("error") {
            return Err(coded(
                e["code"].as_str().unwrap_or("error"),
                e["message"].as_str().unwrap_or_default(),
            ));
        }
        Ok(v)
    }))
}

pub(crate) fn request(method: &str, params: Value) -> Result<Value> {
    request_with(method, params, true)
}

/// `request`; without `start`, an error when no daemon runs instead of starting one.
pub(crate) fn request_with(method: &str, params: Value, start: bool) -> Result<Value> {
    let frame = send_with(method, params, start)?
        .next()
        .context("daemon closed the connection")??;
    Ok(frame["result"].clone())
}

fn print_record(json: bool, r: &Value) {
    if json {
        println!("{r}");
    } else {
        let s = |k: &str| r[k].as_str().unwrap_or_default().to_owned();
        println!("{:5} {:6} {}", s("level"), s("source"), s("line"));
    }
}

fn print(json: bool, v: &Value) {
    if json {
        return println!("{v}");
    }
    let scalar = |x: &Value| x.as_str().map_or_else(|| x.to_string(), Into::into);
    let Some(obj) = v.as_object() else {
        return println!("{}", scalar(v));
    };
    for (k, val) in obj {
        let Some(items) = val.as_array() else {
            println!("{k}: {}", scalar(val));
            continue;
        };
        println!("{k}:");
        for item in items {
            let row = item.as_object().map_or_else(
                || scalar(item),
                |o| {
                    o.iter()
                        .filter(|(_, x)| !x.is_null())
                        .map(|(field, x)| format!("{field}={}", scalar(x)))
                        .collect::<Vec<_>>()
                        .join("  ")
                },
            );
            println!("  {row}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warns_only_about_a_daemon_older_than_the_client() {
        assert!(stale(None, 5).is_some(), "a daemon from before `built` existed");
        assert!(stale(Some(4), 5).is_some());
        assert!(stale(Some(5), 5).is_none());
        assert!(stale(Some(6), 5).is_none(), "an older client talking to a newer daemon");
    }

    #[test]
    fn holder_precedence() {
        let h = |vars: &[(&str, &str)]| {
            holder_from(|k| vars.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string()), 42)
        };
        let all = [
            ("HERDR_PANE_ID", "w1:p2"),
            ("COLLIE_HOLDER", "ci"),
            ("CLAUDE_CODE_SESSION_ID", "s1"),
        ];
        assert_eq!(h(&all), "w1:p2");
        assert_eq!(h(&all[1..]), "ci");
        assert_eq!(
            h(&[("COLLIE_HOLDER", ""), ("CLAUDE_CODE_SESSION_ID", "s1")]),
            "claude:s1",
            "empty doesn't pin"
        );
        assert_eq!(h(&[("CLAUDE_CODE_SESSION_ID", "")]), "host:42");
    }
}

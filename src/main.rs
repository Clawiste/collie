//! A project cockpit for a human and their coding agents: the daemon that shares processes, logs,
//! tests and dibs on ports, simulators and devices, its CLI, and the pane.

mod builds;
mod cli;
mod client;
mod daemon;
mod eco;
mod logs;
mod tui;

use anyhow::{Result, bail};
use clap::{Parser, Subcommand, ValueEnum};
use cli::{
    cmd_events, cmd_history, cmd_lease, cmd_logs, cmd_pin, cmd_problems, cmd_sims, cmd_start,
    cmd_status, cmd_tests, cmd_update, cmd_wait, print,
};
#[cfg(test)]
pub(crate) use client::no_daemon_in_tests;
pub(crate) use client::{NO_ANSWER, STALE, holder, request, request_with, send, send_with};
use daemon::{At as _, Coded, coded};
#[cfg(test)]
use pty_process as _;
use serde_json::{Value, json};
use std::fs;
use std::io;
use std::mem;
use std::path::PathBuf;
use std::process;
use std::sync::PoisonError;
use std::time::{Duration, Instant};
#[cfg(test)]
use vt100 as _;

#[derive(Parser)]
#[command(
    name = "collie",
    version,
    about = "Run, watch and stop project processes shared by a human and coding agents"
)]
struct Cli {
    /// Machine-readable output; streams are NDJSON.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

const EVENTS_HELP: &str = "\
Keys: `protocol`; `cursor`, for the next --since; `reset`, forget all you had but the logs, which
go on from their place; `more`, ask again at once with --group 0s, so the rest isn't held;
`processes`, the changed ones as in `status`; `gone`, ids of removed ones; `leases`, `queue`,
`builds`, each whole when it changed; `records`, log records with their `process`, `cut` when a
line was too long to send whole.";

/// Milliseconds in `text`, such as `500ms`, `20s` or `2m`.
fn duration_ms(text: &str) -> Result<u64, String> {
    let digits = text.trim_end_matches(|ch: char| ch.is_ascii_alphabetic());
    let unit_ms = match text.get(digits.len()..) {
        Some("ms") => 1,
        Some("s") => 1000,
        Some("m") => 60_000,
        _ => return Err("expected a number with ms, s or m, such as 20s".into()),
    };
    let count = digits.parse::<u64>().map_err(|err| err.to_string())?;
    Ok(count.saturating_mul(unit_ms))
}

#[derive(Subcommand)]
enum Cmd {
    /// Start the daemon if it is not running (idempotent).
    Daemon {
        #[arg(long)]
        foreground: bool,
        /// Only check that this build can take over what the handover in this file holds.
        #[arg(long, hide = true, requires = "foreground")]
        check: Option<PathBuf>,
        /// Take over what the handover in this file holds.
        #[arg(long, hide = true, requires = "foreground", conflicts_with = "check")]
        resume: Option<PathBuf>,
        #[command(subcommand)]
        action: Option<DaemonCmd>,
    },
    /// Targets in the current directory's repo, with ecosystem and declared needs.
    Targets,
    /// Call dibs on what the target needs, build it (if it has a build step) and launch it.
    Run {
        target: String,
        /// Take the target over from another holder, stopping their process.
        #[arg(long)]
        take: bool,
        /// Simulator device type (id or name) for this run only; the stored choice is unchanged.
        #[arg(long)]
        device: Option<String>,
        /// Simulator runtime (id, name or version, e.g. 26.5) for this run only.
        #[arg(long)]
        runtime: Option<String>,
        /// Kill limit, milliseconds: STOPS the process (state `timed-out`) if its run phase (not
        /// the build) runs longer; 0 = none. Default: none, 30 min for test targets. Unlike `wait
        /// --timeout`, which only stops waiting.
        #[arg(long)]
        timeout: Option<u64>,
        /// Run only this test or group (an id from `collie tests`; a group's ends in `::` or `/`);
        /// repeatable. Cargo and Xcode test targets only.
        #[arg(long)]
        only: Vec<String>,
        /// Tasks only: lease a fresh simulator (booted) for this run; its UDID replaces `{udid}` in
        /// the args and is `$COLLIE_UDID`.
        #[arg(long, conflicts_with = "physical")]
        sim: bool,
        /// Tasks only: lease this physical device (UDID or name), as --sim does a simulator.
        #[arg(long)]
        physical: Option<String>,
        /// Fail with `busy` instead of queueing while someone else holds the physical device.
        #[arg(long)]
        no_queue: bool,
        /// Slim this run's simulator with simslim (a new one takes about a minute more): `--slim`
        /// everything, `--slim=icloud,web` all but those categories; over the target's stored
        /// setting (`sims set --slim`).
        #[arg(
            long,
            num_args = 0..=1,
            require_equals = true,
            default_missing_value = "on",
            conflicts_with = "stock"
        )]
        slim: Option<String>,
        /// This run on a stock simulator, over the target's stored setting.
        #[arg(long)]
        stock: bool,
        /// Run here even when the build slots are full and the `[remote]` Mac is free.
        #[arg(long, conflicts_with = "remote")]
        local: bool,
        /// Run on the `[remote]` Mac even when a slot here is free; fails when it can't, as outside
        /// a git checkout.
        #[arg(long)]
        remote: bool,
        /// Run with this `[profiles.<name>]` of the target's `collie.toml` (language, region,
        /// location, appearance, configuration), over the target's own `profile`.
        #[arg(long)]
        profile: Option<String>,
        /// Only build it, for no device (an Xcode scheme for the generic simulator, so no signing):
        /// no dibs, no run phase; ends `exited` once built, `crashed` when it has no build step.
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
        /// launched, 1 when not, 124 when it still runs, or never started because a waiting
        /// `collie daemon update` held it.
        #[arg(long, value_name = "MS", num_args = 0..=1, require_equals = true,
            default_missing_value = "540000")]
        wait: Option<u64>,
        /// Appended to the run phase's command (not the build's); refused for iOS apps.
        #[arg(last = true)]
        args: Vec<String>,
    },
    /// Run a one-off command in this directory with your env, as a process like any target's.
    Exec {
        /// Process name for stop, wait and logs (default: the command's first two words).
        #[arg(long)]
        name: Option<String>,
        /// Take the name over from another holder, stopping their process.
        #[arg(long)]
        take: bool,
        /// Kill limit, milliseconds: STOPS the command (state `timed-out`) if it runs longer;
        /// default none. Unlike `wait --timeout`, which only stops waiting.
        #[arg(long)]
        timeout: Option<u64>,
        /// Lease a fresh simulator (booted) for the command; its UDID replaces `{udid}` in it and
        /// is `$COLLIE_UDID`. A rerun of the same --name gets the same simulator back until `collie
        /// stop <name>`.
        #[arg(long, conflicts_with = "physical")]
        sim: bool,
        /// Simulator device type for --sim (id or name).
        #[arg(long)]
        device: Option<String>,
        /// Simulator runtime for --sim (id, name or version, e.g. 27.0).
        #[arg(long)]
        runtime: Option<String>,
        /// Lease this physical device (UDID or name) for the command, as --sim does a simulator.
        #[arg(long)]
        physical: Option<String>,
        /// Fail with `busy` instead of queueing while someone else holds the physical device.
        #[arg(long)]
        no_queue: bool,
        /// Slim --sim's simulator with simslim (about a minute more): `--slim` everything,
        /// `--slim=icloud,web` all but those categories.
        #[arg(
            long,
            num_args = 0..=1,
            require_equals = true,
            default_missing_value = "on",
            conflicts_with = "stock"
        )]
        slim: Option<String>,
        /// --sim's simulator stock (the default for exec).
        #[arg(long)]
        stock: bool,
        /// Run here even when the build slots are full and the `[remote]` Mac is free: for a
        /// command that writes files you need, or needs this machine (ignored files, `.git`,
        /// `localhost`).
        #[arg(long, conflicts_with = "remote")]
        local: bool,
        /// Run on the `[remote]` Mac even when a slot here is free; fails when it can't, as outside
        /// a git checkout.
        #[arg(long)]
        remote: bool,
        /// Wait until it ends, for at most MS (default 540000) from the start, then print a
        /// verdict. Exits 0 when it succeeded, 1 when not, 124 when it still runs, or never started
        /// because a waiting `collie daemon update` held it.
        #[arg(long, value_name = "MS", num_args = 0..=1, require_equals = true,
            default_missing_value = "540000")]
        wait: Option<u64>,
        #[arg(last = true, required = true)]
        cmd: Vec<String>,
    },
    /// Installed iOS runtimes and the device types each supports, and physical iOS devices.
    Sims {
        #[command(subcommand)]
        cmd: Option<SimsCmd>,
    },
    #[command(
        about = "Pin <target>, for every worktree of this repo; `targets` shows it as pinned"
    )]
    Pin {
        target: String,
        /// Unpin it instead.
        #[arg(long)]
        rm: bool,
    },
    #[command(about = "Stop each <target>, or every process held by this caller")]
    Stop { targets: Vec<String> },
    /// This worktree's processes, your dibs and the build slots (`--json`: everything).
    Status {
        /// Every worktree's processes, and every holder's dibs.
        #[arg(long)]
        all: bool,
    },
    #[command(
        about = "Log records of a target's latest process, else of its last ended run here (or of \
                --run, or of a run id as target); without --since, the last 200"
    )]
    Logs {
        /// Only records after this cursor (from --mark or a previous call; ends with a new
        /// cursor), or of the last `30s`, `10m`, `2h`, `1d`.
        #[arg(long)]
        since: Option<String>,
        /// An earlier run's id, from `collie history`, instead of the latest.
        #[arg(long, conflicts_with = "follow")]
        run: Option<String>,
        #[arg(long)]
        follow: bool,
        /// Minimum level.
        #[arg(long, value_parser = ["error", "warn", "info", "debug"])]
        level: Option<String>,
        #[arg(long, value_parser = ["build", "stdout", "stderr"])]
        source: Option<String>,
        /// Print a cursor for --since and nothing else.
        #[arg(long)]
        mark: bool,
        /// Every record of the run, not just the last 200.
        #[arg(long, conflicts_with_all = ["since", "follow", "mark"])]
        all: bool,
        /// Only records this regex matches anywhere in (Rust syntax, case-sensitive; `(?i)`
        /// ignores case), searching the whole run.
        #[arg(long, value_name = "RE")]
        grep: Option<String>,
        /// The last N records that pass the filters, not 200.
        #[arg(long, value_name = "N", conflicts_with_all = ["all", "mark"])]
        tail: Option<u64>,
        target: Option<String>,
    },
    /// What changed since a cursor, as one JSON message (at most 256 KB, ASCII): processes, dibs,
    /// build slots and the followed logs' new records. Waits for a change. Doesn't start a daemon
    /// (code `unavailable`).
    #[command(after_help = EVENTS_HELP)]
    Events {
        /// The `cursor` of the last message. Without one, or with one from an earlier daemon, the
        /// answer says `reset` and holds every process, dib and build slot; a followed log still
        /// goes on from the cursor's place in it.
        #[arg(long, value_name = "CURSOR")]
        since: Option<String>,
        /// Also follow the log of this run (an `id` from `status`), from its last 200 records on,
        /// then from the cursor's place in it. Repeat it for more, and in every call that is to go
        /// on following it.
        #[arg(long, value_name = "RUN")]
        logs: Vec<String>,
        /// How many of its last records to begin a log with that the cursor has no place in.
        #[arg(long, value_name = "N", default_value_t = 200)]
        tail: u64,
        /// Answer after this long without a change (500ms, 20s, 2m): with the cursor, and the log
        /// records held until then.
        #[arg(long, default_value = "20s", value_parser = duration_ms)]
        timeout: u64,
        /// Hold log records for this long, so a busy log comes in fewer messages; a change of
        /// anything else, or one log with more than fits a message, takes them along at once. 0s
        /// holds none: pass it after a message with `more`.
        #[arg(long, default_value = "500ms", value_parser = duration_ms)]
        group: u64,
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
    /// TODO/FIXME/HACK comments. Display only: the exit code never depends on them.
    Problems {
        /// Only those this branch added (on lines added since it left the default branch).
        #[arg(long)]
        new: bool,
        /// Scan the TODOs again.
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
        /// A run's id (from `history`).
        #[arg(long)]
        run: Option<String>,
    },
    /// Block until each target's latest process, one after another, reaches a state.
    Wait {
        /// `exited`: any end (exited, crashed, timed-out, stopped); `crashed`: a nonzero exit or
        /// signal, not `timed-out` or `stopped`.
        #[arg(
            long,
            default_value = "exited",
            value_parser = ["built", "running", "launched", "exited", "crashed", "port-open"]
        )]
        until: String,
        /// Give up waiting after this many milliseconds for them all (code `timeout`); the process
        /// keeps running. Never kills it.
        #[arg(long)]
        timeout: Option<u64>,
        targets: Vec<String>,
    },
    /// Call dibs on a port, simulator or device.
    #[command(name = "dibs")]
    Lease {
        #[command(subcommand)]
        cmd: LeaseCmd,
    },
    /// The pane UI.
    Tui,
    /// Print instructions for coding agents (Markdown): the everyday guide, or one topic of it.
    Skill { topic: Option<SkillTopic> },
}

#[derive(Clone, Copy, ValueEnum)]
enum SkillTopic {
    /// Test targets, running some tests, results, commands on a simulator of their own.
    Tests,
    /// iOS apps, driving them, simulators and physical devices.
    Ios,
    /// Throwaway Postgres and Redis.
    Databases,
    /// Build warnings, lint and TODOs.
    Problems,
}

impl SkillTopic {
    const fn text(self) -> &'static str {
        match self {
            Self::Tests => include_str!("skill/tests.md"),
            Self::Ios => include_str!("skill/ios.md"),
            Self::Databases => include_str!("skill/databases.md"),
            Self::Problems => include_str!("skill/problems.md"),
        }
    }
}

#[derive(Subcommand)]
enum DaemonCmd {
    /// Stop the daemon and every process it runs.
    Stop,
    /// Move the daemon to this collie's build, keeping running servers and apps with their pid,
    /// port, dibs and logs. Waits for builds, tests and other short work to end, and holds new
    /// runs until then; while a run is queued for a device, new runs start as normal. Ctrl-C
    /// cancels and changes nothing. No time limit. Refused from inside a job it would wait for.
    Update,
}

#[derive(Subcommand)]
enum SimsCmd {
    #[command(
        about = "Store the simulator kind or physical device <target> runs on, for every worktree \
                of this repo"
    )]
    Set {
        target: String,
        /// Device type, id or name.
        #[arg(long)]
        device: Option<String>,
        /// Runtime, id, name or version.
        #[arg(long)]
        runtime: Option<String>,
        /// Back to the default (newest runtime, its first iPhone, headless).
        #[arg(long)]
        reset: bool,
        /// Open the device in `DeviceHub` when it runs (default off: headless).
        #[arg(long, value_parser = ["on", "off"])]
        head: Option<String>,
        /// Run on this physical device (UDID or name) instead; --device or --runtime switches back
        /// to the simulator.
        #[arg(long)]
        physical: Option<String>,
        /// Slim its simulators with simslim by default: `on`, `off` (stock, the default), or the
        /// categories to keep (`icloud,web,store`; see `simslim profiles`).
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
        /// Delete the template instead.
        #[arg(long)]
        rm: bool,
    },
}

#[derive(Subcommand)]
enum LeaseCmd {
    /// A port, a fresh simulator device (deleted on release), a physical device, a throwaway
    /// database container (postgres, redis; deleted on release) whose `service.url` the result
    /// gives, or a build slot for a process collie doesn't run (a CI job; agents never need one).
    Acquire {
        #[arg(value_parser = ["port", "simulator", "device", "postgres", "redis", "build"])]
        resource: String,
        /// For `build` (required): the process holding the slot; its tree counts toward the limits,
        /// and its exit releases the dibs.
        #[arg(long)]
        pid: Option<u32>,
        /// For `build`: queue ahead of every build without a priority.
        #[arg(long, value_parser = ["ci"])]
        priority: Option<String>,
        /// For `build`: how the dibs show in status and the pane.
        #[arg(long)]
        name: Option<String>,
        /// Docker image for postgres or redis (default postgres:17, redis:7).
        #[arg(long)]
        image: Option<String>,
        #[arg(long)]
        preferred: Option<u16>,
        /// Queue until the resource (with --preferred: exactly that port) is free.
        #[arg(long)]
        wait: bool,
        /// Milliseconds to wait: for --wait, for the grant; for postgres/redis, for a pull and then
        /// readiness (default 120000).
        #[arg(long)]
        timeout: Option<u64>,
        /// Simulator device type, id or name; for `device`, the physical device's UDID or name.
        #[arg(long)]
        device: Option<String>,
        /// Simulator runtime, id, name or version.
        #[arg(long)]
        runtime: Option<String>,
    },
    Release {
        #[arg(required_unless_present = "pid")]
        id: Option<u64>,
        /// The build dibs this process holds, instead of an id.
        #[arg(long, conflicts_with = "id")]
        pid: Option<u32>,
        /// Release it from another holder too, stopping their process that uses it.
        #[arg(long, conflicts_with = "pid")]
        take: bool,
    },
    /// Extend its TTL (2h) from now.
    Renew {
        id: u64,
        /// Renew it for another holder too, who keeps it.
        #[arg(long)]
        take: bool,
    },
    List,
}

// From libc, which std has no stable wrapper for.
unsafe extern "C" {
    fn signal(sig: i32, handler: usize) -> usize;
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
            _ = signal(SIGPIPE, SIG_DFL);
        }
    }
    let res = run(&cli);
    if let Err(err) = &res {
        let code = err.downcast_ref::<Coded>().map_or("error", |coded| &coded.0);
        if cli.json {
            eprintln!("{}", json!({"error": {"code": code, "message": format!("{err:#}")}}));
        } else {
            eprintln!("error: {err:#}");
        }
    }
    // After the result, so `--json` stderr still starts with the error object; the pane shows it
    // itself.
    let stale = STALE.lock().unwrap_or_else(PoisonError::into_inner).take();
    if let Some((w, built)) = stale.filter(|_| !matches!(cli.cmd, Cmd::Tui)) {
        let path = daemon::state_dir().join("stale-warned.json");
        let mut holders = fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .filter(|seen| seen.at("built") == built)
            .and_then(|mut seen| seen.at_mut("holders").as_array_mut().map(mem::take))
            .unwrap_or_default();
        let me = holder();
        if !holders.iter().any(|holder| holder == me.as_str()) {
            holders.push(me.into());
            let keep = holders.len().saturating_sub(STALE_WARNED_HOLDERS);
            let seen = json!({"built": built, "holders": holders.split_off(keep)});
            let tmp = path.with_extension(format!("json.{}", process::id()));
            if fs::write(&tmp, seen.to_string())
                .and_then(|()| fs::rename(&tmp, &path))
                .is_err()
            {
                drop(fs::remove_file(&tmp));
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
        Err(err)
            if waits && err.downcast_ref::<Coded>().is_some_and(|coded| coded.0 == "timeout") =>
        {
            STILL_RUNNING_EXIT
        }
        Err(_) => 1_i32,
    };
    if code != 0_i32 {
        process::exit(code);
    }
}

fn stop_daemon() -> Result<Value> {
    // A `cwd` spares `send_with` reading the current dir (unused by `daemon.stop`), which
    // fails in a deleted one and would pass for "not running".
    match request_with("daemon.stop", json!({"cwd": "/"}), false) {
        Ok(stopped) => {
            daemon::wait_gone();
            Ok(stopped)
        }
        Err(err) if err.is::<io::Error>() && !err.is::<Coded>() => {
            Ok(json!({"stopped": [], "running": false}))
        }
        Err(err) if err.downcast_ref::<Coded>().is_some_and(|coded| coded.1 == NO_ANSWER) => {
            let lock = daemon::state_dir().join("daemon.lock");
            Err(coded(
                "unavailable",
                format!(
                    "the daemon does not answer, so it can't stop itself. `kill -9 $(lsof -t \
                    '{}')` ends it; the next command starts a new one, which stops every process \
                    this one ran",
                    lock.display().to_string().replace('\'', r"'\''")
                ),
            ))
        }
        Err(err) => Err(err),
    }
}

/// The command's exit code, when it has no error.
fn run(cli: &Cli) -> Result<i32> {
    let started = Instant::now();
    let out = |value: Value| print(cli.json, &value);
    match &cli.cmd {
        Cmd::Daemon { action: Some(DaemonCmd::Stop), .. } => out(stop_daemon()?),
        Cmd::Daemon { action: Some(DaemonCmd::Update), .. } => {
            println!("{}", cmd_update(cli.json)?);
        }
        Cmd::Daemon { check: Some(file), .. } => daemon::check_handover(file)?,
        Cmd::Daemon { resume: Some(file), .. } => daemon::resume(file)?,
        Cmd::Daemon { foreground, .. } => {
            daemon::start(*foreground)?;
            if !foreground {
                out(json!({"running": true, "socket": daemon::socket_path()}));
            }
        }
        Cmd::Targets => out(request("targets", json!({}))?),
        Cmd::Run { .. } | Cmd::Exec { .. } => return cmd_start(cli.json, &cli.cmd, started),
        Cmd::Sims { cmd } => cmd_sims(cli.json, cmd.as_ref())?,
        Cmd::Pin { target, rm } => out(cmd_pin(target, *rm)?),
        Cmd::Stop { targets } => {
            let mut unique: Vec<&String> = vec![];
            for target in targets {
                if !unique.contains(&target) {
                    unique.push(target);
                }
            }
            let (mut stopped, mut failed) = (vec![], vec![]);
            for target in unique.iter().map(Some).chain(unique.is_empty().then_some(None)) {
                match request("stop", json!({"target": target})) {
                    Ok(reply) => {
                        stopped.extend(reply.at("stopped").as_array().cloned().unwrap_or_default());
                    }
                    Err(err) => failed.push(err),
                }
            }
            if failed.is_empty() || !stopped.is_empty() {
                out(json!({"stopped": stopped}));
            }
            if failed.len() > 1 {
                let first = failed.first().and_then(|err| err.downcast_ref::<Coded>());
                let code = first.map_or("error", |coded| &coded.0).to_owned();
                let all: Vec<_> = failed.iter().map(|err| format!("{err:#}")).collect();
                bail!(coded(&code, all.join("; ")));
            }
            if let Some(err) = failed.pop() {
                return Err(err);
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
            let params = json!({"since": since, "process": run, "follow": follow, "level": level,
                "source": source, "mark": mark, "all": all, "grep": grep, "tail": tail,
                "target": target});
            cmd_logs(cli.json, params, *follow, *mark)?;
        }
        Cmd::Events { .. } => cmd_events(&cli.cmd)?,
        Cmd::Wait { until, timeout, targets } => {
            let deadline = timeout.and_then(|ms| started.checked_add(Duration::from_millis(ms)));
            for target in targets.iter().map(Some).chain(targets.is_empty().then_some(None)) {
                let left = deadline.map(|dl| {
                    let left = dl.saturating_duration_since(Instant::now()).as_millis();
                    u64::try_from(left).unwrap_or(u64::MAX)
                });
                cmd_wait(cli.json, json!({"until": until, "timeout_ms": left, "target": target}))?;
            }
        }
        Cmd::Lease { cmd } => out(cmd_lease(cmd)?),
        Cmd::Tui => tui::run()?,
        Cmd::Skill { topic } => {
            print!("{}", topic.map_or(include_str!("skill.md"), SkillTopic::text));
        }
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_duration_needs_its_unit() {
        for (text, ms) in [("0s", 0), ("500ms", 500), ("20s", 20_000), ("2m", 120_000)] {
            assert_eq!(duration_ms(text), Ok(ms), "{text}");
        }
        for text in ["", "20", "s", "-1s", "1.5s", "20h", "20 s"] {
            assert!(duration_ms(text).is_err(), "{text}");
        }
    }
}

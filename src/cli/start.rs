use super::print;
use crate::daemon::{self, At as _, Coded};
use crate::eco;
use crate::tui::SEP;
use crate::{Cmd, request, send_with, tui};
use anyhow::{Context as _, Error, Result, bail};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::env;
use std::path::Path;
use std::time::{Duration, Instant};

/// `collie run` and `collie exec`, the CLI started at `started`: prints the process, or with
/// `--wait` its verdict (`cmd_verdict`); gives the exit code. A run also warns on stderr of each
/// `[prepare]` `watch` entry that matches nothing.
pub(crate) fn cmd_start(json: bool, cmd: &Cmd, started: Instant) -> Result<i32> {
    let env: HashMap<_, _> = env::vars().collect();
    let (method, params, wait) = match cmd {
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
            profile,
            build_only,
            wait,
            args,
        } => {
            let params = json!({"target": target, "take": take, "env": env, "device": device,
                "runtime": runtime, "args": args, "timeout_ms": timeout, "only": only,
                "simulator": sim, "physical": physical, "queue": !no_queue,
                "slim": slim_param(slim.as_deref(), *stock),
                "offload": offload_param(*local, *remote), "profile": profile});
            (if *build_only { "build" } else { "run" }, params, wait)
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
            cmd: args,
        } => {
            let params = json!({"name": name, "take": take, "env": env, "args": args,
                "timeout_ms": timeout, "simulator": sim, "device": device, "runtime": runtime,
                "physical": physical, "queue": !no_queue,
                "slim": slim_param(slim.as_deref(), *stock),
                "offload": offload_param(*local, *remote)});
            ("exec", params, wait)
        }
        Cmd::Daemon { .. }
        | Cmd::Targets
        | Cmd::Sims { .. }
        | Cmd::Pin { .. }
        | Cmd::Stop { .. }
        | Cmd::Status { .. }
        | Cmd::Events { .. }
        | Cmd::Logs { .. }
        | Cmd::History { .. }
        | Cmd::Problems { .. }
        | Cmd::Tests { .. }
        | Cmd::Wait { .. }
        | Cmd::Lease { .. }
        | Cmd::Tui
        | Cmd::Skill { .. } => bail!("not a command that starts a process"),
    };
    let deadline = wait.and_then(|ms| started.checked_add(Duration::from_millis(ms)));
    let answer = send_with(method, params, true, deadline, |_| {})?
        .next()
        .context("daemon closed the connection")?;
    if let Err(err) = &answer {
        print_timeout(json, err);
    }
    let frame = answer?;
    let reply = frame.at("result");
    if method != "exec"
        && let Some(dir) = reply.at("dir").as_str()
        && let Ok(Some((root, prepare))) = eco::prepare_of(Path::new(dir))
    {
        for warning in eco::watch_warnings(&root, &prepare) {
            if json {
                eprintln!("{}", json!({"warning": warning}));
            } else {
                eprintln!("warning: {warning}");
            }
        }
    }
    if wait.is_some() {
        return cmd_verdict(json, reply, deadline);
    }
    print(json, reply);
    Ok(0_i32)
}

/// A `timeout` also on stdout, where agents read the result; the error still goes to stderr.
fn print_timeout(json: bool, err: &Error) {
    if let Some(coded) = err.downcast_ref::<Coded>().filter(|coded| coded.0 == "timeout") {
        if json {
            println!("{}", json!({"still": coded.1}));
        } else {
            println!("{}", coded.1);
        }
    }
}

pub(crate) fn cmd_wait(json: bool, params: Value) -> Result<()> {
    match request("wait", params) {
        Ok(reply) => print(json, &reply),
        Err(err) => {
            print_timeout(json, &err);
            return Err(err);
        }
    }
    Ok(())
}

/// The `wait --until` condition `--wait` waits for on process `started`: its port opening or its
/// app launching, else its end (also for a build-only run or one that ends by itself).
fn wait_until(started: &Value) -> &'static str {
    let kind = started.at("kind").as_str().unwrap_or_default();
    if daemon::ends_by_itself(kind) || started.at("scope") == "build-only" {
        "exited"
    } else if started.at("port").is_u64() {
        "port-open"
    } else if started.at("simulator").is_object() || started.at("device").is_object() {
        "launched"
    } else {
        "exited"
    }
}

/// `run`/`exec --wait`: waits until `deadline` (None: past what an `Instant` holds, no limit) for
/// process `started` (as `run` or `exec` returned it) to open its port, launch its app, or else
/// end, and prints a verdict (the final process with `json`). The exit code: 0 when ok, ready or
/// launched, else 1, also for a server or app that ends before it is ready or launched; a deadline
/// passed is `wait`'s `timeout` error.
fn cmd_verdict(json: bool, started: &Value, deadline: Option<Instant>) -> Result<i32> {
    let get = |key: &str| started.at(key).as_str().unwrap_or_default().to_owned();
    let (id, name) = (get("id"), get("target"));
    let quoted = if name.contains(' ') {
        format!("\"{name}\"")
    } else {
        name.clone()
    };
    let until = wait_until(started);
    let left = deadline.map(|dl| dl.saturating_duration_since(Instant::now()).as_millis());
    let left_ms = left.map_or(u64::MAX, |ms| u64::try_from(ms).unwrap_or(u64::MAX));
    let wait = |cond: &str, ms: Option<u64>| {
        request("wait", json!({"target": id, "until": cond, "timeout_ms": ms}))
    };
    let (proc, early) = match wait(until, Some(left_ms)) {
        Ok(proc) => (proc, false),
        Err(err) => match err.downcast_ref::<Coded>() {
            Some(coded) if coded.0 == "ended" => (wait("exited", None)?, true),
            Some(coded) if matches!(coded.0.as_str(), "stopped" | "not_found") && !json => {
                let since = started.at("since").as_u64().unwrap_or_default();
                println!(
                    "{name}: stopped{SEP}{}",
                    tui::ago(daemon::now_ms().saturating_sub(since))
                );
                return Ok(1);
            }
            Some(coded) if coded.0 == "timeout" => {
                if json {
                    println!("{}", json!({"still": coded.1}));
                } else {
                    let flag = if until == "exited" {
                        String::new()
                    } else {
                        format!("--until {until} ")
                    };
                    println!("{}\ncontinue: collie wait --timeout 540000 {flag}{quoted}", coded.1);
                }
                return Err(err);
            }
            _ => return Err(err),
        },
    };
    let state = proc.at("state").as_str().unwrap_or_default();
    let (head, ok) = match state {
        _ if early => {
            let why = proc.at("code").as_i64().map(|code| format!(" ({code})"));
            let reason =
                why.or_else(|| proc.at("signal").as_i64().map(|sig| format!(" (signal {sig})")));
            let goal = if until == "port-open" { "was ready" } else { "launched" };
            (format!("{state}{} before it {goal}", reason.unwrap_or_default()), false)
        }
        "exited" => ("ok".to_owned(), true),
        "crashed" => {
            let why = proc.at("code").as_i64().map(|code| format!(" (code {code})"));
            let reason =
                why.or_else(|| proc.at("signal").as_i64().map(|sig| format!(" (signal {sig})")));
            (format!("failed{}", reason.unwrap_or_default()), false)
        }
        "timed-out" | "stopped" => (state.to_owned(), false),
        _ if until == "port-open" => (format!("ready on :{}", proc.at("port")), true),
        _ => {
            let on = proc.at("simulator").at("device").as_str();
            let device_name = on.or_else(|| proc.at("device").at("name").as_str());
            (format!("launched on {}", device_name.unwrap_or_default()), true)
        }
    };
    if json {
        print(json, &proc);
        return Ok(i32::from(!ok));
    }
    let tests =
        match (proc.at("tests").at("passed").as_u64(), proc.at("tests").at("failed").as_u64()) {
            (Some(passed), Some(failed)) => format!("{SEP}{passed} passed, {failed} failed"),
            _ => String::new(),
        };
    let errors = if matches!(state, "crashed" | "timed-out") {
        let logs = request("logs", json!({"process": id, "level": "error", "all": true}))?;
        logs.at("records").as_array().cloned().unwrap_or_default()
    } else {
        vec![]
    };
    let count = match errors.len() {
        0 => String::new(),
        1 => format!("{SEP}1 error"),
        n => format!("{SEP}{n} errors"),
    };
    let since = proc.at("since").as_u64().unwrap_or_default();
    let end = proc.at("ended_at").as_u64().unwrap_or_else(daemon::now_ms);
    println!("{name}: {head}{tests}{count}{SEP}{}", tui::ago(end.saturating_sub(since)));
    let remote = proc.at("remote").at("name").as_str().unwrap_or_default();
    if let Some(line) = daemon::lost_files(proc.at("not_copied_back"), remote) {
        println!("  {line}");
    }
    print_errors(&errors, &quoted);
    Ok(i32::from(!ok))
}

/// The first 5 of the `errors` target `quoted` logged, a line each, and how to read the rest.
fn print_errors(errors: &[Value], quoted: &str) {
    for error in errors.iter().take(5) {
        let line = error.at("line").as_str().unwrap_or_default().lines().next().unwrap_or_default();
        println!("  {}", line.chars().take(200).collect::<String>());
    }
    if errors.len() > 5 {
        let more = errors.len().saturating_sub(5);
        println!("  \u{2026} {more} more: collie logs --level error {quoted}");
    }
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
            .filter(|category| !category.is_empty() && *category != "on")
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

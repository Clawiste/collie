use super::print;
use crate::daemon::{self, At as _, Coded};
use crate::{Cmd, request, tui};
use anyhow::{Result, bail};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// `collie run` and `collie exec`, the CLI started at `started`: prints the process, or with
/// `--wait` its verdict (`cmd_verdict`); gives the exit code.
pub(crate) fn cmd_start(json: bool, cmd: &Cmd, started: Instant) -> Result<i32> {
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
            cmd: args,
        } => {
            let p = json!({"name": name, "take": take, "env": env, "args": args,
                "timeout_ms": timeout, "simulator": sim, "device": device, "runtime": runtime,
                "physical": physical, "queue": !no_queue,
                "slim": slim_param(slim.as_deref(), *stock),
                "offload": offload_param(*local, *remote)});
            ("exec", p, wait)
        }
        Cmd::Daemon { .. }
        | Cmd::Targets
        | Cmd::Sims { .. }
        | Cmd::Stop { .. }
        | Cmd::Status { .. }
        | Cmd::Logs { .. }
        | Cmd::History { .. }
        | Cmd::Problems { .. }
        | Cmd::Tests { .. }
        | Cmd::Wait { .. }
        | Cmd::Lease { .. }
        | Cmd::Tui
        | Cmd::Skill => bail!("not a command that starts a process"),
    };
    let v = request(method, p)?;
    wait.map_or_else(
        || {
            print(json, &v);
            Ok(0_i32)
        },
        |ms| cmd_verdict(json, &v, started.checked_add(Duration::from_millis(ms))),
    )
}

pub(crate) fn cmd_wait(json: bool, p: Value) -> Result<()> {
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

/// `run`/`exec --wait`: waits until `deadline` (None: past what an `Instant` holds, no limit) for
/// process `started` (as `run` or `exec` returned it) to open its port, launch its app, or else
/// end, and prints a verdict (the final process with `json`). The exit code: 0 when ok, ready or
/// launched, else 1, also for a server or app that ends before it is ready or launched; a deadline
/// passed is `wait`'s `timeout` error.
fn cmd_verdict(json: bool, started: &Value, deadline: Option<Instant>) -> Result<i32> {
    let s = |k: &str| started.at(k).as_str().unwrap_or_default().to_owned();
    let (id, name) = (s("id"), s("target"));
    let quoted = if name.contains(' ') {
        format!("\"{name}\"")
    } else {
        name.clone()
    };
    let ends = daemon::ends_by_itself(&s("kind")) || started.at("scope") == "build-only";
    let until = if ends {
        "exited"
    } else if started.at("port").is_u64() {
        "port-open"
    } else if started.at("simulator").is_object() || started.at("device").is_object() {
        "launched"
    } else {
        "exited"
    };
    let left = deadline.map(|dl| dl.saturating_duration_since(Instant::now()).as_millis());
    let left = left.map_or(u64::MAX, |ms| u64::try_from(ms).unwrap_or(u64::MAX));
    let wait = |cond: &str, ms: Option<u64>| {
        request("wait", json!({"target": id, "until": cond, "timeout_ms": ms}))
    };
    let (p, early) = match wait(until, Some(left)) {
        Ok(p) => (p, false),
        Err(e) => match e.downcast_ref::<Coded>() {
            Some(c) if c.0 == "ended" => (wait("exited", None)?, true),
            Some(c) if matches!(c.0.as_str(), "stopped" | "not_found") && !json => {
                let since = started.at("since").as_u64().unwrap_or_default();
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
    let state = p.at("state").as_str().unwrap_or_default();
    let (head, ok) = match state {
        _ if early => {
            let why = p.at("code").as_i64().map(|c| format!(" ({c})"));
            let why = why.or_else(|| p.at("signal").as_i64().map(|sig| format!(" (signal {sig})")));
            let goal = if until == "port-open" { "was ready" } else { "launched" };
            (format!("{state}{} before it {goal}", why.unwrap_or_default()), false)
        }
        "exited" => ("ok".to_owned(), true),
        "crashed" => {
            let why = p.at("code").as_i64().map(|c| format!(" (code {c})"));
            let why = why.or_else(|| p.at("signal").as_i64().map(|sig| format!(" (signal {sig})")));
            (format!("failed{}", why.unwrap_or_default()), false)
        }
        "timed-out" | "stopped" => (state.to_owned(), false),
        _ if until == "port-open" => (format!("ready on :{}", p.at("port")), true),
        _ => {
            let on = p.at("simulator").at("device").as_str();
            let on = on.or_else(|| p.at("device").at("name").as_str());
            (format!("launched on {}", on.unwrap_or_default()), true)
        }
    };
    if json {
        print(json, &p);
        return Ok(i32::from(!ok));
    }
    let tests = match (p.at("tests").at("passed").as_u64(), p.at("tests").at("failed").as_u64()) {
        (Some(passed), Some(failed)) => format!(" · {passed} passed, {failed} failed"),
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
        1 => " · 1 error".to_owned(),
        n => format!(" · {n} errors"),
    };
    let since = p.at("since").as_u64().unwrap_or_default();
    let end = p.at("ended_at").as_u64().unwrap_or_else(daemon::now_ms);
    println!("{name}: {head}{tests}{count} · {}", tui::ago(end.saturating_sub(since)));
    for r in errors.iter().take(5) {
        let line = r.at("line").as_str().unwrap_or_default().lines().next().unwrap_or_default();
        println!("  {}", line.chars().take(200).collect::<String>());
    }
    if errors.len() > 5 {
        let more = errors.len().saturating_sub(5);
        println!("  … {more} more: collie logs --level error {quoted}");
    }
    Ok(i32::from(!ok))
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

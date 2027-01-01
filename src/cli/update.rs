use crate::daemon::{At as _, Coded, coded};
use crate::send_with;
use anyhow::{Context as _, Result, bail};
use serde_json::{Value, json};
use std::env;
use std::io;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

/// What `update` (from its `waiting` frame, or `status`) waits for, and whether new runs start.
pub(super) fn waiting_for(update: &Value) -> String {
    let work = update.at("for").as_array().into_iter().flatten().map(|work| {
        let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
        let name =
            text(work.at("id").as_str().map_or_else(|| work.at("target"), |_| work.at("id")));
        let device = work.at("device");
        let (named, holder, by) = if device.is_null() {
            (name, work.at("holder"), "")
        } else {
            let queued = format!("{name}, queued for {}", text(device.at("name")));
            (queued, device.at("holder"), "held by ")
        };
        holder
            .as_str()
            .map_or_else(|| named.clone(), |who| format!("{named} ({by}{who})"))
    });
    let runs = if update.at("holds_runs") == true {
        "new runs are held"
    } else {
        "new runs start as normal"
    };
    format!("waiting for {}; {runs}", work.collect::<Vec<_>>().join(", "))
}

pub(crate) fn cmd_update(json: bool) -> Result<Value> {
    let binary = env::current_exe()?.canonicalize()?;
    let params = json!({"cwd": "/", "binary": binary.to_string_lossy()});
    let mut frames = match send_with("daemon.update", params, false, None, |_| {}) {
        Ok(frames) => frames,
        Err(err) if err.is::<io::Error>() => {
            return Ok(json!({"updated": false, "running": false}));
        }
        Err(err) => return Err(err),
    };
    let mut told = String::new();
    let ended = loop {
        let frame = frames.next().context("daemon closed the connection")?;
        let Some(waits) = frame.as_ref().ok().filter(|sent| sent.at("event") == "waiting") else {
            break frame;
        };
        let line = waiting_for(waits.at("data"));
        if !json && line != told {
            eprintln!("{line}, Ctrl-C cancels");
        }
        told = line;
    };
    let first = match ended {
        Err(err)
            if err.downcast_ref::<Coded>().is_some_and(|coded| coded.0 == "unknown_method") =>
        {
            return Err(coded(
                "unknown_method",
                "this daemon is from before `collie daemon update`: `collie daemon stop` once, \
                which stops every process it runs, then the next command starts this build",
            ));
        }
        answered => answered?,
    };
    if first.at("event") != "swapping" {
        return Ok(first.at("result").clone());
    }
    let (from, kept) = (first.at("data").at("from"), first.at("data").at("kept"));
    let (tx, rx) = mpsc::channel();
    // On a thread: a new build that hangs never answers.
    drop(thread::spawn(move || {
        let mut refused = None;
        let status = loop {
            let answer = match send_with("status", json!({"cwd": "/"}), false, None, |_| {}) {
                Ok(mut answers) => answers.next(),
                Err(err) => Some(Err(err)),
            };
            let why = match answer {
                Some(Ok(status)) => break status,
                Some(Err(err)) => err.downcast_ref::<io::Error>().map(io::Error::kind),
                None => None,
            };
            match why {
                Some(io::ErrorKind::NotFound) => break Value::Null,
                // macOS 27.0 also refuses while 128 connections wait to be accepted.
                Some(io::ErrorKind::ConnectionRefused) => {
                    if refused.get_or_insert_with(Instant::now).elapsed() >= Duration::from_secs(3)
                    {
                        break Value::Null;
                    }
                }
                // One that connected to a daemon which then died: the next finds out.
                Some(_) | None => refused = None,
            }
            thread::sleep(Duration::from_millis(100));
        };
        tx.send(status)
    }));
    let Ok(status) = rx.recv_timeout(Duration::from_secs(30)) else {
        bail!("the daemon did not answer in 30 s: check `collie status` and daemon.log");
    };
    let built = status.at("built");
    // An exec keeps the pid; a daemon started since has another, and lost what this one ran.
    let same = status.at("result").at("pid") == first.at("pid");
    if same && built != from.at("built") {
        let to = json!({"version": env!("CARGO_PKG_VERSION"), "built": built});
        return Ok(json!({"updated": true, "from": from, "to": to, "kept": kept}));
    }
    let (ending, end) = mpsc::channel();
    // On a thread: a process that inherited the daemon's end keeps the connection open.
    drop(thread::spawn(move || ending.send(frames.next())));
    match end.recv_timeout(Duration::from_secs(10)) {
        Ok(Some(Err(refused))) if refused.is::<Coded>() => return Err(refused),
        Err(_) if same => bail!(
            "the daemon still runs its old build and did not say why in 10 s: check `collie \
            status` and daemon.log"
        ),
        Ok(_) if same => bail!("daemon closed the connection"),
        _ => {}
    }
    let ids: Vec<&str> = kept.as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let lost = if ids.is_empty() {
        String::new()
    } else {
        format!(", and these processes were lost: {}", ids.join(", "))
    };
    bail!("the new build failed while taking over{lost}. See daemon.log")
}

use super::dibs::{acquire, release};
use super::feed::events;
use super::history::{follow, history, read_logs};
use super::pins::set_pin;
use super::problems::problems;
use super::remote_copy::prune_dir;
use super::results::tests;
use super::run::{run, run_exec};
use super::sim_templates::template;
use super::sims::{set_sim, sims, targets};
use super::stop::stop_where;
use super::wait::wait;
use super::{
    At as _, Coded, Daemon, Shared, VERSION, coded, home, newest, now_ms, select, toplevel,
};
use anyhow::{Context as _, Result, bail};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::UnixStream;
use tokio::net::unix::OwnedWriteHalf;
use tokio::sync::{broadcast, mpsc};
use tokio::task;

pub(super) async fn send(w: &mut OwnedWriteHalf, msg: &Value) -> Result<()> {
    Ok(w.write_all(format!("{msg}\n").as_bytes()).await?)
}

async fn subscribe(daemon: &Shared, w: &mut OwnedWriteHalf) -> Result<Value> {
    let mut rx = daemon.tx.subscribe();
    send(w, &json!({"event": "status", "data": daemon.snapshot()})).await?;
    loop {
        match rx.recv().await {
            Ok(ev) => send(w, &ev).await?,
            // `lagged`: the skipped events may include log lines, so clients reload what they show.
            Err(broadcast::error::RecvError::Lagged(_)) => {
                send(w, &json!({"event": "status", "data": daemon.snapshot(), "lagged": true}))
                    .await?;
            }
            Err(broadcast::error::RecvError::Closed) => bail!("daemon shutting down"),
        }
    }
}

pub(super) async fn call(daemon: &Shared, method: &str, params: &Value) -> Result<Value> {
    let holder = params["holder"].as_str().unwrap_or_default();
    let cwd = PathBuf::from(params["cwd"].as_str().unwrap_or_default());
    let target = params["target"].as_str();
    let id = || params["id"].as_u64().context("missing dibs id");
    let scoped = matches!((method, target), ("stop" | "wait" | "logs" | "tests", Some(_)))
        || method == "history" && params["here"] == true;
    let here = if scoped {
        let dir = cwd.clone();
        task::spawn_blocking(move || toplevel(&dir)).await?
    } else {
        None
    };
    match method {
        "targets" => targets(daemon, &cwd, params).await,
        "sims" => sims(daemon).await,
        "sim.template" => template(daemon, &cwd, target, holder, params).await,
        "sim.set" => set_sim(daemon, &cwd, target, params).await,
        "pin.set" => set_pin(daemon, &cwd, target, params).await,
        "run" => run(daemon, &cwd, target.context("missing target")?, holder, params, false).await,
        "build" => run(daemon, &cwd, target.context("missing target")?, holder, params, true).await,
        "exec" => run_exec(daemon, &cwd, holder, params).await,
        "stop" => {
            let ids = match target {
                Some(_) => {
                    let st = daemon.lock();
                    select(&st.procs, &cwd, here.as_deref(), target, holder)
                        .iter()
                        .map(|pr| pr.id.clone())
                        .collect()
                }
                None => vec![],
            };
            if target.is_some() && ids.is_empty() {
                drop(newest(daemon, &cwd, here.as_deref(), target, holder)?);
            }
            let stopped = if target.is_some() {
                stop_where(daemon, |pr| ids.contains(&pr.id)).await
            } else {
                stop_where(daemon, |pr| pr.holder == holder).await
            };
            Ok(json!({"stopped": stopped}))
        }
        "status" => Ok(daemon.snapshot()),
        "events" => events(daemon, params).await,
        "logs" => read_logs(daemon, params, &cwd, here.as_deref(), holder),
        "problems" => {
            let (owned, dir, rescan, new) =
                (Arc::clone(daemon), cwd.clone(), params["rescan"] == true, params["new"] == true);
            Ok(task::spawn_blocking(move || problems(&owned, &dir, rescan, new)).await?)
        }
        "history" => Ok(history(daemon, params, target, &cwd, here.as_deref())),
        "tests" => tests(daemon, params, target, &cwd, here.as_deref()),
        "wait" => {
            let proc_id = newest(daemon, &cwd, here.as_deref(), target, holder)?;
            wait(
                daemon,
                &proc_id,
                params["until"].as_str().unwrap_or_default(),
                params["timeout_ms"].as_u64(),
            )
            .await
        }
        "lease.acquire" => acquire(daemon, params, holder).await,
        "lease.release" => release(daemon, params).await,
        "lease.renew" => {
            let lease_id = id()?;
            let lease = daemon
                .lock()
                .leases
                .renew(lease_id, now_ms())
                .ok_or_else(|| coded("not_found", format!("no dibs {lease_id}")))?;
            daemon.changed();
            Ok(json!(lease))
        }
        "lease.list" => {
            let snapshot = daemon.snapshot();
            Ok(json!({"leases": snapshot.at("leases"), "queue": snapshot.at("queue")}))
        }
        // From another daemon's `watch_remote`; no CLI.
        "prune.dir" => {
            prune_dir(
                daemon,
                Path::new(params["path"].as_str().context("missing path")?),
                &home().join("Library/Developer/Xcode/DerivedData"),
            )
            .await
        }
        "daemon.stop" => {
            // A run either claimed before this (and is stopped here) or sees the flag.
            daemon.lock().stopping = true;
            Ok(json!({"stopped": stop_where(daemon, |_| true).await}))
        }
        other => bail!(coded("unknown_method", format!("unknown method {other}"))),
    }
}

/// The frame that answers request `id`. `built` lets a client tell it talks to an older daemon than
/// itself; `version`, another daemon that it runs another commit.
pub(super) fn answer(daemon: &Daemon, id: &Value, res: Result<Value>) -> Value {
    match res {
        Ok(result) => {
            json!({"id": id, "result": result, "built": daemon.built, "version": VERSION})
        }
        Err(err) => {
            let code = err.downcast_ref::<Coded>().map_or("error", |coded| &coded.0);
            json!({
                "id": id,
                "error": {"code": code, "message": format!("{err:#}")},
                "built": daemon.built,
                "version": VERSION
            })
        }
    }
}

pub(super) async fn conn(daemon: Shared, stream: UnixStream, stop: mpsc::Sender<()>) {
    let (reader, mut w) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let req: Value = serde_json::from_str(&line).unwrap_or_default();
        let (id, method, params) =
            (req.at("id"), req.at("method").as_str().unwrap_or_default(), req.at("params"));
        let holder = params["holder"].as_str().unwrap_or_default();
        let cwd = PathBuf::from(params["cwd"].as_str().unwrap_or_default());
        let res = match method {
            "subscribe" => subscribe(&daemon, &mut w).await,
            "logs" if params["follow"] == true => {
                follow(&daemon, params, &cwd, holder, &mut w).await
            }
            _ => call(&daemon, method, params).await,
        };
        if send(&mut w, &answer(&daemon, id, res)).await.is_err() {
            return;
        }
        if method == "daemon.stop" {
            stop.send(()).await.unwrap_or_default();
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builds::Slots;
    use crate::daemon::State;
    use crate::daemon::feed::Feed;
    use crate::daemon::leases::Leases;
    use crate::daemon::testkit::*;
    use std::collections::HashSet;
    use std::fs;
    use std::sync::Mutex;
    use tokio::sync::Notify;

    #[tokio::test]
    async fn an_exec_named_after_the_test_target_leaves_its_tests_alone() {
        let (dir, logs) = (scratch(), scratch());
        let daemon: Shared = Arc::new(Daemon {
            st: Mutex::new(State {
                procs: vec![],
                leases: Leases::default(),
                stopping: false,
                writing: HashSet::new(),
                pruned_at: 0,
                slots: Slots::default(),
            }),
            tx: broadcast::channel(1).0,
            dir: dir.clone(),
            logs: logs.clone(),
            built: 0,
            wake: Notify::default(),
            feed: Feed::default(),
        });
        let run = |id: &str, kind: &str, since: u64| {
            json!({"id": id, "target": "cargo test", "kind": kind, "dir": "/w", "since": since})
                .to_string()
        };
        fs::write(
            dir.join("history.jsonl"),
            format!("{}\n", [run("t-1", "test", 1), run("x-2", "exec", 2)].join("\n")),
        )
        .unwrap();
        let results = |tests: &[&str]| {
            let records: Vec<_> =
                tests.iter().map(|id| json!({"id": id, "status": "passed"})).collect();
            json!({"sep": "::", "only": false, "tests": records}).to_string()
        };
        fs::write(logs.join("t-1.tests.json"), results(&["tests::a", "tests::b"])).unwrap();
        fs::write(logs.join("x-2.tests.json"), results(&["tests::a"])).unwrap();
        let reply = call(&daemon, "tests", &json!({"target": "cargo test", "cwd": "/w"}))
            .await
            .unwrap();
        let ids: Vec<_> = reply["tests"]
            .as_array()
            .unwrap()
            .iter()
            .map(|test| test["id"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(
            ids,
            ["tests::a", "tests::b"],
            "`collie exec cargo test -- a` is no full run of the target"
        );
    }
}
